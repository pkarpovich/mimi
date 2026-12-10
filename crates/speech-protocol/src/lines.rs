use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const LINE_MAX: usize = 16_384;

/// Line is one JSON object the worker answers with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Line {
    Ready {
        protocol: u32,
        engine: String,
    },
    Phrase {
        lane: u8,
        id: u64,
        start: u64,
        end: u64,
        text: String,
    },
    Gap {
        start: u64,
        end: u64,
    },
    Bye {
        position: u64,
    },
}

impl Line {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(self).expect("strings and integers serialize");
        bytes.push(b'\n');
        bytes
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LineError {
    #[error("a line is over the limit of {LINE_MAX} bytes")]
    TooLong,
    #[error("a line is not UTF-8")]
    NotUtf8,
    #[error("a line does not decode: {0}")]
    Malformed(String),
    #[error("the output ends inside a line")]
    Truncated,
}

/// Lines assembles lines from pieces of any size.
#[derive(Debug, Default)]
pub struct Lines {
    pending: Vec<u8>,
}

impl Lines {
    /// Consumes bytes up to the end of one line and answers how many it took.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(usize, Option<Line>), LineError> {
        let newline = bytes.iter().position(|&byte| byte == b'\n');
        let body = match newline {
            Some(at) => &bytes[..at],
            None => bytes,
        };
        if body.len() >= LINE_MAX - self.pending.len() {
            return Err(LineError::TooLong);
        }
        self.pending.extend_from_slice(body);
        let Some(at) = newline else {
            return Ok((bytes.len(), None));
        };
        let line = decode(&self.pending)?;
        self.pending.clear();
        Ok((at + 1, Some(line)))
    }

    /// Tells whether the output that has ended stopped between two lines.
    pub fn finish(&self) -> Result<(), LineError> {
        if !self.pending.is_empty() {
            return Err(LineError::Truncated);
        }
        Ok(())
    }
}

fn decode(line: &[u8]) -> Result<Line, LineError> {
    let Ok(text) = std::str::from_utf8(line) else {
        return Err(LineError::NotUtf8);
    };
    if !text.trim_ascii_start().starts_with('{') {
        return Err(LineError::Malformed("it is not an object".to_owned()));
    }
    serde_json::from_str(text).map_err(|error| LineError::Malformed(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bye(position: u64) -> Line {
        Line::Bye { position }
    }

    fn ready_of_length(length: usize) -> Vec<u8> {
        let empty = Line::Ready {
            protocol: 1,
            engine: String::new(),
        };
        let line = Line::Ready {
            protocol: 1,
            engine: "e".repeat(length - empty.encode().len()),
        };
        line.encode()
    }

    fn malformed(lines: &mut Lines, bytes: &[u8]) -> bool {
        match lines.feed(bytes) {
            Err(LineError::Malformed(_)) => true,
            Ok(_) => false,
            Err(other) => panic!("unexpected error {other}"),
        }
    }

    #[test]
    fn each_line_has_golden_bytes() {
        let ready = Line::Ready {
            protocol: 1,
            engine: "inert".to_owned(),
        };
        let phrase = Line::Phrase {
            lane: 1,
            id: 3,
            start: 24_000,
            end: 48_000,
            text: "24000 frames".to_owned(),
        };
        let gap = Line::Gap { start: 5, end: 9 };
        let golden: [(Line, &[u8]); 4] = [
            (
                ready,
                b"{\"kind\":\"ready\",\"protocol\":1,\"engine\":\"inert\"}\n",
            ),
            (
                phrase,
                b"{\"kind\":\"phrase\",\"lane\":1,\"id\":3,\"start\":24000,\"end\":48000,\"text\":\"24000 frames\"}\n",
            ),
            (gap, b"{\"kind\":\"gap\",\"start\":5,\"end\":9}\n"),
            (bye(9), b"{\"kind\":\"bye\",\"position\":9}\n"),
        ];
        for (line, bytes) in golden {
            assert_eq!(line.encode(), bytes);
            assert_eq!(Lines::default().feed(bytes), Ok((bytes.len(), Some(line))));
        }
    }

    #[test]
    fn several_lines_come_back_one_per_call() {
        let mut bytes = bye(1).encode();
        bytes.extend(bye(2).encode());
        let mut lines = Lines::default();
        let (consumed, line) = lines.feed(&bytes).unwrap();
        assert_eq!(line, Some(bye(1)));
        let rest = &bytes[consumed..];
        assert_eq!(lines.feed(rest), Ok((rest.len(), Some(bye(2)))));
        assert_eq!(lines.finish(), Ok(()));
    }

    #[test]
    fn one_line_arrives_in_several_pieces() {
        let bytes = bye(42).encode();
        let mut lines = Lines::default();
        let mut found = Vec::new();
        for piece in bytes.chunks(3) {
            let (consumed, line) = lines.feed(piece).unwrap();
            assert_eq!(consumed, piece.len());
            found.extend(line);
        }
        assert_eq!(found, vec![bye(42)]);
    }

    #[test]
    fn line_of_exactly_the_limit_is_accepted() {
        let bytes = ready_of_length(LINE_MAX);
        assert_eq!(bytes.len(), LINE_MAX);
        let (consumed, line) = Lines::default().feed(&bytes).unwrap();
        assert_eq!(consumed, LINE_MAX);
        assert!(line.is_some());
    }

    #[test]
    fn line_over_the_limit_is_refused_before_its_newline() {
        let bytes = ready_of_length(LINE_MAX + 1);
        let unterminated = &bytes[..LINE_MAX];
        assert_eq!(Lines::default().feed(unterminated), Err(LineError::TooLong));
        assert_eq!(Lines::default().feed(&bytes), Err(LineError::TooLong));

        let mut lines = Lines::default();
        let (first, second) = unterminated.split_at(100);
        lines.feed(first).unwrap();
        assert_eq!(lines.feed(second), Err(LineError::TooLong));
    }

    #[test]
    fn bytes_without_a_newline_are_a_truncated_line() {
        let mut lines = Lines::default();
        lines.feed(b"{\"kind\":\"bye\"").unwrap();
        assert_eq!(lines.finish(), Err(LineError::Truncated));
    }

    #[test]
    fn line_that_is_not_utf8_is_refused() {
        let bytes = b"{\"kind\":\"bye\",\"position\":1,\"x\":\"\xff\"}\n";
        assert_eq!(Lines::default().feed(bytes), Err(LineError::NotUtf8));
    }

    #[test]
    fn unknown_kind_is_refused() {
        assert!(malformed(&mut Lines::default(), b"{\"kind\":\"hum\"}\n"));
    }

    #[test]
    fn line_that_is_not_an_object_is_refused() {
        assert!(malformed(&mut Lines::default(), b"[\"bye\",1]\n"));
        assert!(malformed(&mut Lines::default(), b"\n"));
    }

    #[test]
    fn unknown_field_is_accepted() {
        let bytes = b"{\"kind\":\"bye\",\"position\":1,\"took\":3}\n";
        assert_eq!(
            Lines::default().feed(bytes),
            Ok((bytes.len(), Some(bye(1))))
        );
    }
}
