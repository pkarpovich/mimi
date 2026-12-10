use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use speech_protocol::Rate;

pub const BACKLOG_MILLIS: u64 = 10_000;

/// Closed means the receiver is gone, so nothing pushed would be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed;

/// cost is the milliseconds of audio in a pcm record, at least 1.
pub fn cost(frames: u32, rate: Rate) -> u64 {
    (u64::from(frames) * 1000 / u64::from(rate.get())).max(1)
}

/// admits tells whether the queue takes one more item; an empty queue takes any.
pub fn admits(held: u64, cost: u64, limit: u64) -> bool {
    held == 0 || held.saturating_add(cost) <= limit
}

struct State<T> {
    items: VecDeque<(T, u64)>,
    held: u64,
    sender_gone: bool,
    receiver_gone: bool,
    #[cfg(test)]
    sender_waits: bool,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State<T>>) -> MutexGuard<'a, State<T>> {
        self.changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Sender<T> {
    shared: Arc<Shared<T>>,
    limit: u64,
}

impl<T> Sender<T> {
    /// Waits until the queue has room for `cost` and never drops the item while a receiver lives.
    pub fn push(&self, item: T, cost: u64) -> Result<(), Closed> {
        let mut state = self.shared.lock();
        while !state.receiver_gone && !admits(state.held, cost, self.limit) {
            #[cfg(test)]
            {
                state.sender_waits = true;
            }
            state = self.shared.wait(state);
        }
        if state.receiver_gone {
            return Err(Closed);
        }
        state.held += cost;
        state.items.push_back((item, cost));
        self.shared.changed.notify_one();
        Ok(())
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.shared.lock().sender_gone = true;
        self.shared.changed.notify_one();
    }
}

pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
}

impl<T> Receiver<T> {
    /// Waits for the next item and answers `None` once the sender is gone and the queue is empty.
    pub fn recv(&self) -> Option<T> {
        let mut state = self.shared.lock();
        loop {
            if let Some((item, cost)) = state.items.pop_front() {
                state.held -= cost;
                self.shared.changed.notify_one();
                return Some(item);
            }
            if state.sender_gone {
                return None;
            }
            state = self.shared.wait(state);
        }
    }
}

#[cfg(test)]
impl<T> Receiver<T> {
    /// Answers whether the sender blocked on a full queue before it was dropped.
    pub(crate) fn sender_waits_before_it_ends(&self) -> bool {
        loop {
            let state = self.shared.lock();
            if state.sender_waits {
                return true;
            }
            if state.sender_gone {
                return false;
            }
            drop(state);
            std::thread::yield_now();
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.shared.lock().receiver_gone = true;
        self.shared.changed.notify_one();
    }
}

/// backlog is a queue bounded by the total cost of what it holds.
pub fn backlog<T>(limit: u64) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            items: VecDeque::new(),
            held: 0,
            sender_gone: false,
            receiver_gone: false,
            #[cfg(test)]
            sender_waits: false,
        }),
        changed: Condvar::new(),
    });
    let sender = Sender {
        shared: Arc::clone(&shared),
        limit,
    };
    (sender, Receiver { shared })
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn rate(hz: u32) -> Rate {
        Rate::new(hz).unwrap()
    }

    #[test]
    fn cost_is_the_milliseconds_of_the_audio() {
        assert_eq!(cost(480, rate(48_000)), 10);
        assert_eq!(cost(240, rate(24_000)), 10);
        assert_eq!(cost(1, rate(48_000)), 1);
    }

    #[test]
    fn an_empty_queue_admits_anything_and_a_full_one_nothing_more() {
        assert!(admits(0, 11, 10));
        assert!(admits(4, 6, 10));
        assert!(!admits(4, 7, 10));
    }

    #[test]
    fn everything_pushed_through_a_small_queue_arrives_in_order() {
        let (sender, receiver) = backlog(4);
        let producer = thread::spawn(move || {
            for number in 0..100 {
                sender.push(number, 1).unwrap();
            }
        });
        let mut found = Vec::new();
        while let Some(number) = receiver.recv() {
            found.push(number);
        }
        producer.join().unwrap();
        let expected: Vec<u32> = (0..100).collect();
        assert_eq!(found, expected);
    }

    #[test]
    fn a_waiting_producer_learns_that_the_receiver_is_gone() {
        let (sender, receiver) = backlog(1);
        let shared = Arc::clone(&receiver.shared);
        let producer = thread::spawn(move || {
            sender.push(0, 1).unwrap();
            sender.push(1, 1)
        });
        while !shared.lock().sender_waits {
            thread::yield_now();
        }
        drop(receiver);
        assert_eq!(producer.join().unwrap(), Err(Closed));
    }
}
