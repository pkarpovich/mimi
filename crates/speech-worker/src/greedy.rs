use crate::engine::EngineError;

const BLANK: usize = 1024;
const HIDDEN: usize = 320;
const MAX_TOKENS_PER_FRAME: usize = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct Hidden {
    pub h: Vec<f32>,
    pub c: Vec<f32>,
}

impl Default for Hidden {
    fn default() -> Self {
        Self {
            h: vec![0.0; HIDDEN],
            c: vec![0.0; HIDDEN],
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Prediction {
    pub dec: Vec<f32>,
    pub hidden: Hidden,
}

/// Encoded is `valid` frames of one packet, value `c` of frame `t` at `data[c * width + t]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Encoded {
    pub data: Vec<f32>,
    pub width: usize,
    pub valid: usize,
}

pub trait Scorer {
    fn predict(&mut self, label: i64, state: &Hidden) -> Result<Prediction, EngineError>;

    /// Answers the class with the largest score, the first one on a tie.
    fn best(&mut self, frame: &[f32], prediction: &Prediction) -> Result<usize, EngineError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub id: u32,
    pub frame: u64,
}

/// Decoder is the greedy RNN-T state of one lane, kept over all of its packets.
#[derive(Debug, Default)]
pub struct Decoder {
    last: Option<u32>,
    hidden: Hidden,
    pending: Option<Prediction>,
    offset: u64,
}

impl Decoder {
    pub fn decode(
        &mut self,
        scorer: &mut impl Scorer,
        encoded: &Encoded,
    ) -> Result<Vec<Token>, EngineError> {
        let Encoded { data, width, valid } = encoded;

        let mut tokens = Vec::new();
        let mut frame = Vec::new();
        let mut t = 0;
        let mut repeats = 0;
        while t < *valid {
            let prediction = match self.pending.take() {
                Some(prediction) => prediction,
                None => {
                    let label = match self.last {
                        Some(id) => i64::from(id),
                        None => BLANK as i64,
                    };
                    scorer.predict(label, &self.hidden)?
                }
            };

            frame.clear();
            for values in data.chunks(*width) {
                frame.push(values[t]);
            }

            let best = scorer.best(&frame, &prediction)?;
            if best == BLANK {
                self.pending = Some(prediction);
                t += 1;
                repeats = 0;
                continue;
            }

            let id = best as u32;
            tokens.push(Token {
                id,
                frame: self.offset + t as u64,
            });
            self.last = Some(id);
            self.hidden = prediction.hidden;
            repeats += 1;
            if repeats == MAX_TOKENS_PER_FRAME {
                t += 1;
                repeats = 0;
            }
        }
        self.offset += *valid as u64;
        Ok(tokens)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    #[derive(Default)]
    struct Scripted {
        answers: VecDeque<usize>,
        predicted: Vec<(i64, Hidden)>,
        scored: Vec<(Vec<f32>, f32)>,
    }

    impl Scripted {
        fn answering(answers: &[usize]) -> Self {
            Self {
                answers: answers.iter().copied().collect(),
                ..Self::default()
            }
        }

        fn frames(&self) -> Vec<f32> {
            let mut frames = Vec::new();
            for (frame, _) in &self.scored {
                frames.push(frame[0]);
            }
            frames
        }

        fn predictions(&self) -> Vec<f32> {
            let mut predictions = Vec::new();
            for (_, prediction) in &self.scored {
                predictions.push(*prediction);
            }
            predictions
        }
    }

    impl Scorer for Scripted {
        fn predict(&mut self, label: i64, state: &Hidden) -> Result<Prediction, EngineError> {
            self.predicted.push((label, state.clone()));
            let number = self.predicted.len() as f32;
            Ok(Prediction {
                dec: vec![number],
                hidden: numbered(number),
            })
        }

        fn best(&mut self, frame: &[f32], prediction: &Prediction) -> Result<usize, EngineError> {
            self.scored.push((frame.to_vec(), prediction.dec[0]));
            Ok(self.answers.pop_front().expect("a scripted answer"))
        }
    }

    fn numbered(number: f32) -> Hidden {
        Hidden {
            h: vec![number; HIDDEN],
            c: vec![-number; HIDDEN],
        }
    }

    fn packet(width: usize, valid: usize) -> Encoded {
        let mut data = Vec::new();
        for t in 0..width {
            data.push(t as f32);
        }
        Encoded { data, width, valid }
    }

    fn decode(decoder: &mut Decoder, scorer: &mut Scripted, encoded: &Encoded) -> Vec<Token> {
        decoder.decode(scorer, encoded).expect("a scripted packet")
    }

    fn token(id: u32, frame: u64) -> Token {
        Token { id, frame }
    }

    #[test]
    fn a_frame_is_one_column_of_the_data() {
        let mut scorer = Scripted::answering(&[BLANK, BLANK]);
        let encoded = Encoded {
            data: vec![1.0, 2.0, 0.0, 3.0, 4.0, 0.0],
            width: 3,
            valid: 2,
        };

        decode(&mut Decoder::default(), &mut scorer, &encoded);

        let mut frames = Vec::new();
        for (frame, _) in scorer.scored {
            frames.push(frame);
        }
        assert_eq!(frames, [vec![1.0, 3.0], vec![2.0, 4.0]]);
    }

    #[test]
    fn a_blank_moves_to_the_next_frame_and_keeps_the_prediction() {
        let mut scorer = Scripted::answering(&[BLANK, BLANK, BLANK]);

        let tokens = decode(&mut Decoder::default(), &mut scorer, &packet(3, 3));

        assert_eq!(tokens, []);
        assert_eq!(scorer.predicted.len(), 1);
        assert_eq!(scorer.frames(), [0.0, 1.0, 2.0]);
        assert_eq!(scorer.predictions(), [1.0, 1.0, 1.0]);
    }

    #[test]
    fn a_token_stays_on_its_frame() {
        let mut scorer = Scripted::answering(&[5, 6, BLANK, BLANK]);

        let tokens = decode(&mut Decoder::default(), &mut scorer, &packet(2, 2));

        assert_eq!(tokens, [token(5, 0), token(6, 0)]);
        assert_eq!(scorer.frames(), [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(scorer.predictions(), [1.0, 2.0, 3.0, 3.0]);
    }

    #[test]
    fn ten_tokens_on_one_frame_move_to_the_next() {
        let mut answers = vec![7; MAX_TOKENS_PER_FRAME + 1];
        answers.push(BLANK);
        let mut scorer = Scripted::answering(&answers);

        let tokens = decode(&mut Decoder::default(), &mut scorer, &packet(2, 2));

        let mut expected = vec![token(7, 0); MAX_TOKENS_PER_FRAME];
        expected.push(token(7, 1));
        assert_eq!(tokens, expected);
    }

    #[test]
    fn the_first_prediction_gets_the_blank_and_a_zero_state() {
        let mut scorer = Scripted::answering(&[BLANK]);

        decode(&mut Decoder::default(), &mut scorer, &packet(1, 1));

        assert_eq!(scorer.predicted, [(1024, numbered(0.0))]);
    }

    #[test]
    fn the_committed_state_changes_only_after_a_token() {
        let mut scorer = Scripted::answering(&[BLANK, 7, BLANK, BLANK, 8, BLANK]);

        decode(&mut Decoder::default(), &mut scorer, &packet(4, 4));

        assert_eq!(
            scorer.predicted,
            [
                (1024, numbered(0.0)),
                (7, numbered(1.0)),
                (8, numbered(2.0))
            ]
        );
    }

    #[test]
    fn a_prediction_made_at_the_end_of_a_packet_serves_the_next_one() {
        let mut scorer = Scripted::answering(&[3, BLANK, BLANK]);
        let mut decoder = Decoder::default();

        decode(&mut decoder, &mut scorer, &packet(1, 1));
        assert_eq!(scorer.predicted.len(), 2);

        decode(&mut decoder, &mut scorer, &packet(1, 1));

        assert_eq!(scorer.predicted.len(), 2);
        assert_eq!(scorer.predictions(), [1.0, 2.0, 2.0]);
    }

    #[test]
    fn token_frames_continue_over_packets_by_their_valid_lengths() {
        let mut scorer = Scripted::answering(&[BLANK, BLANK, BLANK, 4, BLANK, BLANK, 5, BLANK]);
        let mut decoder = Decoder::default();

        let first = decode(&mut decoder, &mut scorer, &packet(4, 3));
        let second = decode(&mut decoder, &mut scorer, &packet(4, 2));
        let third = decode(&mut decoder, &mut scorer, &packet(4, 1));

        assert_eq!(first, []);
        assert_eq!(second, [token(4, 3)]);
        assert_eq!(third, [token(5, 5)]);
    }
}
