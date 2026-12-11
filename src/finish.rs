use std::sync::mpsc::{self, SendError, Sender};
use std::thread::{self, JoinHandle};

use tracing::error;

use crate::sink::{Lease, Recording, Sink, SinkError};

/// Deferred is a sink that completes recordings on a thread of its own, in the order it got them.
pub struct Deferred {
    endings: Sender<(Recording, Lease)>,
    finisher: JoinHandle<()>,
}

impl Deferred {
    /// spawn starts the thread that hands every ending to `inner`.
    pub fn spawn(inner: impl Sink + Send + 'static) -> Self {
        let (endings, queued) = mpsc::channel();
        let finisher = thread::spawn(move || {
            for (recording, lease) in queued {
                if let Err(failure) = inner.accept(recording, lease) {
                    error!("the recording was not completed: {failure}");
                }
            }
        });
        Self { endings, finisher }
    }

    /// join returns once every ending already handed over has been completed.
    pub fn join(self) {
        let Self { endings, finisher } = self;
        drop(endings);
        if finisher.join().is_err() {
            error!("the finisher thread panicked");
        }
    }
}

impl Sink for Deferred {
    fn accept(&self, recording: Recording, lease: Lease) -> Result<(), SinkError> {
        let Self {
            endings,
            finisher: _,
        } = self;
        if let Err(SendError((recording, lease))) = endings.send((recording, lease)) {
            error!(
                "{} is left for the next start to complete: the finisher thread has stopped",
                recording.partial.display()
            );
            drop(lease);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::Receiver;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use chrono::Local;

    use super::*;
    use crate::activity::BundleId;
    use crate::capture::Verdict;
    use crate::macos::{self, Lock};
    use crate::sink::{self, CompletionHook, Origin, StartRecord};
    use crate::writer::Written;

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mimi-finish-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let Self(path) = self;
            let _ = fs::remove_dir_all(path);
        }
    }

    struct GatedSink {
        entered: Sender<()>,
        gate: Receiver<()>,
        accepted: Arc<Mutex<Vec<String>>>,
    }

    impl Sink for GatedSink {
        fn accept(&self, recording: Recording, _lease: Lease) -> Result<(), SinkError> {
            let Self {
                entered,
                gate,
                accepted,
            } = self;
            let _ = entered.send(());
            let _ = gate.recv();
            accepted
                .lock()
                .expect("the accepted labels")
                .push(recording.label);
            Ok(())
        }
    }

    fn recording(partial: PathBuf, label: &str) -> Recording {
        let now = Local::now();
        Recording {
            partial,
            started_at: now,
            ended_at: now,
            bundle_id: BundleId::new("us.zoom.xos"),
            label: label.to_owned(),
            sample_rate: 24_000,
            channels: 2,
            device_changes: 0,
            failed_device_changes: 0,
            verdict: Verdict::Undecided,
            written: Written::Whole,
            dropped_blocks: 0,
            origin: Origin::Session,
            participants: Vec::new(),
        }
    }

    fn hand_over(deferred: &Deferred, label: &str) {
        let partial = PathBuf::from(format!("{label}.aac.partial"));
        deferred
            .accept(recording(partial, label), Lease::Absent)
            .expect("an ending is always taken");
    }

    struct Gate {
        entries: Receiver<()>,
        release: Sender<()>,
        accepted: Arc<Mutex<Vec<String>>>,
    }

    fn gated() -> (GatedSink, Gate) {
        let (entered, entries) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let sink = GatedSink {
            entered,
            gate,
            accepted: Arc::clone(&accepted),
        };
        let held = Gate {
            entries,
            release,
            accepted,
        };
        (sink, held)
    }

    #[test]
    fn endings_are_finalized_in_the_order_they_were_handed_over() {
        let (
            sink,
            Gate {
                entries: _entries,
                release,
                accepted,
            },
        ) = gated();
        let deferred = Deferred::spawn(sink);

        for label in ["first", "second", "third"] {
            hand_over(&deferred, label);
        }
        drop(release);
        deferred.join();

        assert_eq!(
            *accepted.lock().expect("the accepted labels"),
            ["first", "second", "third"]
        );
    }

    #[test]
    fn join_returns_only_after_every_queued_ending_was_accepted() {
        let (
            sink,
            Gate {
                entries,
                release,
                accepted,
            },
        ) = gated();
        let deferred = Deferred::spawn(sink);
        for label in ["first", "second", "third"] {
            hand_over(&deferred, label);
        }

        let seen_at_return = thread::scope(|scope| {
            let joiner = scope.spawn(|| {
                deferred.join();
                accepted.lock().expect("the accepted labels").len()
            });
            for _ in 0..3 {
                entries
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the next ending is being finalized");
                release.send(()).expect("release it");
            }
            joiner.join().expect("the joiner")
        });

        assert_eq!(seen_at_return, 3);
    }

    struct PanickingSink {
        gate: Receiver<()>,
    }

    impl Sink for PanickingSink {
        fn accept(&self, recording: Recording, _lease: Lease) -> Result<(), SinkError> {
            let Self { gate } = self;
            let _ = gate.recv();
            panic!("{} cannot be completed", recording.label);
        }
    }

    #[test]
    fn a_finisher_that_panics_releases_every_queued_lease_and_still_joins() {
        let dir = TempDir::new();
        let TempDir(path) = &dir;
        let record = StartRecord {
            started_at: "2026-08-30T14:32:05+02:00".to_owned(),
            bundle_id: BundleId::new("us.zoom.xos"),
            label: "zoom".to_owned(),
            sample_rate: 24_000,
            channels: 2,
            hook: CompletionHook::Absent,
        };
        let (release, gate) = mpsc::channel();
        let deferred = Deferred::spawn(PanickingSink { gate });
        for stem in ["first", "second"] {
            let (partial, lease) = sink::reserve(
                path,
                stem.to_owned(),
                &record,
                &mut sink::Locks::Assumed,
                sink::open_leased,
            )
            .expect("reserve");
            deferred
                .accept(recording(partial, stem), lease)
                .expect("an ending is always taken");
        }

        drop(release);
        deferred.join();

        for stem in ["first", "second"] {
            let record =
                fs::File::open(path.join(format!("{stem}.json.partial"))).expect("the record");
            assert_eq!(macos::try_lock(&record), Lock::Taken, "{stem}");
        }
    }

    #[test]
    fn a_finisher_that_has_stopped_leaves_the_session_for_recovery() {
        let dir = TempDir::new();
        let TempDir(path) = &dir;
        let record = StartRecord {
            started_at: "2026-08-30T14:32:05+02:00".to_owned(),
            bundle_id: BundleId::new("us.zoom.xos"),
            label: "zoom".to_owned(),
            sample_rate: 24_000,
            channels: 2,
            hook: CompletionHook::Absent,
        };
        let stem = "2026-08-30T14-32-05-zoom".to_owned();
        let (partial, lease) = sink::reserve(
            path,
            stem.clone(),
            &record,
            &mut sink::Locks::Assumed,
            sink::open_leased,
        )
        .expect("reserve");
        let start_record = path.join(format!("{stem}.json.partial"));
        let (endings, queued) = mpsc::channel();
        drop(queued);
        let deferred = Deferred {
            endings,
            finisher: thread::spawn(|| {}),
        };

        let handed = deferred.accept(recording(partial.clone(), "zoom"), lease);

        assert!(handed.is_ok());
        assert!(partial.exists(), "the audio stays for recovery");
        let record = fs::File::open(&start_record).expect("the start record stays");
        assert_eq!(macos::try_lock(&record), Lock::Taken);
        deferred.join();
    }
}
