use serde::Serialize;
use speech_protocol::{Line, PROTOCOL};
use thiserror::Error;

use crate::ledger::{Ledger, Sent, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Lane {
    Microphone,
    System,
}

/// Event is one line of the worker that agrees with what was sent to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Ready {
        engine: String,
    },
    Phrase {
        lane: Lane,
        id: u64,
        start: u64,
        end: u64,
        text: String,
    },
    Gap {
        start: u64,
        end: u64,
    },
    Bye,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Violation {
    #[error("ready arrived before hello was sent")]
    ReadyBeforeHello,
    #[error("a line arrived before ready")]
    BeforeReady,
    #[error("the worker speaks protocol {0}")]
    Protocol(u32),
    #[error("ready arrived twice")]
    SecondReady,
    #[error("lane {0} does not exist")]
    UnknownLane(u8),
    #[error("a phrase from {} to {} holds no frames", .0.start, .0.end)]
    EmptyPhrase(Span),
    #[error("a phrase ends at {end}, past the {sent} frames sent")]
    PastSent { end: u64, sent: u64 },
    #[error("phrase id {id} follows id {last}")]
    IdNotAscending { id: u64, last: u64 },
    #[error("a phrase starts at {start}, before its lane's previous end {previous}")]
    OverlapsPrevious { start: u64, previous: u64 },
    #[error("a phrase starts at {start}, before the gap that ends at {gap_end}")]
    StartsBeforeGap { start: u64, gap_end: u64 },
    #[error("a phrase ends at {end}, past the start of the gap at {gap_start}")]
    SpansGap { end: u64, gap_start: u64 },
    #[error("a gap line arrived with no gap waiting")]
    NoGapWaiting,
    #[error(
        "a gap from {} to {} was acknowledged as one from {} to {}",
        waiting.start, waiting.end, line.start, line.end
    )]
    GapMismatch { waiting: Span, line: Span },
    #[error("bye arrived before the end was sent")]
    ByeBeforeEnd,
    #[error("bye names position {position}, the recording ends at {end}")]
    ByePosition { position: u64, end: u64 },
    #[error("bye arrived with a gap not acknowledged")]
    ByeWithGapWaiting,
    #[error("a line arrived after bye")]
    AfterBye,
}

#[derive(Debug, Default)]
enum Phase {
    #[default]
    Starting,
    Listening,
    Done,
}

/// Monitor checks every line of the worker against the ledger.
#[derive(Debug, Default)]
pub struct Monitor {
    phase: Phase,
    last_id: Option<u64>,
    microphone_end: u64,
    system_end: u64,
    gap_end: u64,
}

impl Monitor {
    /// line answers what the line says, or how it contradicts what the worker was sent.
    pub fn line(&mut self, line: Line, ledger: &mut Ledger) -> Result<Event, Violation> {
        match self.phase {
            Phase::Starting => return self.ready(line, ledger),
            Phase::Listening => {}
            Phase::Done => return Err(Violation::AfterBye),
        }
        match line {
            Line::Ready {
                protocol: _,
                engine: _,
            } => Err(Violation::SecondReady),
            Line::Phrase {
                lane,
                id,
                start,
                end,
                text,
            } => {
                let lane = self.phrase(lane, id, Span { start, end }, ledger)?;
                Ok(Event::Phrase {
                    lane,
                    id,
                    start,
                    end,
                    text,
                })
            }
            Line::Gap { start, end } => {
                self.gap(Span { start, end }, ledger)?;
                Ok(Event::Gap { start, end })
            }
            Line::Bye { position } => {
                self.bye(position, ledger)?;
                Ok(Event::Bye)
            }
        }
    }

    fn ready(&mut self, line: Line, ledger: &Ledger) -> Result<Event, Violation> {
        match line {
            Line::Ready { protocol, engine } => {
                match ledger.hello() {
                    Sent::Yes => {}
                    Sent::No => return Err(Violation::ReadyBeforeHello),
                }
                if protocol != PROTOCOL {
                    return Err(Violation::Protocol(protocol));
                }
                self.phase = Phase::Listening;
                Ok(Event::Ready { engine })
            }
            Line::Phrase {
                lane: _,
                id: _,
                start: _,
                end: _,
                text: _,
            }
            | Line::Gap { start: _, end: _ }
            | Line::Bye { position: _ } => Err(Violation::BeforeReady),
        }
    }

    fn phrase(
        &mut self,
        lane: u8,
        id: u64,
        span: Span,
        ledger: &Ledger,
    ) -> Result<Lane, Violation> {
        let (lane, previous) = match lane {
            0 => (Lane::Microphone, &mut self.microphone_end),
            1 => (Lane::System, &mut self.system_end),
            2..=u8::MAX => return Err(Violation::UnknownLane(lane)),
        };
        let Span { start, end } = span;
        if start >= end {
            return Err(Violation::EmptyPhrase(span));
        }
        let sent = ledger.pcm_end();
        if end > sent {
            return Err(Violation::PastSent { end, sent });
        }
        if let Some(last) = self.last_id
            && id <= last
        {
            return Err(Violation::IdNotAscending { id, last });
        }
        if start < *previous {
            return Err(Violation::OverlapsPrevious {
                start,
                previous: *previous,
            });
        }
        if start < self.gap_end {
            return Err(Violation::StartsBeforeGap {
                start,
                gap_end: self.gap_end,
            });
        }
        if let Some(Span {
            start: gap_start,
            end: _,
        }) = ledger.waiting_gap()
            && end > gap_start
        {
            return Err(Violation::SpansGap { end, gap_start });
        }
        *previous = end;
        self.last_id = Some(id);
        Ok(lane)
    }

    fn gap(&mut self, line: Span, ledger: &mut Ledger) -> Result<(), Violation> {
        let Some(waiting) = ledger.waiting_gap() else {
            return Err(Violation::NoGapWaiting);
        };
        if line != waiting {
            return Err(Violation::GapMismatch { waiting, line });
        }
        ledger.acknowledge_gap();
        self.gap_end = line.end;
        Ok(())
    }

    fn bye(&mut self, position: u64, ledger: &Ledger) -> Result<(), Violation> {
        let Some(end) = ledger.end() else {
            return Err(Violation::ByeBeforeEnd);
        };
        if position != end {
            return Err(Violation::ByePosition { position, end });
        }
        if ledger.waiting_gap().is_some() {
            return Err(Violation::ByeWithGapWaiting);
        }
        self.phase = Phase::Done;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::Entry;

    fn ready() -> Line {
        Line::Ready {
            protocol: PROTOCOL,
            engine: "inert".to_owned(),
        }
    }

    fn phrase(lane: u8, id: u64, start: u64, end: u64) -> Line {
        Line::Phrase {
            lane,
            id,
            start,
            end,
            text: "words".to_owned(),
        }
    }

    fn heard(lane: Lane, id: u64, start: u64, end: u64) -> Event {
        Event::Phrase {
            lane,
            id,
            start,
            end,
            text: "words".to_owned(),
        }
    }

    fn gap(start: u64, end: u64) -> Line {
        Line::Gap { start, end }
    }

    fn bye(position: u64) -> Line {
        Line::Bye { position }
    }

    fn enter(ledger: &mut Ledger, entries: &[Entry]) {
        for entry in entries {
            ledger.enter(*entry).unwrap();
        }
    }

    fn listening(entries: &[Entry]) -> (Monitor, Ledger) {
        let mut monitor = Monitor::default();
        let mut ledger = Ledger::default();
        enter(&mut ledger, &[Entry::Hello]);
        monitor.line(ready(), &mut ledger).unwrap();
        enter(&mut ledger, entries);
        (monitor, ledger)
    }

    fn refusal(entries: &[Entry], accepted: &[Line], refused: Line) -> Violation {
        let (mut monitor, mut ledger) = listening(entries);
        for line in accepted {
            monitor.line(line.clone(), &mut ledger).unwrap();
        }
        monitor.line(refused, &mut ledger).unwrap_err()
    }

    const PCM: Entry = Entry::Pcm { end: 100 };
    const HOLE: Entry = Entry::Gap {
        start: 100,
        end: 150,
    };

    #[test]
    fn whole_session_is_accepted_line_by_line() {
        let (mut monitor, mut ledger) = (Monitor::default(), Ledger::default());
        let say = |monitor: &mut Monitor, ledger: &mut Ledger, line: Line, event: Event| {
            assert_eq!(monitor.line(line, ledger), Ok(event));
        };

        enter(&mut ledger, &[Entry::Hello]);
        let engine = "inert".to_owned();
        say(&mut monitor, &mut ledger, ready(), Event::Ready { engine });

        enter(&mut ledger, &[PCM]);
        say(
            &mut monitor,
            &mut ledger,
            phrase(0, 0, 0, 60),
            heard(Lane::Microphone, 0, 0, 60),
        );
        say(
            &mut monitor,
            &mut ledger,
            phrase(1, 1, 10, 100),
            heard(Lane::System, 1, 10, 100),
        );

        enter(&mut ledger, &[HOLE, Entry::Pcm { end: 250 }]);
        say(
            &mut monitor,
            &mut ledger,
            phrase(0, 2, 60, 100),
            heard(Lane::Microphone, 2, 60, 100),
        );
        say(
            &mut monitor,
            &mut ledger,
            gap(100, 150),
            Event::Gap {
                start: 100,
                end: 150,
            },
        );
        say(
            &mut monitor,
            &mut ledger,
            phrase(0, 5, 150, 250),
            heard(Lane::Microphone, 5, 150, 250),
        );
        say(
            &mut monitor,
            &mut ledger,
            phrase(1, 6, 150, 200),
            heard(Lane::System, 6, 150, 200),
        );

        enter(&mut ledger, &[Entry::End { position: 250 }]);
        say(&mut monitor, &mut ledger, bye(250), Event::Bye);
    }

    #[test]
    fn ready_before_hello_was_entered_is_refused() {
        assert_eq!(
            Monitor::default().line(ready(), &mut Ledger::default()),
            Err(Violation::ReadyBeforeHello)
        );
    }

    #[test]
    fn line_before_ready_is_refused() {
        let mut ledger = Ledger::default();
        enter(&mut ledger, &[Entry::Hello, PCM]);
        assert_eq!(
            Monitor::default().line(phrase(0, 0, 0, 10), &mut ledger),
            Err(Violation::BeforeReady)
        );
    }

    #[test]
    fn wrong_protocol_is_refused() {
        let mut ledger = Ledger::default();
        enter(&mut ledger, &[Entry::Hello]);
        let other = Line::Ready {
            protocol: PROTOCOL + 1,
            engine: "inert".to_owned(),
        };
        assert_eq!(
            Monitor::default().line(other, &mut ledger),
            Err(Violation::Protocol(PROTOCOL + 1))
        );
    }

    #[test]
    fn second_ready_is_refused() {
        assert_eq!(refusal(&[], &[], ready()), Violation::SecondReady);
    }

    #[test]
    fn third_lane_is_refused() {
        assert_eq!(
            refusal(&[PCM], &[], phrase(2, 0, 0, 10)),
            Violation::UnknownLane(2)
        );
    }

    #[test]
    fn start_not_below_end_is_refused() {
        assert_eq!(
            refusal(&[PCM], &[], phrase(0, 0, 10, 10)),
            Violation::EmptyPhrase(Span { start: 10, end: 10 })
        );
    }

    #[test]
    fn end_past_the_highest_pcm_end_is_refused() {
        assert_eq!(
            refusal(&[PCM], &[], phrase(0, 0, 0, 101)),
            Violation::PastSent {
                end: 101,
                sent: 100
            }
        );
    }

    #[test]
    fn repeated_id_is_refused() {
        assert_eq!(
            refusal(&[PCM], &[phrase(0, 4, 0, 10)], phrase(1, 4, 0, 10)),
            Violation::IdNotAscending { id: 4, last: 4 }
        );
    }

    #[test]
    fn id_that_goes_down_is_refused() {
        assert_eq!(
            refusal(&[PCM], &[phrase(0, 4, 0, 10)], phrase(1, 3, 0, 10)),
            Violation::IdNotAscending { id: 3, last: 4 }
        );
    }

    #[test]
    fn phrase_that_starts_before_its_lane_ended_is_refused() {
        assert_eq!(
            refusal(&[PCM], &[phrase(0, 0, 0, 10)], phrase(0, 1, 9, 20)),
            Violation::OverlapsPrevious {
                start: 9,
                previous: 10
            }
        );
    }

    #[test]
    fn phrase_that_ends_past_the_start_of_a_waiting_gap_is_refused() {
        assert_eq!(
            refusal(
                &[PCM, HOLE, Entry::Pcm { end: 250 }],
                &[],
                phrase(0, 0, 90, 101)
            ),
            Violation::SpansGap {
                end: 101,
                gap_start: 100
            }
        );
    }

    #[test]
    fn phrase_that_starts_before_the_end_of_an_acknowledged_gap_is_refused() {
        assert_eq!(
            refusal(
                &[PCM, HOLE, Entry::Pcm { end: 250 }],
                &[gap(100, 150)],
                phrase(0, 0, 149, 200)
            ),
            Violation::StartsBeforeGap {
                start: 149,
                gap_end: 150
            }
        );
    }

    #[test]
    fn gap_line_with_no_gap_waiting_is_refused() {
        assert_eq!(refusal(&[PCM], &[], gap(100, 150)), Violation::NoGapWaiting);
    }

    #[test]
    fn gap_line_one_frame_off_is_refused() {
        assert_eq!(
            refusal(&[PCM, HOLE], &[], gap(100, 151)),
            Violation::GapMismatch {
                waiting: Span {
                    start: 100,
                    end: 150
                },
                line: Span {
                    start: 100,
                    end: 151
                },
            }
        );
    }

    #[test]
    fn bye_before_end_was_entered_is_refused() {
        assert_eq!(refusal(&[PCM], &[], bye(100)), Violation::ByeBeforeEnd);
    }

    #[test]
    fn bye_at_another_position_is_refused() {
        assert_eq!(
            refusal(&[PCM, Entry::End { position: 100 }], &[], bye(99)),
            Violation::ByePosition {
                position: 99,
                end: 100
            }
        );
    }

    #[test]
    fn bye_with_a_gap_waiting_is_refused() {
        assert_eq!(
            refusal(&[PCM, HOLE, Entry::End { position: 150 }], &[], bye(150)),
            Violation::ByeWithGapWaiting
        );
    }

    #[test]
    fn line_after_bye_is_refused() {
        assert_eq!(
            refusal(
                &[PCM, Entry::End { position: 100 }],
                &[bye(100)],
                phrase(0, 0, 0, 10)
            ),
            Violation::AfterBye
        );
    }

    #[test]
    fn phrase_is_refused_until_its_pcm_is_entered() {
        let (mut monitor, mut ledger) = listening(&[]);
        assert_eq!(
            monitor.line(phrase(0, 0, 0, 100), &mut ledger),
            Err(Violation::PastSent { end: 100, sent: 0 })
        );
        enter(&mut ledger, &[PCM]);
        assert_eq!(
            monitor.line(phrase(0, 0, 0, 100), &mut ledger),
            Ok(heard(Lane::Microphone, 0, 0, 100))
        );
    }
}
