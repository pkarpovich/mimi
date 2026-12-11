use std::sync::Arc;

use thiserror::Error;

use crate::greedy::Token;

const PIECES: usize = 1024;
const WORD_START: char = '\u{2581}';
const UNKNOWN: &str = " \u{2047} ";
const HELD_MAX: usize = 64;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum VocabularyError {
    #[error("the vocabulary has {0} lines instead of 1024")]
    Count(usize),
}

#[derive(Debug)]
pub struct Vocabulary {
    pieces: Vec<String>,
}

impl Vocabulary {
    /// Parses one piece per line, the line number from 0 being its id.
    pub fn parse(text: &str) -> Result<Self, VocabularyError> {
        let mut pieces = Vec::new();
        for line in text.lines() {
            pieces.push(line.to_owned());
        }
        if pieces.len() != PIECES {
            return Err(VocabularyError::Count(pieces.len()));
        }
        Ok(Self { pieces })
    }

    fn starts_word(&self, token: &Token) -> bool {
        token.id != 0 && self.pieces[token.id as usize].starts_with(WORD_START)
    }

    /// Joins the pieces of `tokens`, with a space for every word mark.
    pub fn text(&self, tokens: &[Token]) -> String {
        let mut text = String::new();
        for Token { id, frame: _ } in tokens {
            if *id == 0 {
                text.push_str(UNKNOWN);
                continue;
            }
            for character in self.pieces[*id as usize].chars() {
                text.push(if character == WORD_START {
                    ' '
                } else {
                    character
                });
            }
        }
        text
    }
}

/// Held is one release: the frames of its first and last token, and their text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub first: u64,
    pub last: u64,
    pub text: String,
}

/// Words holds the tokens of one lane until the word they end with is over.
#[derive(Debug)]
pub struct Words {
    vocabulary: Arc<Vocabulary>,
    held: Vec<Token>,
}

impl Words {
    pub fn new(vocabulary: Arc<Vocabulary>) -> Self {
        Self {
            vocabulary,
            held: Vec::new(),
        }
    }

    /// Takes the tokens of one encoded packet, which may be none.
    pub fn push(&mut self, tokens: &[Token]) -> Option<Held> {
        if tokens.is_empty() {
            return self.release(self.held.len());
        }
        self.held.extend_from_slice(tokens);

        let mut word = 0;
        for (index, token) in self.held.iter().enumerate() {
            if self.vocabulary.starts_word(token) {
                word = index;
            }
        }
        if self.held.len() - word > HELD_MAX {
            return self.release(self.held.len());
        }
        self.release(word)
    }

    pub fn finish(&mut self, tokens: &[Token]) -> Option<Held> {
        self.held.extend_from_slice(tokens);
        self.release(self.held.len())
    }

    fn release(&mut self, count: usize) -> Option<Held> {
        let released = &self.held[..count];
        let (Some(first), Some(last)) = (released.first(), released.last()) else {
            return None;
        };
        let held = Held {
            first: first.frame,
            last: last.frame,
            text: self.vocabulary.text(released),
        };
        self.held.drain(..count);
        Some(held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRI: u32 = 1;
    const VET: u32 = 2;
    const COMMA: u32 = 3;
    const MIR: u32 = 4;
    const ING: u32 = 5;
    const MARK: u32 = 6;

    fn lines(count: usize) -> String {
        let mut pieces = vec![
            "<unk>",
            "\u{2581}при",
            "вет",
            ",",
            "\u{2581}мир",
            "ing",
            "\u{2581}",
        ];
        pieces.resize(count, "x");
        let mut text = String::new();
        for piece in pieces {
            text.push_str(piece);
            text.push('\n');
        }
        text
    }

    fn vocabulary() -> Arc<Vocabulary> {
        Arc::new(Vocabulary::parse(&lines(PIECES)).expect("1024 lines"))
    }

    fn words() -> Words {
        Words::new(vocabulary())
    }

    fn tokens(ids: &[u32], from: u64) -> Vec<Token> {
        let mut tokens = Vec::new();
        for (frame, id) in (from..).zip(ids) {
            tokens.push(Token { id: *id, frame });
        }
        tokens
    }

    fn held(first: u64, last: u64, text: &str) -> Option<Held> {
        Some(Held {
            first,
            last,
            text: text.to_owned(),
        })
    }

    #[test]
    fn any_other_count_of_lines_is_an_error() {
        for count in [PIECES - 1, PIECES + 1] {
            let error = Vocabulary::parse(&lines(count)).expect_err("a wrong count");

            assert_eq!(error, VocabularyError::Count(count));
        }
    }

    #[test]
    fn a_word_waits_for_the_next_piece_that_starts_one() {
        let mut words = words();

        assert_eq!(words.push(&tokens(&[PRI], 0)), None);
        assert_eq!(words.push(&tokens(&[VET], 1)), None);
        assert_eq!(words.push(&tokens(&[MIR], 2)), held(0, 1, " привет"));
        assert_eq!(words.push(&[]), held(2, 2, " мир"));
    }

    #[test]
    fn a_packet_without_tokens_releases_a_word_and_its_rest_joins_it() {
        let mut words = words();
        words.push(&tokens(&[PRI], 0));

        let first = words.push(&[]);
        assert_eq!(first, held(0, 0, " при"));
        assert_eq!(words.push(&tokens(&[VET], 9)), None);
        let second = words.push(&[]);
        assert_eq!(second, held(9, 9, "вет"));

        let mut text = first.expect("a release").text;
        text.push_str(&second.expect("a release").text);
        assert_eq!(text, " привет");
    }

    #[test]
    fn a_packet_without_tokens_releases_nothing_from_nothing() {
        assert_eq!(words().push(&[]), None);
    }

    #[test]
    fn punctuation_stays_with_its_word() {
        let mut words = words();

        let released = words.push(&tokens(&[PRI, VET, COMMA, MIR], 0));

        assert_eq!(released, held(0, 2, " привет,"));
    }

    #[test]
    fn the_unknown_piece_is_a_mark_between_spaces() {
        let mut words = words();

        assert_eq!(words.push(&tokens(&[PRI, 0], 0)), None);
        assert_eq!(words.push(&[]), held(0, 1, " при \u{2047} "));
    }

    #[test]
    fn a_text_that_starts_a_word_starts_with_a_space() {
        let mut words = words();

        let released = words.finish(&tokens(&[MARK, ING], 0));

        assert_eq!(released, held(0, 1, " ing"));
    }

    #[test]
    fn more_than_64_pieces_do_not_wait_for_a_word_start() {
        let mut words = words();

        assert_eq!(words.push(&tokens(&[ING; HELD_MAX], 0)), None);

        let released = words.push(&tokens(&[ING], HELD_MAX as u64));
        let text = "ing".repeat(HELD_MAX + 1);
        assert_eq!(released, held(0, HELD_MAX as u64, &text));
        assert_eq!(words.push(&[]), None);
    }

    #[test]
    fn a_word_of_more_than_64_pieces_does_not_wait_for_the_next_word() {
        let mut words = words();
        assert_eq!(words.push(&tokens(&[MIR, PRI], 0)), held(0, 0, " мир"));

        for frame in 2..=HELD_MAX as u64 {
            assert_eq!(words.push(&tokens(&[ING], frame)), None);
        }

        let released = words.push(&tokens(&[ING], HELD_MAX as u64 + 1));
        let text = format!(" при{}", "ing".repeat(HELD_MAX));
        assert_eq!(released, held(1, HELD_MAX as u64 + 1, &text));
        assert_eq!(words.push(&[]), None);
    }

    #[test]
    fn finish_releases_the_held_pieces_and_its_own_as_one() {
        let mut words = words();
        words.push(&tokens(&[PRI], 0));

        let released = words.finish(&tokens(&[VET, MIR], 1));

        assert_eq!(released, held(0, 2, " привет мир"));
        assert_eq!(words.finish(&[]), None);
    }

    #[test]
    fn the_releases_of_a_lane_concatenate_to_the_text_of_its_tokens() {
        let mut ids = vec![PRI, VET, COMMA, MIR, ING, 0, MARK, PRI];
        ids.resize(ids.len() + HELD_MAX + 1, ING);
        ids.push(VET);
        let spoken = tokens(&ids, 0);
        let vocabulary = vocabulary();

        for size in 1..=spoken.len() {
            for silent_packets in [0, 1] {
                let mut words = Words::new(Arc::clone(&vocabulary));
                let mut releases = Vec::new();
                for packet in spoken.chunks(size) {
                    releases.extend(words.push(packet));
                    for _ in 0..silent_packets {
                        releases.extend(words.push(&[]));
                    }
                }
                releases.extend(words.finish(&[]));

                let mut text = String::new();
                for release in releases {
                    text.push_str(&release.text);
                }
                assert_eq!(text, vocabulary.text(&spoken), "packets of {size}");
            }
        }
    }
}
