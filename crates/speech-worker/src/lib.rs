#![forbid(unsafe_code)]

use std::fmt::Display;
use std::io::{self, Write};

pub mod backlog;
pub mod engine;
pub mod gigaam;
pub mod greedy;
pub mod inert;
pub mod mel;
pub mod model;
pub mod place;
pub mod resample;
pub mod words;
pub mod worker;

/// report writes one line to stderr under the worker's name.
pub fn report(message: impl Display) {
    // `eprintln!` panics on a closed stderr, which a dead recorder leaves behind.
    let _ = writeln!(io::stderr(), "mimi-speech: {message}");
}
