use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Instant;

use speech_host::{SPEECH_EXIT_DRAIN, SPEECH_EXIT_REAP, Settings, Supervisors, Tee, Timeouts};
use tracing::warn;

use crate::config::LiveTranscript;
use crate::session::Transcripts;

const WORKER: &str = "mimi-speech";
const MODEL_RELATIVE_PATH: &str = "Library/Application Support/mimi/models/gigaam-v4";

/// LiveTranscripts gives each session a transcript fed by a speech worker of its own.
pub struct LiveTranscripts<C> {
    supervisors: Supervisors,
    worker: PathBuf,
    model: PathBuf,
    clock: C,
}

/// model_dir is where every build of mimi under `home` looks for the model.
pub fn model_dir(home: &Path) -> PathBuf {
    home.join(MODEL_RELATIVE_PATH)
}

/// beside answers the transcripts `switch` asks for, if the worker is there next to `program`.
pub fn beside(
    switch: LiveTranscript,
    program: &Path,
    model: PathBuf,
) -> Option<LiveTranscripts<fn() -> Instant>> {
    match switch {
        LiveTranscript::Off => return None,
        LiveTranscript::On => {}
    }
    let worker = program.with_file_name(WORKER);
    if !worker.is_file() {
        warn!(
            "live_transcript is on but there is no {}, so no transcript is written",
            worker.display()
        );
        return None;
    }
    Some(LiveTranscripts {
        supervisors: Supervisors::default(),
        worker,
        model,
        clock: Instant::now,
    })
}

impl<C> LiveTranscripts<C> {
    /// close lets the last transcripts finish within the exit's bounds.
    pub fn close(self) {
        let Self {
            supervisors,
            worker: _,
            model: _,
            clock: _,
        } = self;
        supervisors.close(SPEECH_EXIT_DRAIN, SPEECH_EXIT_REAP);
    }
}

fn settings(worker: &Path, model: &Path, partial: &Path, started_at: &str) -> Settings {
    Settings {
        program: worker.to_path_buf(),
        arguments: vec![OsString::from("--model"), model.as_os_str().to_owned()],
        partial: partial.to_path_buf(),
        started_at: started_at.to_owned(),
        timeouts: Timeouts::default(),
    }
}

impl<C> Transcripts for LiveTranscripts<C>
where
    C: Fn() -> Instant + Clone + Send + Sync + 'static,
{
    fn begin(&mut self, partial: &Path, started_at: &str) -> Option<Tee> {
        let Self {
            supervisors,
            worker,
            model,
            clock,
        } = self;
        let settings = settings(worker, model, partial, started_at);
        supervisors.start(settings, clock.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);
    const HELD: Duration = Duration::from_secs(20);

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mimi-speech-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            let Self(path) = self;
            path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let Self(path) = self;
            let _ = fs::remove_dir_all(path);
        }
    }

    #[test]
    fn the_model_is_in_the_application_support_of_the_home() {
        assert_eq!(
            model_dir(Path::new("/Users/tester")),
            Path::new("/Users/tester/Library/Application Support/mimi/models/gigaam-v4")
        );
    }

    #[test]
    fn a_session_gives_the_worker_the_model_directory() {
        let Settings {
            program,
            arguments,
            partial: _,
            started_at: _,
            timeouts: _,
        } = settings(
            Path::new("/app/mimi-speech"),
            Path::new("/models/not there"),
            Path::new("/out/meeting.aac.partial"),
            "2026-12-10T14:32:05+01:00",
        );
        assert_eq!(program, Path::new("/app/mimi-speech"));
        assert_eq!(arguments, ["--model", "/models/not there"]);
    }

    #[test]
    fn beginning_starts_the_worker_with_the_model_directory() {
        let dir = TempDir::new();
        let worker = dir.join(WORKER);
        fs::write(&worker, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n").expect("a worker");
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).expect("an executable");
        let model = dir.join("model");
        let mut transcripts = LiveTranscripts {
            supervisors: Supervisors::default(),
            worker,
            model: model.clone(),
            clock: Instant::now,
        };

        let tee = transcripts.begin(
            &dir.join("meeting.aac.partial"),
            "2026-12-10T14:32:05+01:00",
        );

        let expected = format!("--model\n{}\n", model.display());
        let arguments = dir.join("mimi-speech.args");
        let deadline = Instant::now() + WAIT;
        while fs::read_to_string(&arguments).ok().as_ref() != Some(&expected) {
            assert!(Instant::now() < deadline, "the worker got other arguments");
            thread::sleep(Duration::from_millis(10));
        }
        drop(tee);
        transcripts.close();
    }

    #[test]
    fn the_switch_off_builds_nothing_even_with_a_worker_there() {
        let dir = TempDir::new();
        fs::write(dir.join(WORKER), "").expect("a worker");
        assert!(beside(LiveTranscript::Off, &dir.join("mimi"), dir.join("model")).is_none());
    }

    #[test]
    fn the_switch_on_without_a_worker_builds_nothing() {
        let dir = TempDir::new();
        assert!(beside(LiveTranscript::On, &dir.join("mimi"), dir.join("model")).is_none());
    }

    #[test]
    fn the_switch_on_uses_the_worker_beside_the_executable() {
        let dir = TempDir::new();
        fs::write(dir.join(WORKER), "").expect("a worker");
        let transcripts = beside(LiveTranscript::On, &dir.join("mimi"), dir.join("model"))
            .expect("a worker is there");
        assert_eq!(transcripts.worker, dir.join(WORKER));
    }

    #[test]
    fn beginning_returns_while_the_creation_of_the_transcript_is_held() {
        let dir = TempDir::new();
        let transcript = dir.join("meeting.live.jsonl");
        let (arrived, holding) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let first = Arc::new(Mutex::new(Some((arrived, gate))));
        let clock = move || {
            let held = first.lock().expect("the gate").take();
            if let Some((arrived, gate)) = held {
                let _ = arrived.send(());
                let _ = gate.recv_timeout(HELD);
            }
            Instant::now()
        };
        let mut transcripts = LiveTranscripts {
            supervisors: Supervisors::default(),
            worker: PathBuf::from("/usr/bin/true"),
            model: dir.join("model"),
            clock,
        };

        let asked = Instant::now();
        let tee = transcripts.begin(
            &dir.join("meeting.aac.partial"),
            "2026-12-10T14:32:05+01:00",
        );

        assert!(asked.elapsed() < WAIT);
        assert!(tee.is_some());
        holding.recv_timeout(WAIT).expect("the supervisor's thread");
        assert!(!transcript.exists(), "the creation is still held");

        drop(release);
        let deadline = Instant::now() + WAIT;
        while !transcript.exists() {
            assert!(Instant::now() < deadline, "no transcript");
            thread::sleep(Duration::from_millis(10));
        }
        drop(tee);
        transcripts.close();
    }
}
