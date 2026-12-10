use std::io::{self, ErrorKind, Read, Write};

use speech_protocol::{Hello, Line, PROTOCOL, Rate, Record, RecordError, Records};
use thiserror::Error;

use crate::backlog::{Receiver, Sender, cost};
use crate::engine::{Engine, EngineError, Unit};

const READ_LEN: usize = 8192;
/// GAP_COST keeps the gaps of a full backlog under half of what the host lets wait for an answer.
const GAP_COST: u64 = 20;

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error(transparent)]
    Record(#[from] RecordError),
    #[error("the first record is not hello")]
    BeforeHello,
    #[error("protocol {0} is not spoken here")]
    Protocol(u32),
    #[error("a record at position {found} does not continue the stream at {expected}")]
    Position { expected: u64, found: u64 },
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error("the input ended without an end record")]
    RecorderGone,
    #[error("the input cannot be read: {0}")]
    Input(io::Error),
    #[error("a line cannot be written: {0}")]
    ReaderGone(io::Error),
}

impl WorkerError {
    pub fn exit_code(&self) -> u8 {
        match self {
            WorkerError::Record(_)
            | WorkerError::BeforeHello
            | WorkerError::Protocol(_)
            | WorkerError::Position {
                expected: _,
                found: _,
            }
            | WorkerError::Engine(_) => 2,
            WorkerError::RecorderGone | WorkerError::Input(_) => 3,
            WorkerError::ReaderGone(_) => 4,
        }
    }
}

/// Input is one item of the backlog: a record, or why there will be no more.
pub type Input = Result<Record, WorkerError>;

/// Turns the bytes of `input` into records until the end record or the first failure.
pub fn read(mut input: impl Read, sender: Sender<Input>) {
    let mut records = Records::default();
    let mut rate: Option<Rate> = None;
    let mut buffer = [0; READ_LEN];
    let failure = 'input: loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => match records.finish() {
                Ok(()) => break WorkerError::RecorderGone,
                Err(error) => break error.into(),
            },
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => break WorkerError::Input(error),
        };
        let mut rest = &buffer[..count];
        while !rest.is_empty() {
            let (consumed, record) = match records.feed(rest) {
                Ok(fed) => fed,
                Err(error) => break 'input error.into(),
            };
            rest = &rest[consumed..];
            let Some(record) = record else { continue };
            let mut weight = 1;
            let mut last = false;
            match &record {
                Record::Hello(hello) => rate = Some(hello.rate),
                Record::Pcm {
                    position: _,
                    frames,
                    samples: _,
                } => {
                    if let Some(rate) = rate {
                        weight = cost(*frames, rate);
                    }
                }
                Record::Gap {
                    position: _,
                    frames: _,
                } => weight = GAP_COST,
                Record::End { position: _ } => last = true,
            }
            if sender.push(Ok(record), weight).is_err() || last {
                return;
            }
        }
    };
    // A closed backlog means the worker has already stopped for a reason of its own.
    let _ = sender.push(Err(failure), 1);
}

enum Flow {
    Continue,
    Ended,
}

struct Session {
    end: u64,
}

impl Session {
    fn expect(&self, position: u64) -> Result<(), WorkerError> {
        if position != self.end {
            return Err(WorkerError::Position {
                expected: self.end,
                found: position,
            });
        }
        Ok(())
    }

    fn range_end(&self, position: u64, frames: u32) -> Result<u64, WorkerError> {
        self.expect(position)?;
        let Some(end) = position.checked_add(u64::from(frames)) else {
            return Err(RecordError::RangeOverflow { position, frames }.into());
        };
        Ok(end)
    }
}

struct Printer<W> {
    output: W,
    next_id: u64,
}

impl<W: Write> Printer<W> {
    fn print(&mut self, line: &Line) -> Result<(), WorkerError> {
        self.output
            .write_all(&line.encode())
            .map_err(WorkerError::ReaderGone)?;
        self.output.flush().map_err(WorkerError::ReaderGone)
    }

    fn phrases(&mut self, units: Vec<Unit>) -> Result<(), WorkerError> {
        for unit in units {
            let Unit {
                lane,
                start,
                end,
                text,
            } = unit;
            let id = self.next_id;
            self.next_id += 1;
            self.print(&Line::Phrase {
                lane,
                id,
                start,
                end,
                text,
            })?;
        }
        Ok(())
    }
}

struct Worker<'a, W, E> {
    session: Option<Session>,
    printer: Printer<W>,
    engine: &'a mut E,
}

impl<W: Write, E: Engine> Worker<'_, W, E> {
    fn accept(&mut self, record: Record) -> Result<Flow, WorkerError> {
        match record {
            Record::Hello(Hello {
                protocol,
                rate,
                lanes,
            }) => {
                if protocol != PROTOCOL {
                    return Err(WorkerError::Protocol(protocol));
                }
                self.engine.start(rate, lanes)?;
                self.session = Some(Session { end: 0 });
                self.printer.print(&Line::Ready {
                    protocol: PROTOCOL,
                    engine: self.engine.name().to_owned(),
                })?;
                Ok(Flow::Continue)
            }
            Record::Pcm {
                position,
                frames,
                samples,
            } => {
                let Some(session) = &mut self.session else {
                    return Err(WorkerError::BeforeHello);
                };
                session.end = session.range_end(position, frames)?;
                let units = self.engine.pcm(session.end, &samples)?;
                self.printer.phrases(units)?;
                Ok(Flow::Continue)
            }
            Record::Gap { position, frames } => {
                let Some(session) = &mut self.session else {
                    return Err(WorkerError::BeforeHello);
                };
                let end = session.range_end(position, frames)?;
                let units = self.engine.flush()?;
                self.printer.phrases(units)?;
                self.engine.reset(end)?;
                self.printer.print(&Line::Gap {
                    start: position,
                    end,
                })?;
                session.end = end;
                Ok(Flow::Continue)
            }
            Record::End { position } => {
                let Some(session) = &self.session else {
                    return Err(WorkerError::BeforeHello);
                };
                session.expect(position)?;
                let units = self.engine.flush()?;
                self.printer.phrases(units)?;
                self.printer.print(&Line::Bye { position })?;
                Ok(Flow::Ended)
            }
        }
    }
}

/// Answers the records of the backlog on `output` until the end record or the first failure.
pub fn serve(
    receiver: Receiver<Input>,
    output: impl Write,
    engine: &mut impl Engine,
) -> Result<(), WorkerError> {
    let mut worker = Worker {
        session: None,
        printer: Printer { output, next_id: 0 },
        engine,
    };
    while let Some(input) = receiver.recv() {
        match worker.accept(input?)? {
            Flow::Continue => {}
            Flow::Ended => return Ok(()),
        }
    }
    Err(WorkerError::RecorderGone)
}

#[cfg(test)]
mod tests {
    use std::thread;

    use speech_protocol::{Header, Kind, Lanes, Lines};

    use super::*;
    use crate::backlog::{BACKLOG_MILLIS, backlog};
    use crate::inert::Inert;

    const RATE: u32 = 24_000;

    fn record(kind: Kind, frames: u32, position: u64, payload: &[u8]) -> Vec<u8> {
        let header = Header {
            kind,
            frames,
            position,
            payload_len: payload.len() as u32,
        };
        let mut bytes = header.encode().to_vec();
        bytes.extend_from_slice(payload);
        bytes
    }

    fn hello_of(protocol: u32, lanes: u8) -> Vec<u8> {
        let hello = Hello {
            protocol,
            rate: Rate::new(RATE).unwrap(),
            lanes: Lanes::new(lanes).unwrap(),
        };
        record(Kind::Hello, 0, 0, &hello.payload())
    }

    fn hello() -> Vec<u8> {
        hello_of(PROTOCOL, 2)
    }

    fn pcm(position: u64, frames: u32) -> Vec<u8> {
        record(Kind::Pcm, frames, position, &vec![0; frames as usize * 8])
    }

    fn gap(position: u64, frames: u32) -> Vec<u8> {
        record(Kind::Gap, frames, position, &[])
    }

    fn end(position: u64) -> Vec<u8> {
        record(Kind::End, 0, position, &[])
    }

    fn lines(output: &[u8]) -> Vec<Line> {
        let mut decoder = Lines::default();
        let mut found = Vec::new();
        let mut rest = output;
        while !rest.is_empty() {
            let (consumed, line) = decoder.feed(rest).unwrap();
            rest = &rest[consumed..];
            if let Some(line) = line {
                found.push(line);
            }
        }
        decoder.finish().unwrap();
        found
    }

    fn run_with(
        input: impl Read + Send,
        output: impl Write,
        engine: &mut impl Engine,
    ) -> Result<(), WorkerError> {
        let (sender, receiver) = backlog(BACKLOG_MILLIS);
        thread::scope(|scope| {
            scope.spawn(move || read(input, sender));
            serve(receiver, output, engine)
        })
    }

    fn run(input: impl Read + Send, output: impl Write) -> Result<(), WorkerError> {
        run_with(input, output, &mut Inert::default())
    }

    fn work(input: &[u8]) -> (Result<(), WorkerError>, Vec<Line>) {
        let mut output = Vec::new();
        let outcome = run(io::Cursor::new(input), &mut output);
        (outcome, lines(&output))
    }

    fn ready() -> Line {
        Line::Ready {
            protocol: PROTOCOL,
            engine: "inert".to_owned(),
        }
    }

    fn phrase(lane: u8, id: u64, start: u64, end: u64) -> Line {
        Line::Phrase {
            lane,
            id,
            start,
            end,
            text: format!("{} frames", end - start),
        }
    }

    fn refused(input: &[u8]) -> WorkerError {
        let (outcome, found) = work(input);
        for line in found {
            match line {
                Line::Bye { position: _ } => panic!("a refused stream got a bye"),
                Line::Ready {
                    protocol: _,
                    engine: _,
                }
                | Line::Phrase {
                    lane: _,
                    id: _,
                    start: _,
                    end: _,
                    text: _,
                }
                | Line::Gap { start: _, end: _ } => {}
            }
        }
        let error = outcome.unwrap_err();
        assert_eq!(error.exit_code(), 2, "{error}");
        error
    }

    fn after_hello(records: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = hello();
        for record in records {
            bytes.extend_from_slice(record);
        }
        bytes
    }

    fn session() -> Vec<u8> {
        after_hello(&[pcm(0, 30_000), gap(30_000, 500), end(30_500)])
    }

    #[test]
    fn phrases_cover_each_second_and_the_rest() {
        let input = after_hello(&[
            pcm(0, 1_000),
            pcm(1_000, 4_096),
            pcm(5_096, 30_000),
            pcm(35_096, 24_904),
            end(60_000),
        ]);
        let (outcome, found) = work(&input);
        outcome.unwrap();
        assert_eq!(
            found,
            [
                ready(),
                phrase(0, 0, 0, 24_000),
                phrase(1, 1, 0, 24_000),
                phrase(0, 2, 24_000, 48_000),
                phrase(1, 3, 24_000, 48_000),
                phrase(0, 4, 48_000, 60_000),
                phrase(1, 5, 48_000, 60_000),
                Line::Bye { position: 60_000 },
            ]
        );
    }

    #[test]
    fn one_record_that_crosses_two_seconds_gives_both() {
        let (outcome, found) = work(&after_hello(&[pcm(0, 60_000), end(60_000)]));
        outcome.unwrap();
        assert_eq!(
            found,
            [
                ready(),
                phrase(0, 0, 0, 24_000),
                phrase(1, 1, 0, 24_000),
                phrase(0, 2, 24_000, 48_000),
                phrase(1, 3, 24_000, 48_000),
                phrase(0, 4, 48_000, 60_000),
                phrase(1, 5, 48_000, 60_000),
                Line::Bye { position: 60_000 },
            ]
        );
    }

    #[test]
    fn a_run_of_whole_seconds_leaves_no_empty_phrase() {
        let input = after_hello(&[
            pcm(0, 24_000),
            gap(24_000, 500),
            pcm(24_500, 24_000),
            end(48_500),
        ]);
        let (outcome, found) = work(&input);
        outcome.unwrap();
        assert_eq!(
            found,
            [
                ready(),
                phrase(0, 0, 0, 24_000),
                phrase(1, 1, 0, 24_000),
                Line::Gap {
                    start: 24_000,
                    end: 24_500
                },
                phrase(0, 2, 24_500, 48_500),
                phrase(1, 3, 24_500, 48_500),
                Line::Bye { position: 48_500 },
            ]
        );
    }

    #[test]
    fn every_lane_hello_announced_gets_a_phrase() {
        for lanes in [1, 3] {
            let mut input = hello_of(PROTOCOL, lanes);
            let samples = vec![0; 10 * usize::from(lanes) * 4];
            input.extend(record(Kind::Pcm, 10, 0, &samples));
            input.extend(end(10));
            let (outcome, found) = work(&input);
            outcome.unwrap();
            let mut expected = vec![ready()];
            for lane in 0..lanes {
                expected.push(phrase(lane, u64::from(lane), 0, 10));
            }
            expected.push(Line::Bye { position: 10 });
            assert_eq!(found, expected);
        }
    }

    #[test]
    fn a_gap_ends_the_run_and_starts_another() {
        let input = after_hello(&[
            pcm(0, 30_000),
            gap(30_000, 500),
            pcm(30_500, 25_000),
            end(55_500),
        ]);
        let (outcome, found) = work(&input);
        outcome.unwrap();
        assert_eq!(
            found,
            [
                ready(),
                phrase(0, 0, 0, 24_000),
                phrase(1, 1, 0, 24_000),
                phrase(0, 2, 24_000, 30_000),
                phrase(1, 3, 24_000, 30_000),
                Line::Gap {
                    start: 30_000,
                    end: 30_500
                },
                phrase(0, 4, 30_500, 54_500),
                phrase(1, 5, 30_500, 54_500),
                phrase(0, 6, 54_500, 55_500),
                phrase(1, 7, 54_500, 55_500),
                Line::Bye { position: 55_500 },
            ]
        );
    }

    #[test]
    fn pcm_before_hello_is_refused() {
        match refused(&pcm(0, 10)) {
            WorkerError::Record(RecordError::PcmBeforeHello) => {}
            other => panic!("unexpected error {other}"),
        }
    }

    #[test]
    fn gap_or_end_before_hello_is_refused() {
        for input in [gap(0, 10), end(0)] {
            match refused(&input) {
                WorkerError::BeforeHello => {}
                other => panic!("unexpected error {other}"),
            }
        }
    }

    #[test]
    fn a_second_hello_is_refused() {
        match refused(&after_hello(&[hello()])) {
            WorkerError::Record(RecordError::SecondHello) => {}
            other => panic!("unexpected error {other}"),
        }
    }

    #[test]
    fn an_unknown_protocol_is_refused_before_ready() {
        for unknown in [0, PROTOCOL + 1] {
            let input = hello_of(unknown, 2);
            let (_, found) = work(&input);
            assert_eq!(found, []);
            match refused(&input) {
                WorkerError::Protocol(protocol) => assert_eq!(protocol, unknown),
                other => panic!("unexpected error {other}"),
            }
        }
    }

    #[test]
    fn a_range_out_of_place_is_refused() {
        let streams = [
            (after_hello(&[pcm(0, 10), pcm(9, 10)]), 10, 9),
            (after_hello(&[pcm(0, 10), pcm(11, 10)]), 10, 11),
            (after_hello(&[pcm(0, 10), gap(11, 10)]), 10, 11),
            (after_hello(&[pcm(0, 10), end(11)]), 10, 11),
            (after_hello(&[end(1)]), 0, 1),
        ];
        for (input, wanted, given) in streams {
            match refused(&input) {
                WorkerError::Position { expected, found } => {
                    assert_eq!((expected, found), (wanted, given));
                }
                other => panic!("unexpected error {other}"),
            }
        }
    }

    #[test]
    fn input_that_stops_between_records_means_the_recorder_is_gone() {
        for input in [Vec::new(), hello(), after_hello(&[pcm(0, 10)])] {
            let (outcome, _) = work(&input);
            let error = outcome.unwrap_err();
            assert_eq!(error.exit_code(), 3);
            match error {
                WorkerError::RecorderGone => {}
                other => panic!("unexpected error {other}"),
            }
        }
    }

    #[test]
    fn input_that_stops_inside_a_record_is_refused() {
        let mut input = after_hello(&[pcm(0, 10)]);
        input.pop();
        match refused(&input) {
            WorkerError::Record(RecordError::Truncated) => {}
            other => panic!("unexpected error {other}"),
        }
    }

    struct Unreadable;

    impl Read for Unreadable {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(ErrorKind::ConnectionReset.into())
        }
    }

    #[test]
    fn input_that_cannot_be_read_means_the_recorder_is_gone() {
        let error = run(Unreadable, Vec::new()).unwrap_err();
        assert_eq!(error.exit_code(), 3);
        match error {
            WorkerError::Input(cause) => assert_eq!(cause.kind(), ErrorKind::ConnectionReset),
            other => panic!("unexpected error {other}"),
        }
    }

    struct Interrupting<'a>(Option<ErrorKind>, &'a [u8]);

    impl Read for Interrupting<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let Self(interruption, bytes) = self;
            if let Some(kind) = interruption.take() {
                return Err(kind.into());
            }
            bytes.read(buffer)
        }
    }

    #[test]
    fn an_interrupted_read_is_tried_again() {
        let input = session();
        let mut whole = Vec::new();
        let mut interrupted = Vec::new();
        run(io::Cursor::new(&input), &mut whole).unwrap();
        run(
            Interrupting(Some(ErrorKind::Interrupted), &input),
            &mut interrupted,
        )
        .unwrap();
        assert_eq!(whole, interrupted);
    }

    struct StillOpen<'a>(&'a [u8]);

    impl Read for StillOpen<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let Self(bytes) = self;
            assert!(!bytes.is_empty(), "a read after the end record");
            bytes.read(buffer)
        }
    }

    #[test]
    fn bye_does_not_wait_for_the_input_to_close() {
        run(StillOpen(&session()), Vec::new()).unwrap();
    }

    struct Trickle<'a>(&'a [u8]);

    impl Read for Trickle<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let Self(bytes) = self;
            let Some((first, rest)) = bytes.split_first() else {
                return Ok(0);
            };
            buffer[0] = *first;
            *bytes = rest;
            Ok(1)
        }
    }

    #[test]
    fn one_byte_per_read_changes_nothing() {
        for input in [session(), after_hello(&[pcm(0, 10), pcm(11, 1)])] {
            let mut whole = Vec::new();
            let mut trickled = Vec::new();
            let first = run(io::Cursor::new(&input), &mut whole);
            let second = run(Trickle(&input), &mut trickled);
            assert_eq!(format!("{first:?}"), format!("{second:?}"));
            assert_eq!(whole, trickled);
        }
    }

    #[test]
    fn nothing_after_the_end_record_is_looked_at() {
        let clean = session();
        let mut noisy = session();
        noisy.extend(hello());
        noisy.extend_from_slice(b"not a record at all, and longer than a header");
        let mut first = Vec::new();
        let mut second = Vec::new();
        run(io::Cursor::new(clean), &mut first).unwrap();
        run(io::Cursor::new(noisy), &mut second).unwrap();
        assert_eq!(first, second);
    }

    #[derive(Default)]
    struct Flushed {
        pending: Vec<u8>,
        chunks: Vec<Vec<u8>>,
    }

    impl Write for Flushed {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.chunks.push(std::mem::take(&mut self.pending));
            Ok(())
        }
    }

    #[test]
    fn every_line_is_flushed_on_its_own() {
        let mut output = Flushed::default();
        run(io::Cursor::new(session()), &mut output).unwrap();
        let Flushed { pending, chunks } = output;
        assert_eq!(pending, b"");
        assert_eq!(chunks.len(), 7);
        for chunk in chunks {
            assert_eq!(lines(&chunk).len(), 1);
        }
    }

    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_output_means_the_reader_is_gone() {
        let error = run(io::Cursor::new(session()), Closed).unwrap_err();
        assert_eq!(error.exit_code(), 4);
        match error {
            WorkerError::ReaderGone(cause) => assert_eq!(cause.kind(), ErrorKind::BrokenPipe),
            other => panic!("unexpected error {other}"),
        }
    }

    #[derive(Debug, PartialEq)]
    enum Call {
        Start,
        Pcm(u64),
        Flush,
        Reset(u64),
    }

    #[derive(Default)]
    struct Scripted {
        calls: Vec<Call>,
        start_fails: bool,
        pcm_fails: bool,
        reset_fails: bool,
    }

    impl Engine for Scripted {
        fn name(&self) -> &'static str {
            "scripted"
        }

        fn start(&mut self, _: Rate, _: Lanes) -> Result<(), EngineError> {
            self.calls.push(Call::Start);
            if self.start_fails {
                return Err(EngineError::Failed("start".to_owned()));
            }
            Ok(())
        }

        fn pcm(&mut self, end: u64, _: &[f32]) -> Result<Vec<Unit>, EngineError> {
            self.calls.push(Call::Pcm(end));
            if self.pcm_fails {
                return Err(EngineError::Failed("pcm".to_owned()));
            }
            Ok(Vec::new())
        }

        fn flush(&mut self) -> Result<Vec<Unit>, EngineError> {
            self.calls.push(Call::Flush);
            Ok(vec![Unit {
                lane: 0,
                start: 0,
                end: 1,
                text: "held".to_owned(),
            }])
        }

        fn reset(&mut self, position: u64) -> Result<(), EngineError> {
            self.calls.push(Call::Reset(position));
            if self.reset_fails {
                return Err(EngineError::Failed("reset".to_owned()));
            }
            Ok(())
        }
    }

    #[test]
    fn an_engine_that_fails_to_start_is_never_ready() {
        let mut engine = Scripted {
            start_fails: true,
            ..Scripted::default()
        };
        let mut output = Vec::new();

        let error = run_with(io::Cursor::new(hello()), &mut output, &mut engine)
            .expect_err("a failed start");

        assert_eq!(error.to_string(), "the engine failed: start");
        assert_eq!(error.exit_code(), 2);
        assert_eq!(lines(&output), []);
    }

    #[test]
    fn the_reader_stops_at_the_gaps_the_backlog_holds() {
        let mut input = hello();
        for index in 0..6 {
            input.extend(gap(index, 1));
        }
        let (sender, receiver) = backlog(100);
        let reader = thread::spawn(move || read(io::Cursor::new(input), sender));

        assert!(receiver.sender_waits_before_it_ends());
        drop(receiver);
        reader.join().expect("the reader");
    }

    #[test]
    fn the_reader_stops_at_the_audio_the_backlog_holds() {
        let mut input = hello();
        for index in 0..20_u32 {
            input.extend(pcm(u64::from(index * RATE / 100), RATE / 100));
        }
        let (sender, receiver) = backlog(100);
        let reader = thread::spawn(move || read(io::Cursor::new(input), sender));

        assert!(receiver.sender_waits_before_it_ends());

        drop(receiver);
        reader.join().unwrap();
    }

    fn scripted_ready() -> Line {
        Line::Ready {
            protocol: PROTOCOL,
            engine: "scripted".to_owned(),
        }
    }

    fn held(id: u64) -> Line {
        Line::Phrase {
            lane: 0,
            id,
            start: 0,
            end: 1,
            text: "held".to_owned(),
        }
    }

    #[test]
    fn the_engine_is_flushed_before_a_gap_line_and_before_bye() {
        let input = after_hello(&[pcm(0, 10), gap(10, 5), end(15)]);
        let mut engine = Scripted::default();
        let mut output = Vec::new();
        run_with(io::Cursor::new(input), &mut output, &mut engine).unwrap();
        assert_eq!(
            lines(&output),
            [
                scripted_ready(),
                held(0),
                Line::Gap { start: 10, end: 15 },
                held(1),
                Line::Bye { position: 15 },
            ]
        );
        assert_eq!(
            engine.calls,
            [
                Call::Start,
                Call::Pcm(10),
                Call::Flush,
                Call::Reset(15),
                Call::Flush,
            ]
        );
    }

    #[test]
    fn an_engine_error_ends_the_loop_with_exit_code_2() {
        let input = after_hello(&[pcm(0, 10), end(10)]);
        let mut engine = Scripted {
            pcm_fails: true,
            ..Scripted::default()
        };
        let mut output = Vec::new();
        let error = run_with(io::Cursor::new(input), &mut output, &mut engine).unwrap_err();
        assert_eq!(error.exit_code(), 2, "{error}");
        assert_eq!(lines(&output), [scripted_ready()]);
    }

    #[test]
    fn a_failed_reset_prints_the_flushed_units_and_no_gap() {
        let input = after_hello(&[pcm(0, 10), gap(10, 5), end(15)]);
        let mut engine = Scripted {
            reset_fails: true,
            ..Scripted::default()
        };
        let mut output = Vec::new();
        let error = run_with(io::Cursor::new(input), &mut output, &mut engine).unwrap_err();
        assert_eq!(error.exit_code(), 2, "{error}");
        assert_eq!(lines(&output), [scripted_ready(), held(0)]);
    }
}
