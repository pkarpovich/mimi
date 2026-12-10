use serde::{Deserialize, Serialize};

use crate::{Lanes, RecordError};

pub const PROTOCOL: u32 = 1;
pub const RATE_MIN: u32 = 8_000;
pub const RATE_MAX: u32 = 192_000;

/// Rate is a pcm sample rate in Hz, from `RATE_MIN` to `RATE_MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct Rate(u32);

impl Rate {
    pub fn new(hz: u32) -> Option<Self> {
        if !(RATE_MIN..=RATE_MAX).contains(&hz) {
            return None;
        }
        Some(Self(hz))
    }

    pub fn get(self) -> u32 {
        let Self(hz) = self;
        hz
    }
}

impl TryFrom<u32> for Rate {
    type Error = String;

    fn try_from(hz: u32) -> Result<Self, Self::Error> {
        let Some(rate) = Self::new(hz) else {
            return Err(format!("a rate of {hz} Hz is out of range"));
        };
        Ok(rate)
    }
}

impl From<Rate> for u32 {
    fn from(rate: Rate) -> Self {
        rate.get()
    }
}

/// Hello is the payload of the first record: the version of the format and the shape of the pcm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub rate: Rate,
    pub lanes: Lanes,
}

impl Hello {
    pub fn payload(self) -> Vec<u8> {
        serde_json::to_vec(&self).expect("a struct of integers serializes")
    }

    pub fn from_payload(payload: &[u8]) -> Result<Self, RecordError> {
        let Ok(text) = std::str::from_utf8(payload) else {
            return Err(RecordError::HelloPayload("it is not UTF-8".to_owned()));
        };
        if !text.trim_ascii_start().starts_with('{') {
            return Err(RecordError::HelloPayload("it is not an object".to_owned()));
        }
        serde_json::from_str(text).map_err(|error| RecordError::HelloPayload(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Header, Kind};

    fn refused(payload: &[u8]) -> bool {
        match Hello::from_payload(payload) {
            Ok(_) => false,
            Err(RecordError::HelloPayload(_)) => true,
            Err(other) => panic!("unexpected error {other}"),
        }
    }

    fn hello(rate: u32, lanes: u8) -> Option<Hello> {
        Some(Hello {
            protocol: PROTOCOL,
            rate: Rate::new(rate)?,
            lanes: Lanes::new(lanes)?,
        })
    }

    #[test]
    fn hello_record_has_golden_bytes() {
        let payload = hello(24_000, 2).unwrap().payload();
        let header = Header {
            kind: Kind::Hello,
            frames: 0,
            position: 0,
            payload_len: payload.len() as u32,
        };
        let mut record = header.encode().to_vec();
        record.extend_from_slice(&payload);
        let mut golden = vec![
            b'm', b'i', b'm', b'i', 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 37, 0, 0, 0,
        ];
        golden.extend_from_slice(br#"{"protocol":1,"rate":24000,"lanes":2}"#);
        assert_eq!(record, golden);
    }

    #[test]
    fn unknown_field_is_accepted() {
        let payload = br#"{"protocol":1,"rate":24000,"lanes":2,"locale":"ru"}"#;
        assert_eq!(Hello::from_payload(payload).ok(), hello(24_000, 2));
    }

    #[test]
    fn rate_and_lanes_at_their_limits_are_accepted() {
        let low = br#"{"protocol":1,"rate":8000,"lanes":1}"#;
        assert_eq!(Hello::from_payload(low).ok(), hello(RATE_MIN, 1));
        let high = br#"{"protocol":1,"rate":192000,"lanes":8}"#;
        assert_eq!(Hello::from_payload(high).ok(), hello(RATE_MAX, 8));
    }

    #[test]
    fn rate_out_of_range_is_refused() {
        assert!(refused(br#"{"protocol":1,"rate":7999,"lanes":2}"#));
        assert!(refused(br#"{"protocol":1,"rate":192001,"lanes":2}"#));
    }

    #[test]
    fn lanes_out_of_range_are_refused() {
        assert!(refused(br#"{"protocol":1,"rate":24000,"lanes":0}"#));
        assert!(refused(br#"{"protocol":1,"rate":24000,"lanes":9}"#));
    }

    #[test]
    fn payload_that_is_not_a_json_object_is_refused() {
        assert!(refused(b""));
        assert!(refused(br#"{"protocol":1,"#));
        assert!(refused(b"[1,24000,2]"));
    }

    #[test]
    fn payload_that_is_not_utf8_is_refused() {
        assert!(refused(
            b"{\"protocol\":1,\"rate\":24000,\"lanes\":2,\"x\":\"\xff\"}"
        ));
    }
}
