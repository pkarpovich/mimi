#![forbid(unsafe_code)]

mod hello;
mod lines;
mod records;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use hello::{Hello, PROTOCOL, RATE_MAX, RATE_MIN, Rate};
pub use lines::{LINE_MAX, Line, LineError, Lines};
pub use records::{Record, Records};

pub const MAGIC: [u8; 4] = *b"mimi";
pub const HEADER_LEN: usize = 24;
pub const HELLO_MAX: u32 = 4096;
pub const FRAMES_MAX: u32 = 65_536;
pub const LANES_MAX: u8 = 8;
pub const EXIT_NO_MODEL: u8 = 5;
const SAMPLE_LEN: u32 = 4;

/// Lanes is the number of interleaved channels in a pcm payload, from 1 to `LANES_MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Lanes(u8);

impl Lanes {
    pub fn new(count: u8) -> Option<Self> {
        if count == 0 || count > LANES_MAX {
            return None;
        }
        Some(Self(count))
    }

    pub fn get(self) -> u8 {
        let Self(count) = self;
        count
    }
}

impl TryFrom<u8> for Lanes {
    type Error = String;

    fn try_from(count: u8) -> Result<Self, Self::Error> {
        let Some(lanes) = Self::new(count) else {
            return Err(format!("{count} lanes are out of range"));
        };
        Ok(lanes)
    }
}

impl From<Lanes> for u8 {
    fn from(lanes: Lanes) -> Self {
        lanes.get()
    }
}

/// millis converts a position to milliseconds, rounding down.
pub fn millis(frames: u64, rate: u32) -> Option<u64> {
    let millis = (u128::from(frames) * 1000).checked_div(u128::from(rate))?;
    u64::try_from(millis).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Hello,
    Pcm,
    Gap,
    End,
}

impl Kind {
    fn byte(self) -> u8 {
        match self {
            Kind::Hello => 1,
            Kind::Pcm => 2,
            Kind::Gap => 3,
            Kind::End => 4,
        }
    }

    fn from_byte(byte: u8) -> Result<Self, RecordError> {
        match byte {
            1 => Ok(Kind::Hello),
            2 => Ok(Kind::Pcm),
            3 => Ok(Kind::Gap),
            4 => Ok(Kind::End),
            unknown => Err(RecordError::UnknownKind(unknown)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RecordError {
    #[error("the record starts with {0:?} instead of the magic")]
    BadMagic([u8; 4]),
    #[error("record kind {0} is unknown")]
    UnknownKind(u8),
    #[error("a reserved header byte is not zero")]
    ReservedNotZero,
    #[error("a pcm record arrived before hello")]
    PcmBeforeHello,
    #[error("a {kind:?} record cannot carry {frames} frames")]
    Frames { kind: Kind, frames: u32 },
    #[error("a hello record cannot stand at position {0}")]
    HelloPosition(u64),
    #[error("a hello payload of {0} bytes is over the limit")]
    HelloTooLong(u32),
    #[error("a {kind:?} record of {frames} frames cannot carry {payload_len} payload bytes")]
    PayloadLength {
        kind: Kind,
        frames: u32,
        payload_len: u32,
    },
    #[error("{frames} frames at position {position} end past the last position")]
    RangeOverflow { position: u64, frames: u32 },
    #[error("a second hello record arrived")]
    SecondHello,
    #[error("the hello payload does not decode: {0}")]
    HelloPayload(String),
    #[error("the stream ends inside a record")]
    Truncated,
}

/// Header is the fixed 24-byte start of every record the recorder sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub kind: Kind,
    pub frames: u32,
    pub position: u64,
    pub payload_len: u32,
}

impl Header {
    pub fn encode(self) -> [u8; HEADER_LEN] {
        let Self {
            kind,
            frames,
            position,
            payload_len,
        } = self;
        let [m0, m1, m2, m3] = MAGIC;
        let [f0, f1, f2, f3] = frames.to_le_bytes();
        let [p0, p1, p2, p3, p4, p5, p6, p7] = position.to_le_bytes();
        let [l0, l1, l2, l3] = payload_len.to_le_bytes();
        [
            m0,
            m1,
            m2,
            m3,
            kind.byte(),
            0,
            0,
            0,
            f0,
            f1,
            f2,
            f3,
            p0,
            p1,
            p2,
            p3,
            p4,
            p5,
            p6,
            p7,
            l0,
            l1,
            l2,
            l3,
        ]
    }

    /// Decodes and validates a header; `lanes` is what hello announced, or `None` before it.
    pub fn decode(bytes: &[u8; HEADER_LEN], lanes: Option<Lanes>) -> Result<Self, RecordError> {
        let [
            m0,
            m1,
            m2,
            m3,
            kind,
            r0,
            r1,
            r2,
            f0,
            f1,
            f2,
            f3,
            p0,
            p1,
            p2,
            p3,
            p4,
            p5,
            p6,
            p7,
            l0,
            l1,
            l2,
            l3,
        ] = *bytes;
        let magic = [m0, m1, m2, m3];
        if magic != MAGIC {
            return Err(RecordError::BadMagic(magic));
        }
        let kind = Kind::from_byte(kind)?;
        if [r0, r1, r2] != [0; 3] {
            return Err(RecordError::ReservedNotZero);
        }
        let frames = u32::from_le_bytes([f0, f1, f2, f3]);
        let position = u64::from_le_bytes([p0, p1, p2, p3, p4, p5, p6, p7]);
        let payload_len = u32::from_le_bytes([l0, l1, l2, l3]);

        let wrong_frames = RecordError::Frames { kind, frames };
        let wrong_length = RecordError::PayloadLength {
            kind,
            frames,
            payload_len,
        };
        match kind {
            Kind::Hello => {
                if payload_len > HELLO_MAX {
                    return Err(RecordError::HelloTooLong(payload_len));
                }
                if frames != 0 {
                    return Err(wrong_frames);
                }
                if position != 0 {
                    return Err(RecordError::HelloPosition(position));
                }
            }
            Kind::Pcm => {
                if frames == 0 || frames > FRAMES_MAX {
                    return Err(wrong_frames);
                }
                let Some(lanes) = lanes else {
                    return Err(RecordError::PcmBeforeHello);
                };
                let expected = frames
                    .checked_mul(u32::from(lanes.get()))
                    .and_then(|samples| samples.checked_mul(SAMPLE_LEN));
                if expected != Some(payload_len) {
                    return Err(wrong_length);
                }
            }
            Kind::Gap => {
                if frames == 0 {
                    return Err(wrong_frames);
                }
                if payload_len != 0 {
                    return Err(wrong_length);
                }
            }
            Kind::End => {
                if frames != 0 {
                    return Err(wrong_frames);
                }
                if payload_len != 0 {
                    return Err(wrong_length);
                }
            }
        }
        if position.checked_add(u64::from(frames)).is_none() {
            return Err(RecordError::RangeOverflow { position, frames });
        }
        Ok(Self {
            kind,
            frames,
            position,
            payload_len,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: Header = Header {
        kind: Kind::Hello,
        frames: 0,
        position: 0,
        payload_len: 0x0102,
    };
    const PCM: Header = Header {
        kind: Kind::Pcm,
        frames: 0x0102,
        position: 0x0102_0304_0506_0708,
        payload_len: 0x0810,
    };
    const GAP: Header = Header {
        kind: Kind::Gap,
        frames: 0x0A0B_0C0D,
        position: 5,
        payload_len: 0,
    };
    const END: Header = Header {
        kind: Kind::End,
        frames: 0,
        position: 48_000,
        payload_len: 0,
    };

    fn stereo() -> Option<Lanes> {
        Lanes::new(2)
    }

    fn decode(header: Header) -> Result<Header, RecordError> {
        Header::decode(&header.encode(), stereo())
    }

    #[test]
    fn hello_header_has_golden_bytes() {
        assert_eq!(
            HELLO.encode(),
            [
                b'm', b'i', b'm', b'i', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 0, 0
            ]
        );
    }

    #[test]
    fn pcm_header_has_golden_bytes() {
        assert_eq!(
            PCM.encode(),
            [
                b'm', b'i', b'm', b'i', 2, 0, 0, 0, 2, 1, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1, 0x10, 8, 0,
                0
            ]
        );
    }

    #[test]
    fn gap_header_has_golden_bytes() {
        assert_eq!(
            GAP.encode(),
            [
                b'm', b'i', b'm', b'i', 3, 0, 0, 0, 0x0D, 0x0C, 0x0B, 0x0A, 5, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0
            ]
        );
    }

    #[test]
    fn end_header_has_golden_bytes() {
        assert_eq!(
            END.encode(),
            [
                b'm', b'i', b'm', b'i', 4, 0, 0, 0, 0, 0, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0
            ]
        );
    }

    #[test]
    fn hello_header_round_trips() {
        assert_eq!(decode(HELLO), Ok(HELLO));
    }

    #[test]
    fn pcm_header_round_trips() {
        assert_eq!(decode(PCM), Ok(PCM));
    }

    #[test]
    fn gap_header_round_trips() {
        assert_eq!(decode(GAP), Ok(GAP));
    }

    #[test]
    fn end_header_round_trips() {
        assert_eq!(decode(END), Ok(END));
    }

    #[test]
    fn lanes_stay_within_one_and_the_limit() {
        assert_eq!(Lanes::new(0), None);
        assert_eq!(Lanes::new(1).map(Lanes::get), Some(1));
        assert_eq!(Lanes::new(LANES_MAX).map(Lanes::get), Some(LANES_MAX));
        assert_eq!(Lanes::new(LANES_MAX + 1), None);
    }

    #[test]
    fn millis_rounds_down_at_the_common_rates() {
        assert_eq!(millis(0, 24_000), Some(0));
        assert_eq!(millis(36_000, 24_000), Some(1_500));
        assert_eq!(millis(44_099, 44_100), Some(999));
        assert_eq!(millis(48_047, 48_000), Some(1_000));
    }

    #[test]
    fn millis_never_wraps() {
        assert_eq!(millis(u64::MAX, 8_000), Some(u64::MAX / 8));
        assert_eq!(millis(1, 0), None);
        assert_eq!(millis(u64::MAX, 1), None);
    }

    #[test]
    fn wrong_magic_is_refused() {
        let mut bytes = END.encode();
        bytes[0] = b'M';
        assert_eq!(
            Header::decode(&bytes, stereo()),
            Err(RecordError::BadMagic(*b"Mimi"))
        );
    }

    #[test]
    fn unknown_kind_is_refused() {
        let mut bytes = END.encode();
        bytes[4] = 5;
        assert_eq!(
            Header::decode(&bytes, stereo()),
            Err(RecordError::UnknownKind(5))
        );
    }

    #[test]
    fn non_zero_reserved_byte_is_refused() {
        for offset in 5..8 {
            let mut bytes = END.encode();
            bytes[offset] = 1;
            assert_eq!(
                Header::decode(&bytes, stereo()),
                Err(RecordError::ReservedNotZero)
            );
        }
    }

    #[test]
    fn hello_payload_over_the_limit_is_refused() {
        let largest = Header {
            payload_len: HELLO_MAX,
            ..HELLO
        };
        assert_eq!(decode(largest), Ok(largest));
        let over = Header {
            payload_len: HELLO_MAX + 1,
            ..HELLO
        };
        assert_eq!(decode(over), Err(RecordError::HelloTooLong(HELLO_MAX + 1)));
    }

    #[test]
    fn hello_with_frames_or_a_position_is_refused() {
        let framed = Header { frames: 1, ..HELLO };
        assert_eq!(
            decode(framed),
            Err(RecordError::Frames {
                kind: Kind::Hello,
                frames: 1
            })
        );
        let moved = Header {
            position: 1,
            ..HELLO
        };
        assert_eq!(decode(moved), Err(RecordError::HelloPosition(1)));
    }

    #[test]
    fn pcm_of_no_frames_is_refused() {
        let empty = Header {
            frames: 0,
            payload_len: 0,
            ..PCM
        };
        assert_eq!(
            decode(empty),
            Err(RecordError::Frames {
                kind: Kind::Pcm,
                frames: 0
            })
        );
    }

    #[test]
    fn pcm_over_the_frame_limit_is_refused() {
        let frames = FRAMES_MAX + 1;
        let over = Header {
            frames,
            payload_len: frames * 8,
            ..PCM
        };
        assert_eq!(
            decode(over),
            Err(RecordError::Frames {
                kind: Kind::Pcm,
                frames
            })
        );
    }

    #[test]
    fn pcm_payload_that_disagrees_with_the_frames_is_refused() {
        let short = Header {
            payload_len: PCM.payload_len - 1,
            ..PCM
        };
        assert_eq!(
            decode(short),
            Err(RecordError::PayloadLength {
                kind: Kind::Pcm,
                frames: PCM.frames,
                payload_len: PCM.payload_len - 1
            })
        );
    }

    #[test]
    fn pcm_before_the_lanes_are_known_is_refused() {
        assert_eq!(
            Header::decode(&PCM.encode(), None),
            Err(RecordError::PcmBeforeHello)
        );
    }

    #[test]
    fn largest_lengths_are_refused_without_overflow() {
        let huge = Header {
            frames: u32::MAX,
            payload_len: u32::MAX,
            ..PCM
        };
        assert_eq!(
            decode(huge),
            Err(RecordError::Frames {
                kind: Kind::Pcm,
                frames: u32::MAX
            })
        );
    }

    #[test]
    fn gap_with_a_payload_is_refused() {
        let loaded = Header {
            payload_len: 8,
            ..GAP
        };
        assert_eq!(
            decode(loaded),
            Err(RecordError::PayloadLength {
                kind: Kind::Gap,
                frames: GAP.frames,
                payload_len: 8
            })
        );
    }

    #[test]
    fn end_with_a_payload_is_refused() {
        let loaded = Header {
            payload_len: 8,
            ..END
        };
        assert_eq!(
            decode(loaded),
            Err(RecordError::PayloadLength {
                kind: Kind::End,
                frames: 0,
                payload_len: 8
            })
        );
    }

    #[test]
    fn gap_of_no_frames_is_refused() {
        let empty = Header { frames: 0, ..GAP };
        assert_eq!(
            decode(empty),
            Err(RecordError::Frames {
                kind: Kind::Gap,
                frames: 0
            })
        );
    }

    #[test]
    fn end_with_frames_is_refused() {
        let framed = Header { frames: 1, ..END };
        assert_eq!(
            decode(framed),
            Err(RecordError::Frames {
                kind: Kind::End,
                frames: 1
            })
        );
    }

    #[test]
    fn range_that_ends_past_the_last_position_is_refused() {
        let last = Header {
            position: u64::MAX - u64::from(GAP.frames),
            ..GAP
        };
        assert_eq!(decode(last), Ok(last));
        let past = Header {
            position: last.position + 1,
            ..GAP
        };
        assert_eq!(
            decode(past),
            Err(RecordError::RangeOverflow {
                position: past.position,
                frames: GAP.frames
            })
        );
    }

    #[test]
    fn largest_pcm_header_is_accepted() {
        let largest = Header {
            frames: FRAMES_MAX,
            payload_len: 2 * 1024 * 1024,
            ..PCM
        };
        assert_eq!(
            Header::decode(&largest.encode(), Lanes::new(LANES_MAX)),
            Ok(largest)
        );
    }
}
