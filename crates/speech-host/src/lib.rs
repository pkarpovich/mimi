#![forbid(unsafe_code)]

mod feed;
mod tee;

pub use feed::{Entry, Feed, FeedError, Outgoing};
pub use tee::{Block, Ending, Offer, TEE_SLOTS, Taken, Tap, Tee, rate_of, tee};
