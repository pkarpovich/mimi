#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use speech_host::{
    Block, Cancel, Ending, Offer, Outcome, Progress, Reason, Settings, Supervisor, TEE_SLOTS, Tee,
    Timeouts, tee,
};
use speech_protocol::Rate;

const WAIT: Duration = Duration::from_secs(10);
const RATE: u32 = 24_000;
const STARTED_AT: &str = "2026-12-10T14:32:05+01:00";
const START: &str =
    r#"{"kind":"start","started_at":"2026-12-10T14:32:05+01:00","lanes":["microphone","system"]}"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("speech-host-{}-{name}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn lines(&self) -> Vec<String> {
        let Self(path) = self;
        let text = fs::read_to_string(path.join("meeting.live.jsonl")).unwrap();
        let mut lines = Vec::new();
        for line in text.lines() {
            lines.push(line.to_owned());
        }
        lines
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let Self(path) = self;
        let _ = fs::remove_dir_all(path);
    }
}

struct Running(Supervisor);

impl Running {
    fn finished(&self) -> Outcome {
        let Self(supervisor) = self;
        assert_eq!(supervisor.progress(WAIT), Some(Progress::Reaped));
        let Some(Progress::Finished(outcome)) = supervisor.progress(WAIT) else {
            panic!("the supervisor did not finish");
        };
        outcome
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let Self(supervisor) = self;
        if thread::panicking() {
            supervisor.cancel(Cancel::Shutdown);
            supervisor.progress(WAIT);
        }
    }
}

fn start(dir: &TempDir) -> (Running, Tee) {
    start_with(dir, Vec::new())
}

fn start_with(dir: &TempDir, arguments: Vec<OsString>) -> (Running, Tee) {
    let TempDir(path) = dir;
    let settings = Settings {
        program: PathBuf::from(env!("CARGO_BIN_EXE_mimi-speech")),
        arguments,
        partial: path.join("meeting.aac.partial"),
        started_at: STARTED_AT.to_owned(),
        timeouts: Timeouts::default(),
    };
    let (tee, tap) = tee(TEE_SLOTS);
    let supervisor = Supervisor::start(settings, tap, Instant::now);
    (Running(supervisor), tee)
}

fn offer(tee: &Tee, position: u64, frames: u32) {
    let block = Block {
        rate: Rate::new(RATE).unwrap(),
        position,
        frames,
        samples: vec![0.25; frames as usize * 2],
    };
    assert_eq!(tee.offer(block), Offer::Queued);
}

#[test]
fn a_meeting_with_a_hole_gives_a_complete_transcript() {
    let dir = TempDir::new("meeting");
    let (running, tee) = start(&dir);
    offer(&tee, 0, 12_000);
    offer(&tee, 12_000, 24_000);
    offer(&tee, 48_000, 12_000);
    tee.close(Ending::Whole { position: 60_000 });

    assert_eq!(running.finished(), Outcome::Complete);
    assert_eq!(
        dir.lines(),
        [
            START,
            r#"{"kind":"ready","engine":"inert","rate":24000}"#,
            r#"{"kind":"phrase","lane":"microphone","id":0,"start_ms":0,"end_ms":1000,"text":"24000 frames"}"#,
            r#"{"kind":"phrase","lane":"system","id":1,"start_ms":0,"end_ms":1000,"text":"24000 frames"}"#,
            r#"{"kind":"phrase","lane":"microphone","id":2,"start_ms":1000,"end_ms":1500,"text":"12000 frames"}"#,
            r#"{"kind":"phrase","lane":"system","id":3,"start_ms":1000,"end_ms":1500,"text":"12000 frames"}"#,
            r#"{"kind":"gap","start_ms":1500,"end_ms":2000}"#,
            r#"{"kind":"phrase","lane":"microphone","id":4,"start_ms":2000,"end_ms":2500,"text":"12000 frames"}"#,
            r#"{"kind":"phrase","lane":"system","id":5,"start_ms":2000,"end_ms":2500,"text":"12000 frames"}"#,
            r#"{"kind":"end","outcome":"complete"}"#,
        ]
    );
}

#[test]
fn a_recording_with_no_block_has_no_audio_and_leaves_no_worker() {
    let dir = TempDir::new("empty");
    let (running, tee) = start(&dir);
    tee.close(Ending::Whole { position: 0 });

    assert_eq!(running.finished(), Outcome::Incomplete(Reason::NoAudio));
    assert_eq!(
        dir.lines(),
        [
            START,
            r#"{"kind":"end","outcome":"incomplete","reason":"no audio"}"#,
        ]
    );
}

#[test]
fn a_missing_model_ends_the_transcript_as_no_model() {
    let dir = TempDir::new("no-model");
    let TempDir(path) = &dir;
    let arguments = vec![
        OsString::from("--model"),
        path.join("model").into_os_string(),
    ];
    let (running, tee) = start_with(&dir, arguments);

    assert_eq!(running.finished(), Outcome::Incomplete(Reason::NoModel));
    assert_eq!(
        dir.lines(),
        [
            START,
            r#"{"kind":"end","outcome":"incomplete","reason":"no model"}"#,
        ]
    );
    drop(tee);
}
