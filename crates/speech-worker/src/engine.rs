use speech_protocol::{Lanes, Rate};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("the engine was given audio before it was started")]
    NotStarted,
    #[error("the engine failed: {0}")]
    Failed(String),
}

/// Unit is a piece of text on one lane, in frames of the recorder's rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub lane: u8,
    pub start: u64,
    pub end: u64,
    pub text: String,
}

pub trait Engine {
    fn name(&self) -> &'static str;

    fn start(&mut self, rate: Rate, lanes: Lanes) -> Result<(), EngineError>;

    /// Takes the interleaved samples of the record that ends at `end`.
    fn pcm(&mut self, end: u64, samples: &[f32]) -> Result<Vec<Unit>, EngineError>;

    /// Returns what is still held.
    fn flush(&mut self) -> Result<Vec<Unit>, EngineError>;

    /// Starts every lane again at `position`.
    fn reset(&mut self, position: u64) -> Result<(), EngineError>;
}
