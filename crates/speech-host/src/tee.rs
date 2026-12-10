use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use speech_protocol::{RATE_MAX, RATE_MIN, Rate};

pub const TEE_SLOTS: usize = 512;

/// Block is a piece of interleaved stereo the writer has written, `position` frames into the file.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub rate: Rate,
    pub position: u64,
    pub frames: u32,
    pub samples: Vec<f32>,
}

/// Ending is how the writer left the file, `position` being the count of frames it wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Whole { position: u64 },
    Failed { position: u64 },
    Unsupported,
}

/// Offer is what became of an offered block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Queued,
    Dropped { position: u64, frames: u32 },
    Gone,
}

/// Taken is what the feed's end of the tee found.
#[derive(Debug, Clone, PartialEq)]
pub enum Taken {
    Block(Block),
    Idle,
    Ended(Option<Ending>),
}

/// Tee is the writer's end of the hand-off to the feed.
#[derive(Debug)]
pub struct Tee {
    blocks: SyncSender<Block>,
    ending: Arc<Mutex<Option<Ending>>>,
}

/// Tap is the feed's end of the hand-off from the writer.
#[derive(Debug)]
pub struct Tap {
    blocks: Receiver<Block>,
    ending: Arc<Mutex<Option<Ending>>>,
}

/// tee builds a hand-off that holds at most `slots` blocks.
pub fn tee(slots: usize) -> (Tee, Tap) {
    let (sender, receiver) = mpsc::sync_channel(slots);
    let ending = Arc::new(Mutex::new(None));
    let tee = Tee {
        blocks: sender,
        ending: Arc::clone(&ending),
    };
    let tap = Tap {
        blocks: receiver,
        ending,
    };
    (tee, tap)
}

impl Tee {
    /// offer queues the block without ever waiting for the feed.
    pub fn offer(&self, block: Block) -> Offer {
        match self.blocks.try_send(block) {
            Ok(()) => Offer::Queued,
            Err(TrySendError::Full(Block {
                rate: _,
                position,
                frames,
                samples: _,
            })) => Offer::Dropped { position, frames },
            Err(TrySendError::Disconnected(_)) => Offer::Gone,
        }
    }

    /// close publishes the ending beside the queue, so a full queue cannot lose it.
    pub fn close(self, ending: Ending) {
        let Self {
            blocks,
            ending: slot,
        } = self;
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(ending);
        drop(blocks);
    }
}

impl Tap {
    /// take waits up to `wait` for a block and answers the ending after the last one.
    pub fn take(&self, wait: Duration) -> Taken {
        match self.blocks.recv_timeout(wait) {
            Ok(block) => Taken::Block(block),
            Err(RecvTimeoutError::Timeout) => Taken::Idle,
            Err(RecvTimeoutError::Disconnected) => {
                Taken::Ended(*self.ending.lock().unwrap_or_else(PoisonError::into_inner))
            }
        }
    }
}

/// rate_of is the wire's rate for a client rate, or `None` when the wire cannot carry it.
pub fn rate_of(hz: f64) -> Option<Rate> {
    if !hz.is_finite() || hz.fract() != 0.0 {
        return None;
    }
    if hz < f64::from(RATE_MIN) || hz > f64::from(RATE_MAX) {
        return None;
    }
    Rate::new(hz as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::ZERO;

    fn block(position: u64) -> Block {
        Block {
            rate: Rate::new(24_000).unwrap(),
            position,
            frames: 2,
            samples: vec![0.25, -0.25, 0.5, -0.5],
        }
    }

    #[test]
    fn offer_into_a_full_queue_returns_the_range_and_loses_nothing_else() {
        let (tee, tap) = tee(2);
        assert_eq!(tee.offer(block(0)), Offer::Queued);
        assert_eq!(tee.offer(block(2)), Offer::Queued);
        assert_eq!(
            tee.offer(block(4)),
            Offer::Dropped {
                position: 4,
                frames: 2
            }
        );
        assert_eq!(tap.take(WAIT), Taken::Block(block(0)));
        assert_eq!(tap.take(WAIT), Taken::Block(block(2)));
        assert_eq!(tap.take(WAIT), Taken::Idle);
    }

    #[test]
    fn a_feed_that_stops_for_five_seconds_of_io_callbacks_loses_nothing() {
        const CALLBACK: u64 = 512;
        let (tee, _tap) = tee(TEE_SLOTS);
        for index in 0..5 * 48_000 / CALLBACK {
            assert_eq!(tee.offer(block(index * CALLBACK)), Offer::Queued);
        }
    }

    #[test]
    fn offer_after_the_tap_is_dropped_says_the_feed_is_gone() {
        let (tee, tap) = tee(2);
        drop(tap);
        assert_eq!(tee.offer(block(0)), Offer::Gone);
    }

    #[test]
    fn closed_tee_gives_its_ending_after_the_queued_blocks() {
        let (tee, tap) = tee(1);
        assert_eq!(tee.offer(block(0)), Offer::Queued);
        tee.close(Ending::Whole { position: 2 });
        assert_eq!(tap.take(WAIT), Taken::Block(block(0)));
        assert_eq!(
            tap.take(WAIT),
            Taken::Ended(Some(Ending::Whole { position: 2 }))
        );
    }

    #[test]
    fn tee_dropped_without_close_gives_no_ending() {
        let (tee, tap) = tee(1);
        drop(tee);
        assert_eq!(tap.take(WAIT), Taken::Ended(None));
    }

    #[test]
    fn whole_rates_within_the_wire_limits_are_accepted() {
        for hz in [24_000, 44_100, 48_000] {
            assert_eq!(rate_of(f64::from(hz)), Rate::new(hz));
        }
    }

    #[test]
    fn rates_the_wire_cannot_carry_are_refused() {
        for hz in [44_100.5, f64::NAN, f64::INFINITY, 0.0, 7_999.0, 192_001.0] {
            assert_eq!(rate_of(hz), None, "{hz}");
        }
    }
}
