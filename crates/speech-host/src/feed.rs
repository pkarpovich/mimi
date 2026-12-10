use speech_protocol::{FRAMES_MAX, Header, Hello, Kind, Lanes, PROTOCOL, Rate};
use thiserror::Error;

use crate::tee::{Block, Ending};

const LANES: u8 = 2;

/// Entry is what the ledger has to know about one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    Hello,
    Pcm { end: u64 },
    Gap { start: u64, end: u64 },
    End { position: u64 },
}

/// Outgoing is one record ready to be written to the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub entry: Entry,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FeedError {
    #[error("a block at position {position} arrived where {expected} was expected")]
    BlockBeforeExpected { position: u64, expected: u64 },
    #[error("a block at {rate:?} followed blocks at {first:?}")]
    RateChanged { first: Rate, rate: Rate },
    #[error("a block of {frames} frames holds {samples} samples")]
    SampleCount { frames: u32, samples: usize },
    #[error("the recording ends at {position}, before position {expected} already sent")]
    EndingBeforeExpected { position: u64, expected: u64 },
    #[error("{frames} frames at position {position} end past the last position")]
    PositionOverflow { position: u64, frames: u32 },
}

/// Feed turns the writer's blocks into the records of the wire, every hole made explicit.
#[derive(Debug, Default)]
pub struct Feed {
    rate: Option<Rate>,
    expected: u64,
}

impl Feed {
    /// block answers the records that carry this block and whatever was lost before it.
    pub fn block(&mut self, block: &Block) -> Result<Vec<Outgoing>, FeedError> {
        let Block {
            rate,
            position,
            frames,
            samples,
        } = block;
        let (rate, position, frames) = (*rate, *position, *frames);
        if u64::try_from(samples.len()).ok() != Some(u64::from(frames) * u64::from(LANES)) {
            return Err(FeedError::SampleCount {
                frames,
                samples: samples.len(),
            });
        }
        if let Some(first) = self.rate
            && first != rate
        {
            return Err(FeedError::RateChanged { first, rate });
        }
        if position < self.expected {
            return Err(FeedError::BlockBeforeExpected {
                position,
                expected: self.expected,
            });
        }

        if position.checked_add(u64::from(frames)).is_none() {
            return Err(FeedError::PositionOverflow { position, frames });
        }

        let mut records = Vec::new();
        if self.rate.is_none() {
            records.push(hello(rate));
        }
        gaps(self.expected, position, &mut records);
        let mut end = position;
        for samples in samples.chunks(FRAMES_MAX as usize * usize::from(LANES)) {
            let frames = (samples.len() / usize::from(LANES)) as u32;
            let start = end;
            end = start.saturating_add(u64::from(frames));
            let mut payload = Vec::with_capacity(size_of_val(samples));
            for sample in samples {
                payload.extend_from_slice(&sample.to_le_bytes());
            }
            records.push(record(
                Entry::Pcm { end },
                Kind::Pcm,
                frames,
                start,
                &payload,
            ));
        }
        self.rate = Some(rate);
        self.expected = end;
        Ok(records)
    }

    /// finish answers the lost tail and the end record, or nothing if no block was ever sent.
    pub fn finish(&mut self, ending: Ending) -> Result<Vec<Outgoing>, FeedError> {
        let position = match ending {
            Ending::Whole { position } | Ending::Failed { position } => position,
            Ending::Unsupported => return Ok(Vec::new()),
        };
        if self.rate.is_none() {
            return Ok(Vec::new());
        }
        if position < self.expected {
            return Err(FeedError::EndingBeforeExpected {
                position,
                expected: self.expected,
            });
        }
        let mut records = Vec::new();
        gaps(self.expected, position, &mut records);
        records.push(record(Entry::End { position }, Kind::End, 0, position, &[]));
        self.expected = position;
        Ok(records)
    }
}

fn hello(rate: Rate) -> Outgoing {
    let hello = Hello {
        protocol: PROTOCOL,
        rate,
        lanes: Lanes::new(LANES).expect("two lanes are within the limit"),
    };
    record(Entry::Hello, Kind::Hello, 0, 0, &hello.payload())
}

fn gaps(from: u64, to: u64, records: &mut Vec<Outgoing>) {
    let mut start = from;
    while start < to {
        let frames = u32::try_from(to.saturating_sub(start)).unwrap_or(u32::MAX);
        let end = start.saturating_add(u64::from(frames));
        records.push(record(
            Entry::Gap { start, end },
            Kind::Gap,
            frames,
            start,
            &[],
        ));
        start = end;
    }
}

fn record(entry: Entry, kind: Kind, frames: u32, position: u64, payload: &[u8]) -> Outgoing {
    let header = Header {
        kind,
        frames,
        position,
        payload_len: u32::try_from(payload.len()).expect("a payload is at most FRAMES_MAX frames"),
    };
    let mut bytes = header.encode().to_vec();
    bytes.extend_from_slice(payload);
    Outgoing { entry, bytes }
}

#[cfg(test)]
mod tests {
    use speech_protocol::{Record, Records};

    use super::*;

    fn rate() -> Rate {
        Rate::new(24_000).unwrap()
    }

    fn block(position: u64, frames: u32) -> Block {
        let mut samples = Vec::new();
        for index in 0..frames * 2 {
            samples.push(index as f32);
        }
        Block {
            rate: rate(),
            position,
            frames,
            samples,
        }
    }

    fn hello_record() -> Record {
        Record::Hello(Hello {
            protocol: PROTOCOL,
            rate: rate(),
            lanes: Lanes::new(2).unwrap(),
        })
    }

    fn pcm_record(block: &Block) -> Record {
        Record::Pcm {
            position: block.position,
            frames: block.frames,
            samples: block.samples.clone(),
        }
    }

    fn decoded(stream: &mut Records, outgoing: &[Outgoing]) -> Vec<(Entry, Record)> {
        let mut found = Vec::new();
        for Outgoing { entry, bytes } in outgoing {
            let mut rest = bytes.as_slice();
            let mut record = None;
            while !rest.is_empty() {
                assert!(record.is_none(), "bytes follow the record");
                let (consumed, next) = stream.feed(rest).unwrap();
                rest = &rest[consumed..];
                record = next;
            }
            found.push((*entry, record.unwrap()));
        }
        found
    }

    #[test]
    fn first_block_gives_hello_then_pcm() {
        let mut feed = Feed::default();
        let first = block(0, 3);
        let outgoing = feed.block(&first).unwrap();
        assert_eq!(
            decoded(&mut Records::default(), &outgoing),
            [
                (Entry::Hello, hello_record()),
                (Entry::Pcm { end: 3 }, pcm_record(&first)),
            ]
        );
    }

    #[test]
    fn contiguous_blocks_give_no_gap() {
        let mut feed = Feed::default();
        let mut stream = Records::default();
        decoded(&mut stream, &feed.block(&block(0, 3)).unwrap());
        let second = block(3, 2);
        let outgoing = feed.block(&second).unwrap();
        assert_eq!(
            decoded(&mut stream, &outgoing),
            [(Entry::Pcm { end: 5 }, pcm_record(&second))]
        );
    }

    #[test]
    fn holes_at_the_head_the_middle_and_the_tail_each_give_one_gap() {
        let mut feed = Feed::default();
        let mut stream = Records::default();
        let first = block(5, 2);
        let outgoing = feed.block(&first).unwrap();
        assert_eq!(
            decoded(&mut stream, &outgoing),
            [
                (Entry::Hello, hello_record()),
                (
                    Entry::Gap { start: 0, end: 5 },
                    Record::Gap {
                        position: 0,
                        frames: 5
                    }
                ),
                (Entry::Pcm { end: 7 }, pcm_record(&first)),
            ]
        );

        let second = block(10, 2);
        let outgoing = feed.block(&second).unwrap();
        assert_eq!(
            decoded(&mut stream, &outgoing),
            [
                (
                    Entry::Gap { start: 7, end: 10 },
                    Record::Gap {
                        position: 7,
                        frames: 3
                    }
                ),
                (Entry::Pcm { end: 12 }, pcm_record(&second)),
            ]
        );

        let outgoing = feed.finish(Ending::Whole { position: 20 }).unwrap();
        assert_eq!(
            decoded(&mut stream, &outgoing),
            [
                (
                    Entry::Gap { start: 12, end: 20 },
                    Record::Gap {
                        position: 12,
                        frames: 8
                    }
                ),
                (Entry::End { position: 20 }, Record::End { position: 20 }),
            ]
        );
        assert_eq!(stream.finish(), Ok(()));
    }

    #[test]
    fn hole_longer_than_a_record_holds_gives_consecutive_gaps() {
        let mut feed = Feed::default();
        let mut stream = Records::default();
        decoded(&mut stream, &feed.block(&block(0, 1)).unwrap());
        let longest = u64::from(u32::MAX);
        let position = 1 + longest * 2 + 7;
        let outgoing = feed.finish(Ending::Failed { position }).unwrap();
        let gap = |start: u64, frames: u32| {
            (
                Entry::Gap {
                    start,
                    end: start + u64::from(frames),
                },
                Record::Gap {
                    position: start,
                    frames,
                },
            )
        };
        assert_eq!(
            decoded(&mut stream, &outgoing),
            [
                gap(1, u32::MAX),
                gap(1 + longest, u32::MAX),
                gap(1 + longest * 2, 7),
                (Entry::End { position }, Record::End { position }),
            ]
        );
    }

    #[test]
    fn block_longer_than_a_record_holds_is_split_into_contiguous_records() {
        let mut feed = Feed::default();
        let long = block(4, FRAMES_MAX * 2 + 3);
        let outgoing = feed.block(&long).unwrap();
        let records = decoded(&mut Records::default(), &outgoing);

        let mut position = 4;
        let mut samples = Vec::new();
        let mut lengths = Vec::new();
        for (entry, record) in &records[2..] {
            let Record::Pcm {
                position: start,
                frames,
                samples: piece,
            } = record
            else {
                panic!("not pcm");
            };
            assert_eq!(*start, position);
            position += u64::from(*frames);
            assert_eq!(*entry, Entry::Pcm { end: position });
            lengths.push(*frames);
            samples.extend_from_slice(piece);
        }
        assert_eq!(lengths, [FRAMES_MAX, FRAMES_MAX, 3]);
        assert_eq!(samples, long.samples);
    }

    #[test]
    fn finish_with_nothing_sent_answers_nothing() {
        for ending in [
            Ending::Whole { position: 0 },
            Ending::Failed { position: 9 },
            Ending::Unsupported,
        ] {
            assert_eq!(Feed::default().finish(ending), Ok(Vec::new()));
        }
    }

    #[test]
    fn block_before_the_expected_position_is_refused() {
        let mut feed = Feed::default();
        feed.block(&block(0, 3)).unwrap();
        assert_eq!(
            feed.block(&block(2, 1)),
            Err(FeedError::BlockBeforeExpected {
                position: 2,
                expected: 3
            })
        );
    }

    #[test]
    fn rate_that_differs_from_the_first_is_refused() {
        let mut feed = Feed::default();
        feed.block(&block(0, 3)).unwrap();
        let other = Rate::new(48_000).unwrap();
        let changed = Block {
            rate: other,
            ..block(3, 1)
        };
        assert_eq!(
            feed.block(&changed),
            Err(FeedError::RateChanged {
                first: rate(),
                rate: other
            })
        );
    }

    #[test]
    fn samples_that_disagree_with_the_frames_are_refused() {
        let short = Block {
            frames: 3,
            ..block(0, 2)
        };
        assert_eq!(
            Feed::default().block(&short),
            Err(FeedError::SampleCount {
                frames: 3,
                samples: 4
            })
        );
    }

    #[test]
    fn ending_before_the_expected_position_is_refused() {
        let mut feed = Feed::default();
        feed.block(&block(0, 3)).unwrap();
        assert_eq!(
            feed.finish(Ending::Whole { position: 2 }),
            Err(FeedError::EndingBeforeExpected {
                position: 2,
                expected: 3
            })
        );
    }

    #[test]
    fn position_that_overflows_is_refused() {
        let mut feed = Feed::default();
        let last = u64::MAX - 1;
        assert_eq!(
            feed.block(&block(last, 2)),
            Err(FeedError::PositionOverflow {
                position: last,
                frames: 2
            })
        );
    }
}
