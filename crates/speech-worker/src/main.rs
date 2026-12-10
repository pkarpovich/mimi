#![forbid(unsafe_code)]

use std::io::{self, ErrorKind, Read, Write};
use std::process::ExitCode;

use speech_protocol::{Hello, Lanes, Line, PROTOCOL, Record, RecordError, Records};
use thiserror::Error;

const ENGINE: &str = "inert";
const READ_LEN: usize = 8192;

#[derive(Debug, Error)]
enum WorkerError {
    #[error(transparent)]
    Record(#[from] RecordError),
    #[error("the first record is not hello")]
    BeforeHello,
    #[error("protocol {0} is not spoken here")]
    Protocol(u32),
    #[error("a record at position {found} does not continue the stream at {expected}")]
    Position { expected: u64, found: u64 },
    #[error("the input ended without an end record")]
    RecorderGone,
    #[error("the input cannot be read: {0}")]
    Input(io::Error),
    #[error("a line cannot be written: {0}")]
    ReaderGone(io::Error),
}

impl WorkerError {
    fn exit_code(&self) -> u8 {
        match self {
            WorkerError::Record(_)
            | WorkerError::BeforeHello
            | WorkerError::Protocol(_)
            | WorkerError::Position { .. } => 2,
            WorkerError::RecorderGone | WorkerError::Input(_) => 3,
            WorkerError::ReaderGone(_) => 4,
        }
    }
}

enum Flow {
    Continue,
    Ended,
}

struct Session {
    rate: u64,
    lanes: Lanes,
    held: u64,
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

    fn phrases(&mut self, lanes: Lanes, start: u64, end: u64) -> Result<(), WorkerError> {
        let Some(frames @ 1..) = end.checked_sub(start) else {
            return Ok(());
        };
        for lane in 0..lanes.get() {
            let id = self.next_id;
            self.next_id += 1;
            self.print(&Line::Phrase {
                lane,
                id,
                start,
                end,
                text: format!("{frames} frames"),
            })?;
        }
        Ok(())
    }
}

struct Worker<W> {
    session: Option<Session>,
    printer: Printer<W>,
}

impl<W: Write> Worker<W> {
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
                self.session = Some(Session {
                    rate: u64::from(rate.get()),
                    lanes,
                    held: 0,
                    end: 0,
                });
                self.printer.print(&Line::Ready {
                    protocol: PROTOCOL,
                    engine: ENGINE.to_owned(),
                })?;
                Ok(Flow::Continue)
            }
            Record::Pcm {
                position,
                frames,
                samples: _,
            } => {
                let Some(session) = &mut self.session else {
                    return Err(WorkerError::BeforeHello);
                };
                session.end = session.range_end(position, frames)?;
                while let Some(stop) = session.held.checked_add(session.rate)
                    && stop <= session.end
                {
                    self.printer.phrases(session.lanes, session.held, stop)?;
                    session.held = stop;
                }
                Ok(Flow::Continue)
            }
            Record::Gap { position, frames } => {
                let Some(session) = &mut self.session else {
                    return Err(WorkerError::BeforeHello);
                };
                let end = session.range_end(position, frames)?;
                self.printer
                    .phrases(session.lanes, session.held, session.end)?;
                self.printer.print(&Line::Gap {
                    start: position,
                    end,
                })?;
                session.held = end;
                session.end = end;
                Ok(Flow::Continue)
            }
            Record::End { position } => {
                let Some(session) = &self.session else {
                    return Err(WorkerError::BeforeHello);
                };
                session.expect(position)?;
                self.printer
                    .phrases(session.lanes, session.held, session.end)?;
                self.printer.print(&Line::Bye { position })?;
                Ok(Flow::Ended)
            }
        }
    }
}

fn run(mut input: impl Read, output: impl Write) -> Result<(), WorkerError> {
    let mut records = Records::default();
    let mut worker = Worker {
        session: None,
        printer: Printer { output, next_id: 0 },
    };
    let mut buffer = [0; READ_LEN];
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(WorkerError::Input(error)),
        };
        let mut rest = &buffer[..count];
        while !rest.is_empty() {
            let (consumed, record) = records.feed(rest)?;
            rest = &rest[consumed..];
            let Some(record) = record else { continue };
            match worker.accept(record)? {
                Flow::Continue => {}
                Flow::Ended => return Ok(()),
            }
        }
    }
    records.finish()?;
    Err(WorkerError::RecorderGone)
}

fn main() -> ExitCode {
    let Err(error) = run(io::stdin().lock(), io::stdout().lock()) else {
        return ExitCode::SUCCESS;
    };
    // `eprintln!` panics on a closed stderr, which a dead recorder leaves behind.
    let _ = writeln!(io::stderr(), "mimi-speech: {error}");
    ExitCode::from(error.exit_code())
}

#[cfg(test)]
mod tests {
    use speech_protocol::{Header, Kind, Lines, Rate};

    use super::*;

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
                Line::Bye { .. } => panic!("a refused stream got a bye"),
                Line::Ready { .. } | Line::Phrase { .. } | Line::Gap { .. } => {}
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
}
