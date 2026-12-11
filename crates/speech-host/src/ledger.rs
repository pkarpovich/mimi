use std::collections::VecDeque;

use thiserror::Error;

use crate::feed::Entry;

pub const GAPS_MAX: usize = 1024;

/// Span is a half-open range of frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LedgerError {
    #[error("{GAPS_MAX} gaps are waiting for their acknowledgment")]
    TooManyGaps,
}

/// Ledger is what has been sent to the worker.
#[derive(Debug, Default)]
pub struct Ledger {
    hello: Sent,
    pcm_end: u64,
    gaps: VecDeque<Span>,
    end: Option<u64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sent {
    #[default]
    No,
    Yes,
}

impl Ledger {
    /// enter records one record, which has to happen before it is written to the worker.
    pub fn enter(&mut self, entry: Entry) -> Result<(), LedgerError> {
        match entry {
            Entry::Hello => self.hello = Sent::Yes,
            Entry::Pcm { end } => self.pcm_end = self.pcm_end.max(end),
            Entry::Gap { start, end } => {
                if self.gaps.len() >= GAPS_MAX {
                    return Err(LedgerError::TooManyGaps);
                }
                self.gaps.push_back(Span { start, end });
            }
            Entry::End { position } => self.end = Some(position),
        }
        Ok(())
    }

    pub(crate) fn hello(&self) -> Sent {
        self.hello
    }

    pub(crate) fn pcm_end(&self) -> u64 {
        self.pcm_end
    }

    pub(crate) fn waiting_gap(&self) -> Option<Span> {
        self.gaps.front().copied()
    }

    pub(crate) fn acknowledge_gap(&mut self) {
        self.gaps.pop_front();
    }

    pub(crate) fn end(&self) -> Option<u64> {
        self.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gap(index: usize) -> Entry {
        let start = index as u64 * 2;
        Entry::Gap {
            start,
            end: start + 1,
        }
    }

    #[test]
    fn gap_past_the_limit_is_refused_until_one_is_acknowledged() {
        let mut ledger = Ledger::default();
        for index in 0..GAPS_MAX {
            assert_eq!(ledger.enter(gap(index)), Ok(()));
        }
        assert_eq!(ledger.enter(gap(GAPS_MAX)), Err(LedgerError::TooManyGaps));
        ledger.acknowledge_gap();
        assert_eq!(ledger.enter(gap(GAPS_MAX)), Ok(()));
    }
}
