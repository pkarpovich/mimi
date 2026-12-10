use std::time::{Duration, Instant};

use tracing::warn;

use crate::supervisor::{Cancel, Progress, Settings, Supervisor};
use crate::tee::{TEE_SLOTS, Tap, Tee, tee};

pub const SPEECH_EXIT_DRAIN: Duration = Duration::from_secs(2);
pub const SPEECH_EXIT_REAP: Duration = Duration::from_secs(1);

/// Supervisors holds at most one supervisor that runs and one whose worker is being killed.
#[derive(Debug, Default)]
pub struct Supervisors {
    running: Option<Supervisor>,
    retiring: Option<Supervisor>,
    concluding: Vec<Supervisor>,
}

impl Supervisors {
    /// start supersedes the running supervisor, and answers `None` while the one before it still has a worker.
    pub fn start(
        &mut self,
        settings: Settings,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Option<Tee> {
        self.admit(|tap| Supervisor::start(settings, tap, clock))
    }

    fn admit(&mut self, launch: impl FnOnce(Tap) -> Supervisor) -> Option<Tee> {
        self.sweep();
        if let Some(previous) = &self.running {
            if self.retiring.is_some() {
                warn!("no live transcript for this recording: two speech workers are still there");
                return None;
            }
            previous.cancel(Cancel::Superseded);
            self.retiring = self.running.take();
        }
        let (tee, tap) = tee(TEE_SLOTS);
        self.running = Some(launch(tap));
        Some(tee)
    }

    fn sweep(&mut self) {
        let Self {
            running,
            retiring,
            concluding,
        } = self;
        for place in [running, retiring] {
            let Some(supervisor) = place else { continue };
            match supervisor.progress(Duration::ZERO) {
                Some(Progress::Reaped | Progress::Finished(_)) => concluding.extend(place.take()),
                None => {}
            }
        }
        concluding.retain(|supervisor| supervisor.progress(Duration::ZERO).is_none());
    }

    /// close gives the supervisors `drain` to finish, cancels what is left and gives its workers `reap` to die.
    pub fn close(self, drain: Duration, reap: Duration) {
        let Self {
            running,
            retiring,
            concluding,
        } = self;
        let deadline = Instant::now() + drain;
        let mut left = Vec::new();
        for supervisor in [running, retiring].into_iter().flatten() {
            match supervisor.progress(until(deadline)) {
                Some(Progress::Reaped | Progress::Finished(_)) => {
                    supervisor.progress(until(deadline));
                }
                None => left.push(supervisor),
            }
        }
        for supervisor in concluding {
            supervisor.progress(until(deadline));
        }
        for supervisor in &left {
            supervisor.cancel(Cancel::Shutdown);
        }
        let deadline = Instant::now() + reap;
        for supervisor in left {
            supervisor.progress(until(deadline));
        }
    }
}

fn until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::mem;
    use std::sync::mpsc;
    use std::thread;

    use super::*;
    use crate::supervisor::Gates;
    use crate::supervisor::tests::{
        ANSWERS, TempDir, WAIT, alive, answering, block, end_line, meeting,
    };
    use crate::tee::{Ending, Offer};
    use crate::transcript::{Outcome, Reason};

    const HELD: Duration = Duration::from_secs(20);
    const POLL: Duration = Duration::from_millis(10);
    const SLEEPS: &str = "exec sleep 600";

    #[derive(Default)]
    struct Registry(Supervisors);

    impl Registry {
        fn start(&mut self, dir: &TempDir, script: &str) -> Option<Tee> {
            self.0
                .start(dir.fake(script, Default::default()), Instant::now)
        }

        fn start_gated(&mut self, dir: &TempDir, script: &str, gates: Gates) -> Option<Tee> {
            let settings = dir.fake(script, Default::default());
            self.0
                .admit(|tap| Supervisor::start_gated(settings, tap, Box::new(Instant::now), gates))
        }

        fn close(&mut self, drain: Duration, reap: Duration) {
            mem::take(&mut self.0).close(drain, reap);
        }
    }

    impl Drop for Registry {
        fn drop(&mut self) {
            self.close(Duration::ZERO, WAIT);
        }
    }

    fn held() -> (mpsc::Sender<()>, Box<dyn FnOnce() + Send>) {
        let (release, gate) = mpsc::channel::<()>();
        let hold = Box::new(move || {
            let _ = gate.recv_timeout(HELD);
        });
        (release, hold)
    }

    fn pid_of(dir: &TempDir) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let pid = fs::read_to_string(dir.pid()).unwrap_or_default();
            if pid.ends_with('\n') {
                return pid.trim().to_owned();
            }
            assert!(Instant::now() < deadline, "the worker did not start");
            thread::sleep(POLL);
        }
    }

    fn assert_ended(dir: &TempDir, outcome: Outcome) {
        let expected = end_line(outcome);
        let deadline = Instant::now() + WAIT;
        while fs::read_to_string(dir.transcript())
            .unwrap_or_default()
            .lines()
            .next_back()
            != Some(expected.as_str())
        {
            assert!(Instant::now() < deadline, "no {expected}");
            thread::sleep(POLL);
        }
    }

    #[test]
    fn a_second_start_supersedes_the_supervisor_that_still_waits() {
        let first = TempDir::new("registry-superseded-first");
        let second = TempDir::new("registry-superseded-second");
        let mut registry = Registry::default();
        let _first_tee = registry.start(&first, SLEEPS).unwrap();
        let pid = pid_of(&first);

        let _second_tee = registry.start(&second, SLEEPS).unwrap();

        assert_ended(&first, Outcome::Incomplete(Reason::Superseded));
        assert!(!alive(&pid), "the worker {pid} is still there");
    }

    #[test]
    fn a_third_worker_is_refused_until_the_first_is_reaped() {
        let first = TempDir::new("registry-third-first");
        let second = TempDir::new("registry-third-second");
        let third = TempDir::new("registry-third-third");
        let fourth = TempDir::new("registry-third-fourth");
        let mut registry = Registry::default();
        let (release, hold) = held();
        let gates = Gates {
            reaped: hold,
            ..Gates::open()
        };
        let _first_tee = registry.start_gated(&first, SLEEPS, gates).unwrap();
        let second_tee = registry.start(&second, SLEEPS).unwrap();

        let asked = Instant::now();
        assert!(registry.start(&third, SLEEPS).is_none());

        assert!(asked.elapsed() < WAIT);
        assert!(!third.transcript().exists());
        assert_eq!(second_tee.offer(block(0, 1)), Offer::Queued);
        drop(release);
        assert_ended(&first, Outcome::Incomplete(Reason::Superseded));
        assert!(registry.start(&fourth, SLEEPS).is_some());
    }

    #[test]
    fn a_transcript_still_being_written_occupies_no_place() {
        let first = TempDir::new("registry-writing-first");
        let second = TempDir::new("registry-writing-second");
        let third = TempDir::new("registry-writing-third");
        let mut registry = Registry::default();
        let (release, hold) = held();
        let (arrived, writing) = mpsc::channel();
        let gates = Gates {
            end: Box::new(move || {
                let _ = arrived.send(());
                hold();
            }),
            ..Gates::open()
        };
        let tee = registry
            .start_gated(&first, &answering(&ANSWERS), gates)
            .unwrap();
        meeting(tee, Ending::Whole { position: 960 });
        writing.recv_timeout(WAIT).unwrap();

        assert!(registry.start(&second, SLEEPS).is_some());
        assert!(registry.start(&third, SLEEPS).is_some());

        drop(release);
        assert_ended(&first, Outcome::Complete);
    }

    #[test]
    fn close_lets_a_finishing_supervisor_end_as_complete() {
        let dir = TempDir::new("registry-drain");
        let mut registry = Registry::default();
        let tee = registry.start(&dir, &answering(&ANSWERS)).unwrap();
        meeting(tee, Ending::Whole { position: 960 });

        let asked = Instant::now();
        registry.close(WAIT, WAIT);

        assert!(asked.elapsed() < WAIT);
        assert_eq!(dir.lines().last(), Some(&end_line(Outcome::Complete)));
    }

    #[test]
    fn close_cancels_what_is_left_and_does_not_wait_past_its_bounds() {
        let first = TempDir::new("registry-cancel-first");
        let second = TempDir::new("registry-cancel-second");
        let mut registry = Registry::default();
        let (release, hold) = held();
        let gates = Gates {
            reaped: hold,
            ..Gates::open()
        };
        let _first_tee = registry.start_gated(&first, SLEEPS, gates).unwrap();
        let first_pid = pid_of(&first);
        let _second_tee = registry.start(&second, SLEEPS).unwrap();
        let second_pid = pid_of(&second);

        let asked = Instant::now();
        registry.close(Duration::from_millis(100), Duration::from_millis(500));

        assert!(asked.elapsed() < WAIT);
        drop(release);
        assert_ended(&first, Outcome::Incomplete(Reason::Superseded));
        assert_ended(&second, Outcome::Incomplete(Reason::Shutdown));
        for pid in [first_pid, second_pid] {
            assert!(!alive(&pid), "the worker {pid} is still there");
        }
    }

    #[test]
    fn close_does_not_wait_for_a_transcript_stuck_on_its_disk() {
        let first = TempDir::new("registry-stuck-first");
        let second = TempDir::new("registry-stuck-second");
        let mut registry = Registry::default();
        let (release, hold) = held();
        let (arrived, writing) = mpsc::channel();
        let gates = Gates {
            end: Box::new(move || {
                let _ = arrived.send(());
                hold();
            }),
            ..Gates::open()
        };
        let tee = registry
            .start_gated(&first, &answering(&ANSWERS), gates)
            .unwrap();
        meeting(tee, Ending::Whole { position: 960 });
        writing.recv_timeout(WAIT).unwrap();
        let _second_tee = registry.start(&second, SLEEPS).unwrap();

        let asked = Instant::now();
        registry.close(Duration::from_millis(100), Duration::from_millis(500));

        assert!(asked.elapsed() < WAIT);
        drop(release);
        assert_ended(&first, Outcome::Complete);
    }

    #[test]
    fn close_returns_at_once_when_nothing_runs() {
        let asked = Instant::now();
        Supervisors::default().close(WAIT, WAIT);
        assert!(asked.elapsed() < WAIT);
    }
}
