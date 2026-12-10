use crate::{HEADER_LEN, Header, Hello, Kind, Lanes, RecordError};

/// Record is one decoded record of the stream the recorder sends.
#[derive(Debug, Clone, PartialEq)]
pub enum Record {
    Hello(Hello),
    Pcm {
        position: u64,
        frames: u32,
        samples: Vec<f32>,
    },
    Gap {
        position: u64,
        frames: u32,
    },
    End {
        position: u64,
    },
}

/// Records assembles records from pieces of any size.
#[derive(Debug, Default)]
pub struct Records {
    lanes: Option<Lanes>,
    header: Option<Header>,
    pending: Vec<u8>,
}

impl Records {
    /// Consumes bytes up to the end of one record and answers how many it took.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(usize, Option<Record>), RecordError> {
        let mut rest = bytes;
        let header = match self.header {
            Some(header) => header,
            None => {
                rest = take(&mut self.pending, HEADER_LEN, rest);
                let Ok(start) = <&[u8; HEADER_LEN]>::try_from(self.pending.as_slice()) else {
                    return Ok((bytes.len() - rest.len(), None));
                };
                let header = Header::decode(start, self.lanes)?;
                match (header.kind, self.lanes) {
                    (Kind::Hello, Some(_)) => return Err(RecordError::SecondHello),
                    (Kind::Hello, None) | (Kind::Pcm | Kind::Gap | Kind::End, Some(_) | None) => {}
                }
                self.pending.clear();
                self.header = Some(header);
                header
            }
        };

        let Header {
            kind,
            frames,
            position,
            payload_len,
        } = header;
        let wanted = payload_len as usize;
        rest = take(&mut self.pending, wanted, rest);
        let consumed = bytes.len() - rest.len();
        if self.pending.len() < wanted {
            return Ok((consumed, None));
        }

        let record = match kind {
            Kind::Hello => {
                let hello = Hello::from_payload(&self.pending)?;
                self.lanes = Some(hello.lanes);
                Record::Hello(hello)
            }
            Kind::Pcm => {
                let mut samples = Vec::with_capacity(self.pending.len() / 4);
                let (chunks, _) = self.pending.as_chunks::<4>();
                for chunk in chunks {
                    samples.push(f32::from_le_bytes(*chunk));
                }
                Record::Pcm {
                    position,
                    frames,
                    samples,
                }
            }
            Kind::Gap => Record::Gap { position, frames },
            Kind::End => Record::End { position },
        };
        self.pending.clear();
        self.header = None;
        Ok((consumed, Some(record)))
    }

    /// Tells whether the input that has ended stopped between two records.
    pub fn finish(&self) -> Result<(), RecordError> {
        if self.header.is_some() || !self.pending.is_empty() {
            return Err(RecordError::Truncated);
        }
        Ok(())
    }
}

fn take<'a>(pending: &mut Vec<u8>, wanted: usize, bytes: &'a [u8]) -> &'a [u8] {
    let count = bytes.len().min(wanted.saturating_sub(pending.len()));
    let (head, tail) = bytes.split_at(count);
    pending.extend_from_slice(head);
    tail
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PROTOCOL, Rate};

    fn hello(lanes: u8) -> Hello {
        Hello {
            protocol: PROTOCOL,
            rate: Rate::new(24_000).unwrap(),
            lanes: Lanes::new(lanes).unwrap(),
        }
    }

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

    fn hello_record(lanes: u8) -> Vec<u8> {
        record(Kind::Hello, 0, 0, &hello(lanes).payload())
    }

    fn pcm_record(position: u64, samples: &[f32]) -> Vec<u8> {
        let mut payload = Vec::new();
        for sample in samples {
            payload.extend_from_slice(&sample.to_le_bytes());
        }
        record(Kind::Pcm, samples.len() as u32 / 2, position, &payload)
    }

    fn stream() -> Vec<u8> {
        let mut bytes = hello_record(2);
        bytes.extend(pcm_record(0, &[0.5, -0.5, 1.0, -1.0]));
        bytes.extend(record(Kind::Gap, 7, 2, &[]));
        bytes.extend(record(Kind::End, 0, 9, &[]));
        bytes
    }

    fn expected() -> Vec<Record> {
        vec![
            Record::Hello(hello(2)),
            Record::Pcm {
                position: 0,
                frames: 2,
                samples: vec![0.5, -0.5, 1.0, -1.0],
            },
            Record::Gap {
                position: 2,
                frames: 7,
            },
            Record::End { position: 9 },
        ]
    }

    fn feed(records: &mut Records, bytes: &[u8]) -> Result<Vec<Record>, RecordError> {
        let mut found = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (consumed, record) = records.feed(rest)?;
            rest = &rest[consumed..];
            if let Some(record) = record {
                found.push(record);
            }
        }
        Ok(found)
    }

    #[test]
    fn one_call_answers_at_most_one_record() {
        let bytes = stream();
        let mut records = Records::default();
        let (consumed, record) = records.feed(&bytes).unwrap();
        assert_eq!(consumed, hello_record(2).len());
        assert_eq!(record, Some(Record::Hello(hello(2))));
    }

    #[test]
    fn whole_stream_yields_its_records() {
        let mut records = Records::default();
        assert_eq!(feed(&mut records, &stream()), Ok(expected()));
        assert_eq!(records.finish(), Ok(()));
    }

    #[test]
    fn one_byte_at_a_time_yields_the_same_records() {
        let mut records = Records::default();
        let mut found = Vec::new();
        for byte in stream() {
            found.extend(feed(&mut records, &[byte]).unwrap());
        }
        assert_eq!(found, expected());
        assert_eq!(records.finish(), Ok(()));
    }

    #[test]
    fn split_inside_a_header_or_a_payload_yields_the_same_records() {
        let bytes = stream();
        let inside_header = hello_record(2).len() + 3;
        let inside_payload = hello_record(2).len() + HEADER_LEN + 5;
        for split in [inside_header, inside_payload] {
            let (first, second) = bytes.split_at(split);
            let mut records = Records::default();
            let mut found = feed(&mut records, first).unwrap();
            found.extend(feed(&mut records, second).unwrap());
            assert_eq!(found, expected());
        }
    }

    #[test]
    fn pcm_before_hello_is_refused() {
        let mut records = Records::default();
        assert_eq!(
            feed(&mut records, &pcm_record(0, &[0.0, 0.0])),
            Err(RecordError::PcmBeforeHello)
        );
    }

    #[test]
    fn second_hello_is_refused() {
        let mut records = Records::default();
        feed(&mut records, &hello_record(2)).unwrap();
        assert_eq!(
            feed(&mut records, &hello_record(1)),
            Err(RecordError::SecondHello)
        );
    }

    #[test]
    fn hello_with_no_payload_is_refused_at_once() {
        let mut records = Records::default();
        let refused = records.feed(&record(Kind::Hello, 0, 0, &[]));
        assert_eq!(
            refused,
            Err(RecordError::HelloPayload("it is not an object".to_owned()))
        );
    }

    #[test]
    fn cut_inside_a_header_is_truncated() {
        let bytes = hello_record(2);
        let mut records = Records::default();
        feed(&mut records, &bytes[..HEADER_LEN - 1]).unwrap();
        assert_eq!(records.finish(), Err(RecordError::Truncated));
    }

    #[test]
    fn cut_inside_a_payload_is_truncated() {
        let bytes = hello_record(2);
        for cut in [HEADER_LEN, bytes.len() - 1] {
            let mut records = Records::default();
            feed(&mut records, &bytes[..cut]).unwrap();
            assert_eq!(records.finish(), Err(RecordError::Truncated));
        }
    }

    #[test]
    fn nothing_at_all_is_a_clean_boundary() {
        assert_eq!(Records::default().finish(), Ok(()));
    }
}
