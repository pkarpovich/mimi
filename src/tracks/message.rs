use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

use serde::Deserialize;

/// RATE is the only sample rate a page may deliver participant audio at.
pub const RATE: u32 = 48_000;

/// Message is one line the meeting page posted, checked and decoded.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Epoch {
        wall_ms: f64,
    },
    Participant {
        track: String,
        name: String,
    },
    Pcm {
        track: String,
        pos: i64,
        samples: Vec<f32>,
    },
    Note {
        level: Level,
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
}

/// Reason is why a message or a block was refused, and the key its warning is throttled by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reason {
    Json,
    Kind,
    Track,
    Rate,
    Base64,
    Length,
    Position,
    Epoch,
    Gap,
    Directory,
}

impl fmt::Display for Reason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Reason::Json => "a message that is not the expected json",
            Reason::Kind => "a message of an unknown kind",
            Reason::Track => "a message with an empty track key",
            Reason::Rate => "a pcm block at a rate other than 48000 Hz",
            Reason::Base64 => "a pcm block whose samples are not base64",
            Reason::Length => "a pcm block that is not whole 4-byte samples",
            Reason::Position => "a pcm block at a position past what a frame count can hold",
            Reason::Epoch => "a pcm block before any epoch",
            Reason::Gap => "a pcm block more than twelve hours past the end of its track",
            Reason::Directory => "a pcm block for a session whose tracks folder is not usable",
        };
        formatter.write_str(text)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Epoch,
    Participant,
    Pcm,
    Note,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
struct Envelope {
    kind: Kind,
}

#[derive(Deserialize)]
struct Epoch {
    #[serde(rename = "wallMs")]
    wall_ms: f64,
}

#[derive(Deserialize)]
struct Participant {
    track: String,
    name: String,
}

#[derive(Deserialize)]
struct Pcm {
    track: String,
    pos: u64,
    rate: u32,
    b64: String,
}

#[derive(Deserialize)]
struct Note {
    level: Level,
    text: String,
}

/// parse checks one posted line against the page contract and decodes its samples.
pub fn parse(json: &str) -> Result<Message, Reason> {
    let Ok(Envelope { kind }) = serde_json::from_str(json) else {
        return Err(Reason::Json);
    };
    match kind {
        Kind::Epoch => {
            let Ok(Epoch { wall_ms }) = serde_json::from_str(json) else {
                return Err(Reason::Json);
            };
            if !wall_ms.is_finite() {
                return Err(Reason::Json);
            }
            Ok(Message::Epoch { wall_ms })
        }
        Kind::Participant => {
            let Ok(Participant { track, name }) = serde_json::from_str(json) else {
                return Err(Reason::Json);
            };
            if track.is_empty() {
                return Err(Reason::Track);
            }
            Ok(Message::Participant { track, name })
        }
        Kind::Pcm => {
            let Ok(Pcm {
                track,
                pos,
                rate,
                b64,
            }) = serde_json::from_str(json)
            else {
                return Err(Reason::Json);
            };
            if track.is_empty() {
                return Err(Reason::Track);
            }
            if rate != RATE {
                return Err(Reason::Rate);
            }
            let Ok(pos) = i64::try_from(pos) else {
                return Err(Reason::Position);
            };
            let Some(bytes) = decode_base64(&b64) else {
                return Err(Reason::Base64);
            };
            let Some(samples) = samples(&bytes) else {
                return Err(Reason::Length);
            };
            Ok(Message::Pcm {
                track,
                pos,
                samples,
            })
        }
        Kind::Note => {
            let Ok(Note { level, text }) = serde_json::from_str(json) else {
                return Err(Reason::Json);
            };
            Ok(Message::Note { level, text })
        }
        Kind::Unknown => Err(Reason::Kind),
    }
}

fn samples(bytes: &[u8]) -> Option<Vec<f32>> {
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut samples = Vec::with_capacity(bytes.len() / 4);
    for sample in bytes.chunks_exact(4) {
        samples.push(f32::from_le_bytes([
            sample[0], sample[1], sample[2], sample[3],
        ]));
    }
    Some(samples)
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let groups = text.len() / 4;
    let mut bytes = Vec::with_capacity(groups * 3);
    for (index, group) in text.chunks_exact(4).enumerate() {
        let padding = match (group[2], group[3]) {
            (b'=', b'=') => 2,
            (_, b'=') => 1,
            (_, _) => 0,
        };
        if padding > 0 && index + 1 != groups {
            return None;
        }
        let mut bits: u32 = 0;
        for symbol in &group[..4 - padding] {
            bits = (bits << 6) | base64_value(*symbol)?;
        }
        bits <<= 6 * padding;
        let [_, first, second, third] = bits.to_be_bytes();
        let decoded = [first, second, third];
        bytes.extend_from_slice(&decoded[..3 - padding]);
    }
    Some(bytes)
}

fn base64_value(symbol: u8) -> Option<u32> {
    let value = match symbol {
        b'A'..=b'Z' => symbol - b'A',
        b'a'..=b'z' => symbol - b'a' + 26,
        b'0'..=b'9' => symbol - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    };
    Some(value.into())
}

/// THROTTLE is how long a refusal stays quiet after its warning.
pub const THROTTLE: Duration = Duration::from_secs(10);

/// Throttle lets one warning per reason through every `THROTTLE`, counting the ones it held back.
#[derive(Debug, Default)]
pub struct Throttle {
    reasons: HashMap<Reason, (Instant, u32)>,
}

impl Throttle {
    /// admit is how many refusals were held back since the last warning, or nothing while quiet.
    pub fn admit(&mut self, reason: Reason, now: Instant) -> Option<u32> {
        let Self { reasons } = self;
        let Some((warned, held)) = reasons.get_mut(&reason) else {
            reasons.insert(reason, (now, 0));
            return Some(0);
        };
        if now.duration_since(*warned) < THROTTLE {
            *held += 1;
            return None;
        }
        let since = *held;
        *warned = now;
        *held = 0;
        Some(since)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(samples: &[f32]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut bytes = Vec::new();
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        let mut text = String::new();
        for group in bytes.chunks(3) {
            let mut bits = 0u32;
            for (index, byte) in group.iter().enumerate() {
                bits |= u32::from(*byte) << (16 - 8 * index);
            }
            for index in 0..4 {
                if index > group.len() {
                    text.push('=');
                    continue;
                }
                text.push(ALPHABET[((bits >> (18 - 6 * index)) & 0x3f) as usize] as char);
            }
        }
        text
    }

    fn pcm(track: &str, pos: u64, rate: u32, b64: &str) -> String {
        serde_json::json!({"kind": "pcm", "track": track, "pos": pos, "rate": rate, "b64": b64})
            .to_string()
    }

    #[test]
    fn base64_decodes_every_padding_shape() {
        assert_eq!(decode_base64(""), Some(Vec::new()));
        assert_eq!(decode_base64("Zg=="), Some(b"f".to_vec()));
        assert_eq!(decode_base64("Zm8="), Some(b"fo".to_vec()));
        assert_eq!(decode_base64("Zm9v"), Some(b"foo".to_vec()));
        assert_eq!(decode_base64("Zm9vYmFy"), Some(b"foobar".to_vec()));
        assert_eq!(decode_base64("+/+/"), Some(vec![0xfb, 0xff, 0xbf]));
    }

    #[test]
    fn base64_refuses_what_btoa_never_produces() {
        assert_eq!(
            decode_base64("Zm9"),
            None,
            "a length that is not whole groups"
        );
        assert_eq!(
            decode_base64("Zm9v!mFy"),
            None,
            "a symbol outside the alphabet"
        );
        assert_eq!(
            decode_base64("Zg==Zm9v"),
            None,
            "padding before the last group"
        );
        assert_eq!(decode_base64("Z=9v"), None, "padding inside a group");
        assert_eq!(decode_base64("Zm9v YmFy"), None, "whitespace");
    }

    #[test]
    fn a_pcm_block_decodes_into_its_samples() {
        let samples = [0.5, -0.25, 1.0];
        assert_eq!(
            parse(&pcm("101334367", 902400, RATE, &encode(&samples))),
            Ok(Message::Pcm {
                track: "101334367".to_owned(),
                pos: 902400,
                samples: samples.to_vec(),
            })
        );
    }

    #[test]
    fn a_pcm_block_at_another_rate_is_refused() {
        assert_eq!(
            parse(&pcm("1", 0, 44_100, &encode(&[0.5]))),
            Err(Reason::Rate)
        );
    }

    #[test]
    fn a_pcm_block_without_a_track_key_is_refused() {
        assert_eq!(
            parse(&pcm("", 0, RATE, &encode(&[0.5]))),
            Err(Reason::Track)
        );
    }

    #[test]
    fn a_pcm_block_of_partial_samples_is_refused() {
        assert_eq!(parse(&pcm("1", 0, RATE, "Zm9v")), Err(Reason::Length));
    }

    #[test]
    fn a_pcm_block_that_is_not_base64_is_refused() {
        assert_eq!(parse(&pcm("1", 0, RATE, "AAAA*AAA")), Err(Reason::Base64));
    }

    #[test]
    fn a_pcm_block_past_a_signed_frame_count_is_refused() {
        assert_eq!(
            parse(&pcm("1", u64::MAX, RATE, &encode(&[0.5]))),
            Err(Reason::Position)
        );
    }

    #[test]
    fn a_pcm_block_with_a_negative_or_fractional_position_is_broken() {
        let negative = r#"{"kind":"pcm","track":"1","pos":-4800,"rate":48000,"b64":""}"#;
        let fractional = r#"{"kind":"pcm","track":"1","pos":4.5,"rate":48000,"b64":""}"#;
        assert_eq!(parse(negative), Err(Reason::Json));
        assert_eq!(parse(fractional), Err(Reason::Json));
    }

    #[test]
    fn an_epoch_carries_its_wall_clock() {
        assert_eq!(
            parse(r#"{"kind":"epoch","wallMs":1796592664682.25}"#),
            Ok(Message::Epoch {
                wall_ms: 1796592664682.25
            })
        );
    }

    #[test]
    fn a_participant_names_its_track() {
        assert_eq!(
            parse(r#"{"kind":"participant","track":"42","name":"Ann"}"#),
            Ok(Message::Participant {
                track: "42".to_owned(),
                name: "Ann".to_owned()
            })
        );
        assert_eq!(
            parse(r#"{"kind":"participant","track":"","name":"Ann"}"#),
            Err(Reason::Track)
        );
    }

    #[test]
    fn a_note_carries_its_level_and_text() {
        assert_eq!(
            parse(r#"{"kind":"note","level":"warn","text":"decoder failed"}"#),
            Ok(Message::Note {
                level: Level::Warn,
                text: "decoder failed".to_owned()
            })
        );
        assert_eq!(
            parse(r#"{"kind":"note","level":"debug","text":"x"}"#),
            Err(Reason::Json)
        );
    }

    #[test]
    fn an_unknown_kind_is_told_apart_from_a_broken_message() {
        assert_eq!(parse(r#"{"kind":"capture-stats"}"#), Err(Reason::Kind));
        assert_eq!(parse("not json"), Err(Reason::Json));
        assert_eq!(parse(r#"{"track":"1"}"#), Err(Reason::Json));
        assert_eq!(parse(r#"{"kind":"epoch"}"#), Err(Reason::Json));
    }

    #[test]
    fn a_reason_warns_once_per_window_and_counts_what_it_held_back() {
        let mut throttle = Throttle::default();
        let start = Instant::now();
        assert_eq!(throttle.admit(Reason::Rate, start), Some(0));
        assert_eq!(
            throttle.admit(Reason::Rate, start + Duration::from_secs(1)),
            None
        );
        assert_eq!(
            throttle.admit(Reason::Rate, start + Duration::from_secs(9)),
            None
        );
        assert_eq!(
            throttle.admit(Reason::Json, start + Duration::from_secs(9)),
            Some(0),
            "another reason has its own window"
        );
        assert_eq!(
            throttle.admit(Reason::Rate, start + THROTTLE),
            Some(2),
            "the next warning says how many were held back"
        );
        assert_eq!(throttle.admit(Reason::Rate, start + THROTTLE), None);
    }
}
