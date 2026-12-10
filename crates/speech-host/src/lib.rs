#![forbid(unsafe_code)]

mod feed;
mod ledger;
mod monitor;
mod registry;
mod supervisor;
mod tee;
mod transcript;

pub use feed::{Entry, Feed, FeedError, Outgoing};
pub use ledger::{GAPS_MAX, Ledger, LedgerError, Span};
pub use monitor::{Event, Lane, Monitor, Violation};
pub use registry::{SPEECH_EXIT_DRAIN, SPEECH_EXIT_REAP, Supervisors};
pub use supervisor::{Cancel, Progress, Settings, Supervisor, Timeouts};
pub use tee::{Block, Ending, Offer, TEE_SLOTS, Taken, Tap, Tee, rate_of, tee};
pub use transcript::{
    Outcome, Reason, TRANSCRIPT_MAX, Transcript, TranscriptError, TranscriptLine,
};
