use std::sync::Arc;

use speech_protocol::{Lanes, Rate};

use crate::engine::{Engine, EngineError, Unit};
use crate::greedy::{Decoder, Encoded, Scorer, Token};
use crate::mel::{FILTERS, Framer};
use crate::model::{LaneState, Model, PACKET};
use crate::place::Placer;
use crate::resample::Resampler;
use crate::words::{Held, Vocabulary, Words};

const NAME: &str = "gigaam-v4";
const SHORTEST_RUN: usize = 32;

pub trait Acoustics: Scorer {
    type State;

    /// Answers the state of a lane that has heard nothing.
    fn fresh(&self) -> Result<Self::State, EngineError>;

    /// Encodes the `frames` first mel frames of `mel`, one packet at most.
    fn encode(
        &mut self,
        state: &mut Self::State,
        mel: &[f32],
        frames: usize,
    ) -> Result<Encoded, EngineError>;
}

impl Acoustics for Model {
    type State = LaneState;

    fn fresh(&self) -> Result<LaneState, EngineError> {
        Model::fresh(self)
    }

    fn encode(
        &mut self,
        state: &mut LaneState,
        mel: &[f32],
        frames: usize,
    ) -> Result<Encoded, EngineError> {
        Model::encode(self, state, mel, frames)
    }
}

/// Stream turns the audio of one lane into tokens, one packet of mel frames at a time.
pub struct Stream<A: Acoustics> {
    state: A::State,
    resampler: Resampler,
    framer: Framer,
    framed: usize,
    decoder: Decoder,
}

impl<A: Acoustics> Stream<A> {
    pub fn new(acoustics: &A, rate: Rate) -> Result<Self, EngineError> {
        Ok(Self {
            state: acoustics.fresh()?,
            resampler: Resampler::new(rate),
            framer: Framer::default(),
            framed: 0,
            decoder: Decoder::default(),
        })
    }

    /// Push answers the tokens of every packet these samples completed, one entry per packet.
    pub fn push(
        &mut self,
        acoustics: &mut A,
        samples: &[f32],
    ) -> Result<Vec<Vec<Token>>, EngineError> {
        let samples = self.resampler.push(samples);
        self.framed += self.framer.push(&samples);

        let mut packets = Vec::new();
        while self.framer.pending() >= PACKET {
            packets.push(self.packet(acoustics)?);
        }
        Ok(packets)
    }

    /// Finish answers the tokens of all the audio that is left.
    pub fn finish(&mut self, acoustics: &mut A) -> Result<Vec<Token>, EngineError> {
        let samples = self.resampler.finish();
        self.framed += self.framer.push(&samples);
        if self.framed < SHORTEST_RUN {
            return Ok(Vec::new());
        }

        let mut tokens = Vec::new();
        while self.framer.pending() > 0 {
            tokens.extend(self.packet(acoustics)?);
        }
        Ok(tokens)
    }

    fn packet(&mut self, acoustics: &mut A) -> Result<Vec<Token>, EngineError> {
        let frames = self.framer.pending().min(PACKET);
        let mut mel = self.framer.take(frames);
        mel.resize(PACKET * FILTERS, 0.0);
        let encoded = acoustics.encode(&mut self.state, &mel, frames)?;
        self.decoder.decode(acoustics, &encoded)
    }
}

struct Lane<A: Acoustics> {
    number: u8,
    stream: Stream<A>,
    words: Words,
    placer: Placer,
}

impl<A: Acoustics> Lane<A> {
    fn place(&mut self, held: Held, units: &mut Vec<Unit>, unplaced: &mut u64) {
        let Held { first, last, text } = held;
        let Some((start, end)) = self.placer.place(first, last) else {
            *unplaced += 1;
            crate::report(format_args!(
                "no room on lane {} for the token frames {first} to {last}",
                self.number
            ));
            return;
        };
        units.push(Unit {
            lane: self.number,
            start,
            end,
            text,
        });
    }
}

struct Session<A: Acoustics> {
    rate: Rate,
    lanes: Vec<Lane<A>>,
}

/// GigaAm is the engine that recognizes speech, every lane on its own.
pub struct GigaAm<A: Acoustics> {
    acoustics: A,
    vocabulary: Arc<Vocabulary>,
    session: Option<Session<A>>,
    unplaced: u64,
}

impl<A: Acoustics> GigaAm<A> {
    pub fn new(acoustics: A, vocabulary: Arc<Vocabulary>) -> Self {
        Self {
            acoustics,
            vocabulary,
            session: None,
            unplaced: 0,
        }
    }

    /// Answers how many units were left out because the timeline had no room for them.
    pub fn unplaced(&self) -> u64 {
        self.unplaced
    }

    fn lanes(&self, rate: Rate, count: usize, base: u64) -> Result<Vec<Lane<A>>, EngineError> {
        let mut lanes = Vec::new();
        for number in (0..).take(count) {
            lanes.push(Lane {
                number,
                stream: Stream::new(&self.acoustics, rate)?,
                words: Words::new(Arc::clone(&self.vocabulary)),
                placer: Placer::new(rate, base),
            });
        }
        Ok(lanes)
    }
}

impl<A: Acoustics> Engine for GigaAm<A> {
    fn name(&self) -> &'static str {
        NAME
    }

    fn start(&mut self, rate: Rate, lanes: Lanes) -> Result<(), EngineError> {
        let lanes = self.lanes(rate, usize::from(lanes.get()), 0)?;
        self.session = Some(Session { rate, lanes });
        Ok(())
    }

    fn pcm(&mut self, end: u64, samples: &[f32]) -> Result<Vec<Unit>, EngineError> {
        let Some(Session { rate: _, lanes }) = &mut self.session else {
            return Err(EngineError::NotStarted);
        };
        for lane in lanes.iter_mut() {
            lane.placer.fed(end);
        }

        let count = lanes.len();
        let mut units = Vec::new();
        for (index, lane) in lanes.iter_mut().enumerate() {
            let mut track = Vec::with_capacity(samples.len() / count);
            for frame in samples.chunks_exact(count) {
                track.push(frame[index]);
            }
            for tokens in lane.stream.push(&mut self.acoustics, &track)? {
                if let Some(held) = lane.words.push(&tokens) {
                    lane.place(held, &mut units, &mut self.unplaced);
                }
            }
        }
        Ok(units)
    }

    fn flush(&mut self) -> Result<Vec<Unit>, EngineError> {
        let Some(Session { rate: _, lanes }) = &mut self.session else {
            return Err(EngineError::NotStarted);
        };
        let mut units = Vec::new();
        for lane in lanes {
            let tokens = lane.stream.finish(&mut self.acoustics)?;
            if let Some(held) = lane.words.finish(&tokens) {
                lane.place(held, &mut units, &mut self.unplaced);
            }
        }
        Ok(units)
    }

    fn reset(&mut self, position: u64) -> Result<(), EngineError> {
        let Some(Session { rate, lanes }) = &self.session else {
            return Err(EngineError::NotStarted);
        };
        let rate = *rate;
        let lanes = self.lanes(rate, lanes.len(), position)?;
        self.session = Some(Session { rate, lanes });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::greedy::{Hidden, Prediction};

    const BLANK: u32 = 1024;
    const WIDTH: usize = 16;
    const DEPTH: usize = 4;
    const ONE_PACKET: usize = 10_400;
    const FRAMES_130: usize = 20_960;
    const ONE_PACKET_48K: usize = 33_000;

    const PRI: u32 = 1;
    const VET: u32 = 2;
    const MIR: u32 = 3;
    const DA: u32 = 4;
    const NET: u32 = 5;

    type Packet = Vec<(usize, u32)>;

    #[derive(Debug, PartialEq)]
    struct Call {
        state: u32,
        frames: usize,
        values: usize,
    }

    #[derive(Debug)]
    struct State {
        number: u32,
        lane: usize,
        packets: usize,
    }

    #[derive(Default)]
    struct Scripted {
        scripts: Vec<Vec<Packet>>,
        states: Cell<u32>,
        broken: Cell<bool>,
        calls: Vec<Call>,
        loud: Vec<u32>,
    }

    impl Scripted {
        fn of(scripts: &[Vec<Packet>]) -> Self {
            Self {
                scripts: scripts.to_vec(),
                ..Self::default()
            }
        }
    }

    impl Scorer for Scripted {
        fn predict(&mut self, label: i64, state: &Hidden) -> Result<Prediction, EngineError> {
            Ok(Prediction {
                dec: vec![label as f32],
                hidden: state.clone(),
            })
        }

        fn best(&mut self, frame: &[f32], prediction: &Prediction) -> Result<usize, EngineError> {
            let mut next = 0;
            for (index, id) in frame.iter().enumerate() {
                if *id != BLANK as f32 && *id == prediction.dec[0] {
                    next = index + 1;
                }
            }
            Ok(frame.get(next).map_or(BLANK as usize, |id| *id as usize))
        }
    }

    impl Acoustics for Scripted {
        type State = State;

        fn fresh(&self) -> Result<State, EngineError> {
            if self.broken.get() {
                return Err(EngineError::Failed("fresh".to_owned()));
            }
            let number = self.states.get();
            self.states.set(number + 1);
            Ok(State {
                number,
                lane: number as usize % self.scripts.len(),
                packets: 0,
            })
        }

        fn encode(
            &mut self,
            state: &mut State,
            mel: &[f32],
            frames: usize,
        ) -> Result<Encoded, EngineError> {
            self.calls.push(Call {
                state: state.number,
                frames,
                values: mel.len(),
            });
            for value in &mel[..FILTERS] {
                if *value > -10.0 {
                    self.loud.push(state.number);
                    break;
                }
            }
            let valid = frames.div_ceil(4);
            let mut data = vec![BLANK as f32; DEPTH * WIDTH];
            let mut taken = [0; WIDTH];
            if let Some(packet) = self.scripts[state.lane].get(state.packets) {
                for (frame, id) in packet {
                    if *frame < valid {
                        data[taken[*frame] * WIDTH + frame] = *id as f32;
                        taken[*frame] += 1;
                    }
                }
            }
            state.packets += 1;
            Ok(Encoded {
                data,
                width: WIDTH,
                valid,
            })
        }
    }

    fn vocabulary() -> Arc<Vocabulary> {
        let mut pieces = vec![
            "<unk>",
            "\u{2581}при",
            "вет",
            "\u{2581}мир",
            "\u{2581}да",
            "нет",
        ];
        pieces.resize(1024, "x");
        let text = pieces.join("\n");
        Arc::new(Vocabulary::parse(&text).expect("1024 lines"))
    }

    fn rate(hz: u32) -> Rate {
        Rate::new(hz).expect("a protocol rate")
    }

    fn started(hz: u32, scripts: &[Vec<Packet>]) -> GigaAm<Scripted> {
        let mut engine = GigaAm::new(Scripted::of(scripts), vocabulary());
        let lanes = Lanes::new(scripts.len() as u8).expect("a lane count");
        engine.start(rate(hz), lanes).expect("scripted lanes");
        engine
    }

    fn silence(frames: usize, lanes: usize) -> Vec<f32> {
        vec![0.0; frames * lanes]
    }

    fn unit(lane: u8, start: u64, end: u64, text: &str) -> Unit {
        Unit {
            lane,
            start,
            end,
            text: text.to_owned(),
        }
    }

    fn call(state: u32, frames: usize) -> Call {
        Call {
            state,
            frames,
            values: PACKET * FILTERS,
        }
    }

    fn spoken() -> Vec<Packet> {
        vec![
            vec![(2, PRI), (5, VET), (9, MIR)],
            vec![(0, NET), (15, DA)],
            vec![],
            vec![(15, PRI), (15, VET), (15, MIR)],
            vec![(3, DA)],
        ]
    }

    #[test]
    fn nothing_is_encoded_before_a_whole_packet_of_mel() {
        let mut acoustics = Scripted::of(&[vec![]]);
        let mut stream = Stream::new(&acoustics, rate(16_000)).expect("a lane");

        let packets = stream.push(&mut acoustics, &silence(ONE_PACKET - 1, 1));

        assert_eq!(packets.expect("a push"), Vec::<Vec<Token>>::new());
        assert_eq!(acoustics.calls, []);
        let packets = stream.push(&mut acoustics, &silence(1, 1));
        assert_eq!(packets.expect("a push"), [vec![]]);
        assert_eq!(acoustics.calls, [call(0, PACKET)]);
    }

    #[test]
    fn whole_packets_are_encoded_and_the_rest_waits_for_finish() {
        let mut acoustics = Scripted::of(&[vec![vec![(1, PRI)], vec![], vec![(0, VET)]]]);
        let mut stream = Stream::new(&acoustics, rate(16_000)).expect("a lane");

        let packets = stream.push(&mut acoustics, &silence(FRAMES_130, 1));

        let first = vec![Token { id: PRI, frame: 1 }];
        assert_eq!(packets.expect("a push"), [first, vec![]]);
        assert_eq!(stream.framer.pending(), 2);
        let tokens = stream.finish(&mut acoustics).expect("a finish");
        assert_eq!(tokens, [Token { id: VET, frame: 32 }]);
        assert_eq!(
            acoustics.calls,
            [call(0, PACKET), call(0, PACKET), call(0, 2)]
        );
    }

    #[test]
    fn finish_after_whole_packets_encodes_nothing() {
        let mut acoustics = Scripted::of(&[vec![]]);
        let mut stream = Stream::new(&acoustics, rate(16_000)).expect("a lane");
        stream
            .push(&mut acoustics, &silence(ONE_PACKET, 1))
            .expect("a push");

        let tokens = stream.finish(&mut acoustics).expect("a finish");

        assert_eq!(tokens, []);
        assert_eq!(acoustics.calls, [call(0, PACKET)]);
    }

    #[test]
    fn a_run_too_short_for_a_word_is_not_encoded() {
        let one_frame_short = 320 + 30 * 160;
        let mut acoustics = Scripted::of(&[vec![]]);

        let mut stream = Stream::new(&acoustics, rate(16_000)).expect("a lane");
        stream
            .push(&mut acoustics, &silence(one_frame_short, 1))
            .expect("a push");
        stream.finish(&mut acoustics).expect("a finish");
        assert_eq!(acoustics.calls, []);

        let mut stream = Stream::new(&acoustics, rate(16_000)).expect("a lane");
        stream
            .push(&mut acoustics, &silence(one_frame_short + 160, 1))
            .expect("a push");
        stream.finish(&mut acoustics).expect("a finish");
        assert_eq!(acoustics.calls, [call(1, 32)]);
    }

    #[test]
    fn two_lanes_keep_their_own_states() {
        let mut engine = started(16_000, &[vec![vec![(0, PRI)]], vec![vec![(1, DA)]]]);

        let mut units = engine
            .pcm(FRAMES_130 as u64, &silence(FRAMES_130, 2))
            .expect("a record");
        units.extend(engine.flush().expect("a flush"));

        assert_eq!(units, [unit(0, 0, 640, " при"), unit(1, 640, 1280, " да")]);
        assert_eq!(
            engine.acoustics.calls,
            [
                call(0, PACKET),
                call(0, PACKET),
                call(1, PACKET),
                call(1, PACKET),
                call(0, 2),
                call(1, 2),
            ]
        );
    }

    #[test]
    fn a_record_is_split_into_its_lanes() {
        let mut engine = started(16_000, &[vec![], vec![]]);
        let mut samples = Vec::new();
        for _ in 0..ONE_PACKET {
            samples.push(0.0);
            samples.push(0.5);
        }
        samples.truncate(samples.len() - 2);

        engine.pcm(ONE_PACKET as u64, &samples).expect("a record");

        assert_eq!(engine.acoustics.calls, []);
        engine
            .pcm(ONE_PACKET as u64 + 1, &[0.0, 0.5])
            .expect("a record");
        assert_eq!(engine.acoustics.calls, [call(0, PACKET), call(1, PACKET)]);
        assert_eq!(engine.acoustics.loud, [1]);
    }

    #[test]
    fn a_reset_starts_fresh_lanes_at_the_new_base() {
        let script = vec![vec![(0, PRI)]];
        let mut engine = started(16_000, &[script.clone(), script]);
        engine.pcm(100, &silence(100, 2)).expect("a record");
        engine.flush().expect("a flush");
        engine.acoustics.calls.clear();

        engine.reset(5_000).expect("fresh lanes");
        let end = 5_000 + ONE_PACKET as u64;
        engine.pcm(end, &silence(ONE_PACKET, 2)).expect("a record");
        let units = engine.flush().expect("a flush");

        assert_eq!(
            units,
            [unit(0, 5_000, 5_640, " при"), unit(1, 5_000, 5_640, " при")]
        );
        assert_eq!(engine.acoustics.calls, [call(2, PACKET), call(3, PACKET)]);
    }

    #[test]
    fn one_lane_works() {
        let mut engine = started(48_000, &[spoken()]);

        let units = engine
            .pcm(ONE_PACKET_48K as u64, &silence(ONE_PACKET_48K, 1))
            .expect("a record");

        assert_eq!(units, [unit(0, 3_840, 11_520, " привет")]);
    }

    #[test]
    fn a_flushed_unit_is_cut_to_the_frames_received() {
        let mut engine = started(16_000, &[vec![vec![(10, PRI)]]]);
        let frames = 160 * 40 + 320;
        engine
            .pcm(frames as u64, &silence(frames, 1))
            .expect("a record");

        let units = engine.flush().expect("a flush");

        assert_eq!(units, [unit(0, 6_400, 6_720, " при")]);
        assert_eq!(engine.unplaced(), 0);
    }

    #[test]
    fn a_unit_is_placed_against_the_end_of_the_record_that_released_it() {
        let mut engine = started(16_000, &[vec![vec![(15, PRI), (15, MIR)]]]);
        let first = engine.pcm(100, &silence(100, 1)).expect("a record");
        let rest = ONE_PACKET - 100;

        let units = engine
            .pcm(ONE_PACKET as u64, &silence(rest, 1))
            .expect("a record");

        assert_eq!(first, []);
        assert_eq!(units, [unit(0, 9_600, 10_240, " при")]);
    }

    fn by_lane(frames: usize, record: usize) -> [Vec<Unit>; 2] {
        let mut engine = started(48_000, &[spoken(), spoken()[1..].to_vec()]);
        let mut units = Vec::new();
        let mut end = 0;
        while end < frames {
            let count = record.min(frames - end);
            end += count;
            units.extend(
                engine
                    .pcm(end as u64, &silence(count, 2))
                    .expect("a record"),
            );
        }
        units.extend(engine.flush().expect("a flush"));
        assert_eq!(engine.unplaced(), 0);

        let mut lanes = [Vec::new(), Vec::new()];
        for unit in units {
            lanes[usize::from(unit.lane)].push(unit);
        }
        lanes
    }

    #[test]
    fn record_sizes_change_neither_the_texts_nor_the_positions() {
        let frames = 48_000 * 4;

        let small = by_lane(frames, 480);
        let large = by_lane(frames, 30_720);

        assert!(small[0].len() > 2, "{small:?}");
        assert!(small[1].len() > 2, "{small:?}");
        assert_eq!(small, large);
    }

    #[test]
    fn a_word_on_the_frame_of_a_released_unit_still_has_room() {
        let script = vec![vec![(2, PRI), (15, VET), (15, MIR)]];
        let mut engine = started(48_000, &[script]);
        let received = ONE_PACKET_48K as u64;

        let mut units = engine
            .pcm(received, &silence(ONE_PACKET_48K, 1))
            .expect("a record");
        units.extend(engine.flush().expect("a flush"));
        engine.reset(40_000).expect("fresh lanes");
        units.extend(
            engine
                .pcm(40_000 + received, &silence(ONE_PACKET_48K, 1))
                .expect("a record"),
        );
        units.extend(engine.flush().expect("a flush"));

        assert_eq!(
            units,
            [
                unit(0, 3_840, 30_720, " привет"),
                unit(0, 30_720, 30_721, " мир"),
                unit(0, 43_840, 70_720, " привет"),
                unit(0, 70_720, 70_721, " мир"),
            ]
        );
        assert_eq!(engine.unplaced(), 0);
    }

    #[test]
    fn a_unit_with_no_room_is_counted_and_left_out() {
        let mut engine = started(16_000, &[vec![vec![(2, PRI), (5, MIR)]]]);

        let mut units = engine.pcm(100, &silence(ONE_PACKET, 1)).expect("a record");
        units.extend(engine.flush().expect("a flush"));

        assert_eq!(units, []);
        assert_eq!(engine.unplaced(), 2);
    }

    #[test]
    fn a_reset_fails_when_a_fresh_state_does() {
        let mut engine = started(16_000, &[vec![]]);
        engine.acoustics.broken.set(true);

        let error = engine.reset(500).expect_err("no fresh state");

        assert_eq!(error.to_string(), "the engine failed: fresh");
    }

    #[test]
    fn an_engine_that_was_not_started_takes_nothing() {
        let mut engine = GigaAm::new(Scripted::default(), vocabulary());

        let Err(EngineError::NotStarted) = engine.pcm(1, &[0.0]) else {
            panic!("audio was taken before the start");
        };
        let Err(EngineError::NotStarted) = engine.flush() else {
            panic!("a flush passed before the start");
        };
        let Err(EngineError::NotStarted) = engine.reset(1) else {
            panic!("a reset passed before the start");
        };
        assert_eq!(engine.name(), "gigaam-v4");
    }
}
