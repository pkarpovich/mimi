use std::ffi::OsString;
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use speech_protocol::{EXIT_NO_MODEL, Lines, Rate};
use tracing::{info, warn};

use crate::feed::{Entry, Feed, Outgoing};
use crate::ledger::Ledger;
use crate::monitor::{Event, Monitor};
use crate::tee::{Ending, Taken, Tap};
use crate::transcript::{Outcome, Reason, Transcript, TranscriptError, TranscriptLine};

const NICE: &str = "/usr/bin/nice";
const NICENESS: &str = "10";
const NOT_INVOKED: i32 = 126;
const NOT_FOUND: i32 = 127;
const NO_MODEL: i32 = EXIT_NO_MODEL as i32;
const READ_LEN: usize = 8192;
const IDLE: u64 = 0;

/// Timeouts is how long a supervisor waits for its worker, and how often it looks.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub ready: Duration,
    pub end: Duration,
    pub stall: Duration,
    pub tick: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            ready: Duration::from_secs(30),
            end: Duration::from_secs(10),
            stall: Duration::from_secs(10),
            tick: Duration::from_millis(20),
        }
    }
}

/// Settings is what one supervisor runs and where its transcript goes.
#[derive(Debug, Clone)]
pub struct Settings {
    pub program: PathBuf,
    pub arguments: Vec<OsString>,
    pub partial: PathBuf,
    pub started_at: String,
    pub timeouts: Timeouts,
}

/// Cancel is why a supervisor is stopped from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cancel {
    Superseded,
    Shutdown,
}

/// Progress is what a supervisor announces, `Reaped` first and `Finished` after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Reaped,
    Finished(Outcome),
}

#[derive(Debug)]
enum Report {
    HelloSent,
    Ready,
    EndSent,
    Fed(Fed),
    Heard(Heard),
    Cancel(Cancel),
}

#[derive(Debug, Clone, Copy)]
enum Fed {
    Delivered,
    Short(Reason),
}

#[derive(Debug, Clone, Copy)]
enum Heard {
    Bye,
    Silent,
    Broken(Reason),
}

#[derive(Clone, Copy)]
enum Audio {
    Absent,
    Sent,
}

enum Handshake {
    Unsent,
    Waiting(Instant),
    Ready,
}

#[derive(Clone, Copy)]
struct Closing {
    since: Instant,
    cause: Option<Reason>,
}

type Clock = Box<dyn Fn() -> Instant + Send + Sync>;

type Gate = Box<dyn FnOnce() + Send>;

static SPAWN: Mutex<()> = Mutex::new(());

/// Gates is where a test holds a supervisor back.
pub(crate) struct Gates {
    pub(crate) written: Box<dyn FnMut() + Send>,
    pub(crate) reaped: Gate,
    pub(crate) end: Gate,
}

impl Gates {
    /// open holds nothing back.
    pub(crate) fn open() -> Self {
        Self {
            written: Box::new(|| {}),
            reaped: Box::new(|| {}),
            end: Box::new(|| {}),
        }
    }
}

struct Shared {
    ledger: Mutex<Ledger>,
    rate: OnceLock<Rate>,
    abandoned: AtomicBool,
    writing_since: AtomicU64,
    epoch: Instant,
    clock: Clock,
}

impl Shared {
    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stamp(&self) -> u64 {
        let elapsed = (self.clock)().saturating_duration_since(self.epoch);
        u64::try_from(elapsed.as_nanos())
            .unwrap_or(u64::MAX)
            .saturating_add(1)
    }

    fn stalled(&self, now: Instant, limit: Duration) -> bool {
        let since = self.writing_since.load(Ordering::SeqCst);
        if since == IDLE {
            return false;
        }
        let since = Duration::from_nanos(since.saturating_sub(1));
        now.saturating_duration_since(self.epoch)
            .saturating_sub(since)
            >= limit
    }
}

struct Channels {
    reports: Sender<Report>,
    inbox: Receiver<Report>,
    progress: Sender<Progress>,
}

/// Supervisor is the handle of one worker and the threads around it.
#[derive(Debug)]
pub struct Supervisor {
    reports: Sender<Report>,
    progress: Receiver<Progress>,
}

impl Supervisor {
    /// start leaves the transcript, the worker and the audio of `tap` to a thread of their own.
    pub fn start(
        settings: Settings,
        tap: Tap,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        Self::start_gated(settings, tap, Box::new(clock), Gates::open())
    }

    /// start_gated is `start` with the places where a test holds the supervisor back.
    pub(crate) fn start_gated(
        settings: Settings,
        tap: Tap,
        clock: Box<dyn Fn() -> Instant + Send + Sync>,
        gates: Gates,
    ) -> Self {
        let (reports, inbox) = mpsc::channel();
        let (announce, progress) = mpsc::channel();
        let channels = Channels {
            reports: reports.clone(),
            inbox,
            progress: announce,
        };
        thread::spawn(move || control(settings, tap, clock, channels, gates));
        Self { reports, progress }
    }

    /// cancel has the worker killed, unless it is already gone.
    pub fn cancel(&self, cancel: Cancel) {
        let _ = self.reports.send(Report::Cancel(cancel));
    }

    /// progress waits up to `wait` for the next announcement.
    pub fn progress(&self, wait: Duration) -> Option<Progress> {
        self.progress.recv_timeout(wait).ok()
    }
}

fn control(settings: Settings, tap: Tap, clock: Clock, channels: Channels, gates: Gates) {
    let Settings {
        program,
        arguments,
        partial,
        started_at,
        timeouts,
    } = settings;
    let Channels {
        reports,
        inbox,
        progress,
    } = channels;
    let Gates {
        written: after_write,
        reaped: before_reaped,
        end: before_end,
    } = gates;

    let epoch = clock();
    let mut transcript = match Transcript::create(&partial, started_at) {
        Ok(transcript) => transcript,
        Err(error) => {
            warn!(%error, "no live transcript for this recording");
            drop(tap);
            let _ = progress.send(Progress::Reaped);
            let outcome = Outcome::Incomplete(Reason::NotWritable);
            let _ = progress.send(Progress::Finished(outcome));
            return;
        }
    };
    let child = spawn(&program, arguments);
    let mut child = match child {
        Ok(child) => child,
        Err(error) => {
            warn!(%error, "the speech worker could not be started");
            drop(tap);
            let _ = progress.send(Progress::Reaped);
            let outcome = Outcome::Incomplete(Reason::WorkerNotStarted);
            conclude(&mut transcript, outcome);
            let _ = progress.send(Progress::Finished(outcome));
            return;
        }
    };
    let stdin = child.stdin.take().expect("the worker's stdin is piped");
    let stdout = child.stdout.take().expect("the worker's stdout is piped");

    let shared = Arc::new(Shared {
        ledger: Mutex::default(),
        rate: OnceLock::new(),
        abandoned: AtomicBool::new(false),
        writing_since: AtomicU64::new(IDLE),
        epoch,
        clock,
    });
    let feeder = thread::spawn({
        let shared = Arc::clone(&shared);
        let reports = reports.clone();
        move || {
            let fed = deliver(tap, stdin, timeouts.tick, &shared, &reports, after_write);
            let _ = reports.send(Report::Fed(fed));
        }
    });
    let (verdict, awaited) = mpsc::channel();
    let reader = thread::spawn({
        let shared = Arc::clone(&shared);
        move || {
            let heard = listen(stdout, &mut transcript, &shared, &reports);
            let _ = reports.send(Report::Heard(heard));
            let Ok(outcome) = awaited.recv() else { return };
            before_end();
            conclude(&mut transcript, outcome);
        }
    });

    let mut handshake = Handshake::Unsent;
    let mut closing: Option<Closing> = None;
    let mut cause = None;
    let mut fed = None;
    let mut heard = None;
    let status = loop {
        let report = inbox.recv_timeout(timeouts.tick);
        let now = (shared.clock)();
        match report {
            Ok(Report::HelloSent) => handshake = Handshake::Waiting(now),
            Ok(Report::Ready) => handshake = Handshake::Ready,
            Ok(Report::EndSent) => {
                closing.get_or_insert(Closing {
                    since: now,
                    cause: Some(Reason::NotFinished),
                });
            }
            Ok(Report::Fed(end)) => {
                closing.get_or_insert(Closing {
                    since: now,
                    cause: None,
                });
                fed = Some(end);
            }
            Ok(Report::Heard(end)) => {
                if let Heard::Broken(reason) = end {
                    cause.get_or_insert(reason);
                    abandon(&mut child, &shared);
                }
                heard = Some(end);
            }
            Ok(Report::Cancel(cancel)) => {
                cause.get_or_insert(match cancel {
                    Cancel::Superseded => Reason::Superseded,
                    Cancel::Shutdown => Reason::Shutdown,
                });
                abandon(&mut child, &shared);
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => {
                warn!(%error, "the speech worker cannot be waited for");
                abandon(&mut child, &shared);
                break child.wait().ok();
            }
        }
        if shared.abandoned.load(Ordering::SeqCst) {
            continue;
        }
        let overdue = if let Handshake::Waiting(since) = handshake
            && now.saturating_duration_since(since) >= timeouts.ready
        {
            Some(Some(Reason::NotReady))
        } else if let Some(Closing {
            since,
            cause: overrun,
        }) = closing
            && now.saturating_duration_since(since) >= timeouts.end
        {
            Some(overrun)
        } else if shared.stalled(now, timeouts.stall) {
            Some(Some(Reason::WorkerStalled))
        } else {
            None
        };
        if let Some(overrun) = overdue {
            cause = cause.or(overrun);
            abandon(&mut child, &shared);
        }
    };
    shared.abandoned.store(true, Ordering::SeqCst);
    before_reaped();
    let _ = progress.send(Progress::Reaped);

    let (fed, heard) = loop {
        if let (Some(fed), Some(heard)) = (fed, heard) {
            break (fed, heard);
        }
        match inbox.recv() {
            Ok(Report::Fed(end)) => fed = Some(end),
            Ok(Report::Heard(end)) => heard = Some(end),
            Ok(Report::HelloSent | Report::Ready | Report::EndSent | Report::Cancel(_)) => {}
            Err(RecvError) => return,
        }
    };
    let outcome = decide(cause, status, fed, heard);
    match outcome {
        Outcome::Complete => info!("live transcript complete"),
        Outcome::Incomplete(reason) => warn!(?reason, "live transcript incomplete"),
    }
    let _ = verdict.send(outcome);
    let _ = feeder.join();
    let _ = reader.join();
    let _ = progress.send(Progress::Finished(outcome));
}

fn spawn(program: &Path, arguments: Vec<OsString>) -> io::Result<Child> {
    spawn_alone(
        Command::new(NICE)
            .args(["-n", NICENESS])
            .arg(program)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    )
}

/// spawn_alone spawns while no other caller does, so that no child inherits a worker's pipes.
pub fn spawn_alone(command: &mut Command) -> io::Result<Child> {
    let _one_at_a_time = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    command.spawn()
}

fn abandon(child: &mut Child, shared: &Shared) {
    shared.abandoned.store(true, Ordering::SeqCst);
    if let Err(error) = child.kill() {
        warn!(%error, "the speech worker could not be killed");
    }
}

fn decide(cause: Option<Reason>, status: Option<ExitStatus>, fed: Fed, heard: Heard) -> Outcome {
    if let (Heard::Bye, Fed::Delivered) = (heard, fed)
        && status.is_some_and(|status| status.success())
    {
        return Outcome::Complete;
    }
    if let Some(reason) = cause {
        return Outcome::Incomplete(reason);
    }
    match status.and_then(|status| status.code()) {
        Some(NOT_INVOKED | NOT_FOUND) => return Outcome::Incomplete(Reason::WorkerNotStarted),
        Some(NO_MODEL) => return Outcome::Incomplete(Reason::NoModel),
        Some(_) | None => {}
    }
    match (heard, fed) {
        (Heard::Broken(reason), Fed::Delivered | Fed::Short(_))
        | (Heard::Bye | Heard::Silent, Fed::Short(reason)) => Outcome::Incomplete(reason),
        (Heard::Bye | Heard::Silent, Fed::Delivered) => Outcome::Incomplete(Reason::WorkerExited),
    }
}

fn deliver(
    tap: Tap,
    mut stdin: ChildStdin,
    tick: Duration,
    shared: &Shared,
    reports: &Sender<Report>,
    mut after_write: Box<dyn FnMut() + Send>,
) -> Fed {
    let mut feed = Feed::default();
    let mut audio = Audio::Absent;
    loop {
        if shared.abandoned.load(Ordering::SeqCst) {
            return Fed::Short(Reason::WorkerExited);
        }
        let (records, last) = match tap.take(tick) {
            Taken::Idle => continue,
            Taken::Block(block) => {
                shared.rate.get_or_init(|| block.rate);
                audio = Audio::Sent;
                (feed.block(&block), None)
            }
            Taken::Ended(None) => return Fed::Short(Reason::RecordingFailed),
            Taken::Ended(Some(ending)) => (feed.finish(ending), Some(delivery(ending, audio))),
        };
        let records = match records {
            Ok(records) => records,
            Err(error) => {
                warn!(%error, "the speech worker cannot be fed");
                return Fed::Short(Reason::RecordingFailed);
            }
        };
        for record in records {
            if let Err(reason) = send(record, &mut stdin, shared, reports) {
                return Fed::Short(reason);
            }
            after_write();
        }
        if let Some(fed) = last {
            return fed;
        }
    }
}

fn delivery(ending: Ending, audio: Audio) -> Fed {
    match ending {
        Ending::Failed { position: _ } => Fed::Short(Reason::RecordingFailed),
        Ending::Unsupported => Fed::Short(Reason::UnsupportedRate),
        Ending::Whole { position } => match audio {
            Audio::Sent => Fed::Delivered,
            Audio::Absent if position == 0 => Fed::Short(Reason::NoAudio),
            Audio::Absent => Fed::Short(Reason::AudioLost),
        },
    }
}

fn send(
    record: Outgoing,
    stdin: &mut ChildStdin,
    shared: &Shared,
    reports: &Sender<Report>,
) -> Result<(), Reason> {
    let Outgoing { entry, bytes } = record;
    let entered = shared.ledger().enter(entry);
    if let Err(error) = entered {
        warn!(%error, "the speech worker does not answer");
        return Err(Reason::ProtocolBroken);
    }
    match entry {
        Entry::Hello => {
            let _ = reports.send(Report::HelloSent);
        }
        Entry::End { position: _ } => {
            let _ = reports.send(Report::EndSent);
        }
        Entry::Pcm { end: _ } | Entry::Gap { start: _, end: _ } => {}
    }
    shared.writing_since.store(shared.stamp(), Ordering::SeqCst);
    let written = stdin.write_all(&bytes);
    shared.writing_since.store(IDLE, Ordering::SeqCst);
    if let Err(error) = written {
        warn!(%error, "the speech worker stopped taking audio");
        return Err(Reason::WorkerExited);
    }
    Ok(())
}

fn listen(
    mut stdout: ChildStdout,
    transcript: &mut Transcript,
    shared: &Shared,
    reports: &Sender<Report>,
) -> Heard {
    let mut lines = Lines::default();
    let mut monitor = Monitor::default();
    let mut heard = Heard::Silent;
    let mut buffer = [0; READ_LEN];
    loop {
        let count = match stdout.read(&mut buffer) {
            Ok(0) => {
                if let Heard::Bye = heard
                    && let Err(error) = lines.finish()
                {
                    warn!(%error, "the speech worker broke the protocol");
                    return Heard::Broken(Reason::ProtocolBroken);
                }
                return heard;
            }
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => {
                warn!(%error, "the speech worker cannot be read");
                return heard;
            }
        };
        let mut rest = &buffer[..count];
        while !rest.is_empty() {
            let (consumed, line) = match lines.feed(rest) {
                Ok(fed) => fed,
                Err(error) => {
                    warn!(%error, "the speech worker broke the protocol");
                    return Heard::Broken(Reason::ProtocolBroken);
                }
            };
            rest = &rest[consumed..];
            let Some(line) = line else { continue };
            let checked = monitor.line(line, &mut shared.ledger());
            let event = match checked {
                Ok(event) => event,
                Err(violation) => {
                    warn!(%violation, "the speech worker broke the protocol");
                    return Heard::Broken(Reason::ProtocolBroken);
                }
            };
            match &event {
                Event::Ready { engine: _ } => {
                    let _ = reports.send(Report::Ready);
                }
                Event::Bye => heard = Heard::Bye,
                Event::Phrase {
                    lane: _,
                    id: _,
                    start: _,
                    end: _,
                    text: _,
                }
                | Event::Gap { start: _, end: _ } => {}
            }
            let rate = *shared
                .rate
                .get()
                .expect("the rate is set before hello is entered");
            let Some(line) = TranscriptLine::heard(event, rate) else {
                continue;
            };
            let Err(error) = transcript.write(&line) else {
                continue;
            };
            warn!(%error, "the live transcript stops here");
            let reason = match error {
                TranscriptError::TooLarge(_) => Reason::TooLarge,
                TranscriptError::NotAPartial(_)
                | TranscriptError::Create(_)
                | TranscriptError::Encode(_)
                | TranscriptError::Write(_) => Reason::NotWritable,
            };
            return Heard::Broken(reason);
        }
    }
}

fn conclude(transcript: &mut Transcript, outcome: Outcome) {
    if let Err(error) = transcript.write(&TranscriptLine::End(outcome)) {
        warn!(%error, "the live transcript has no end line");
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::os::unix::process::ExitStatusExt;

    use speech_protocol::{Hello, Lanes, PROTOCOL, Record, Records};

    use super::*;
    use crate::ledger::GAPS_MAX;
    use crate::tee::{Block, Offer, TEE_SLOTS, Tee, tee};

    pub(crate) const WAIT: Duration = Duration::from_secs(10);
    const NEVER: Duration = Duration::from_secs(1_000_000);
    const FRAMES: u32 = 240;
    const STARTED_AT: &str = "2026-12-10T14:32:05+01:00";

    const READY: &str = r#"{"kind":"ready","protocol":1,"engine":"fake"}"#;
    pub(crate) const ANSWERS: [&str; 7] = [
        READY,
        r#"{"kind":"phrase","lane":0,"id":0,"start":0,"end":240,"text":"one"}"#,
        r#"{"kind":"phrase","lane":1,"id":1,"start":0,"end":240,"text":"two"}"#,
        r#"{"kind":"gap","start":240,"end":480}"#,
        r#"{"kind":"phrase","lane":0,"id":2,"start":480,"end":720,"text":"three"}"#,
        r#"{"kind":"gap","start":720,"end":960}"#,
        r#"{"kind":"bye","position":960}"#,
    ];

    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("speech-super-{}-{name}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn partial(&self) -> PathBuf {
            self.0.join("meeting.aac.partial")
        }

        pub(crate) fn transcript(&self) -> PathBuf {
            self.0.join("meeting.live.jsonl")
        }

        pub(crate) fn pid(&self) -> PathBuf {
            self.0.join("pid")
        }

        fn capture(&self) -> PathBuf {
            self.0.join("capture")
        }

        pub(crate) fn lines(&self) -> Vec<String> {
            let text = fs::read_to_string(self.transcript()).unwrap();
            text.lines().map(str::to_owned).collect()
        }

        pub(crate) fn fake(&self, script: &str, timeouts: Timeouts) -> Settings {
            Settings {
                program: PathBuf::from("/bin/sh"),
                arguments: vec![
                    "-c".into(),
                    format!("echo $$ > \"$1\"; {script}").into(),
                    "sh".into(),
                    self.pid().into(),
                    self.capture().into(),
                ],
                partial: self.partial(),
                started_at: STARTED_AT.to_owned(),
                timeouts,
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Running<'a> {
        supervisor: Supervisor,
        dir: &'a TempDir,
    }

    impl Running<'_> {
        fn finished(&self) -> Outcome {
            assert_eq!(self.supervisor.progress(WAIT), Some(Progress::Reaped));
            self.concluded()
        }

        fn concluded(&self) -> Outcome {
            let Some(Progress::Finished(outcome)) = self.supervisor.progress(WAIT) else {
                panic!("the supervisor did not finish");
            };
            if let Ok(pid) = fs::read_to_string(self.dir.pid())
                && !pid.trim().is_empty()
            {
                assert!(!alive(pid.trim()), "the worker {pid} is still there");
            }
            outcome
        }
    }

    impl Drop for Running<'_> {
        fn drop(&mut self) {
            if thread::panicking() {
                self.supervisor.cancel(Cancel::Shutdown);
                self.supervisor.progress(WAIT);
            }
        }
    }

    pub(crate) fn alive(pid: &str) -> bool {
        let status = Command::new("/bin/ps")
            .args(["-p", pid])
            .stdout(Stdio::null())
            .status()
            .unwrap();
        status.success()
    }

    fn start<'a>(
        dir: &'a TempDir,
        settings: Settings,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> (Running<'a>, Tee) {
        let (tee, tap) = tee(TEE_SLOTS);
        let supervisor = Supervisor::start(settings, tap, clock);
        (Running { supervisor, dir }, tee)
    }

    fn quick<'a>(dir: &'a TempDir, script: &str) -> (Running<'a>, Tee) {
        start(dir, dir.fake(script, Timeouts::default()), Instant::now)
    }

    fn stepping() -> impl Fn() -> Instant + Send + Sync + 'static {
        let base = Instant::now();
        let steps = AtomicU64::new(0);
        move || base + Duration::from_secs(steps.fetch_add(1, Ordering::SeqCst))
    }

    fn patient() -> Timeouts {
        Timeouts {
            ready: NEVER,
            end: NEVER,
            stall: NEVER,
            ..Timeouts::default()
        }
    }

    pub(crate) fn block(position: u64, frames: u32) -> Block {
        Block {
            rate: Rate::new(24_000).unwrap(),
            position,
            frames,
            samples: vec![0.25; frames as usize * 2],
        }
    }

    fn offer(tee: &Tee, position: u64) {
        assert_eq!(tee.offer(block(position, FRAMES)), Offer::Queued);
    }

    pub(crate) fn meeting(tee: Tee, ending: Ending) {
        offer(&tee, 0);
        offer(&tee, 480);
        tee.close(ending);
    }

    pub(crate) fn answering(lines: &[&str]) -> String {
        let mut script = "cat > /dev/null; printf '%s\\n'".to_owned();
        for line in lines {
            script.push_str(&format!(" '{line}'"));
        }
        script
    }

    pub(crate) fn end_line(outcome: Outcome) -> String {
        serde_json::to_string(&TranscriptLine::End(outcome)).unwrap()
    }

    fn assert_ends(dir: &TempDir, running: &Running<'_>, reason: Reason) {
        let outcome = Outcome::Incomplete(reason);
        assert_eq!(running.finished(), outcome);
        assert_eq!(dir.lines().last(), Some(&end_line(outcome)));
    }

    fn decoded(path: &Path) -> Vec<Record> {
        let bytes = fs::read(path).unwrap();
        let mut records = Records::default();
        let mut found = Vec::new();
        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            let (consumed, record) = records.feed(rest).unwrap();
            rest = &rest[consumed..];
            found.extend(record);
        }
        records.finish().unwrap();
        found
    }

    #[test]
    fn the_worker_is_sent_hello_the_audio_the_gap_and_the_end() {
        let dir = TempDir::new("sent");
        let (running, tee) = quick(&dir, "exec cat > \"$2\"");
        meeting(tee, Ending::Whole { position: 720 });

        assert_eq!(
            running.finished(),
            Outcome::Incomplete(Reason::WorkerExited)
        );
        let pcm = |position| Record::Pcm {
            position,
            frames: FRAMES,
            samples: vec![0.25; FRAMES as usize * 2],
        };
        assert_eq!(
            decoded(&dir.capture()),
            [
                Record::Hello(Hello {
                    protocol: PROTOCOL,
                    rate: Rate::new(24_000).unwrap(),
                    lanes: Lanes::new(2).unwrap(),
                }),
                pcm(0),
                Record::Gap {
                    position: 240,
                    frames: 240
                },
                pcm(480),
                Record::End { position: 720 },
            ]
        );
    }

    #[test]
    fn a_worker_that_answers_what_it_was_sent_gives_a_complete_transcript() {
        let dir = TempDir::new("complete");
        let (running, tee) = quick(&dir, &answering(&ANSWERS));
        meeting(tee, Ending::Whole { position: 960 });

        assert_eq!(running.finished(), Outcome::Complete);
        assert_eq!(
            dir.lines()[1..],
            [
                r#"{"kind":"ready","engine":"fake","rate":24000}"#.to_owned(),
                r#"{"kind":"phrase","lane":"microphone","id":0,"start_ms":0,"end_ms":10,"text":"one"}"#.to_owned(),
                r#"{"kind":"phrase","lane":"system","id":1,"start_ms":0,"end_ms":10,"text":"two"}"#.to_owned(),
                r#"{"kind":"gap","start_ms":10,"end_ms":20}"#.to_owned(),
                r#"{"kind":"phrase","lane":"microphone","id":2,"start_ms":20,"end_ms":30,"text":"three"}"#.to_owned(),
                r#"{"kind":"gap","start_ms":30,"end_ms":40}"#.to_owned(),
                end_line(Outcome::Complete),
            ]
        );
    }

    #[test]
    fn a_worker_that_exits_at_once_ends_the_transcript() {
        let dir = TempDir::new("exits");
        let (running, tee) = quick(&dir, "exit 0");

        assert_ends(&dir, &running, Reason::WorkerExited);
        assert_eq!(tee.offer(block(0, FRAMES)), Offer::Gone);
    }

    #[test]
    fn a_worker_that_exits_without_a_model_names_it() {
        let dir = TempDir::new("no-model");
        let (running, _tee) = quick(&dir, "exit 5");

        assert_ends(&dir, &running, Reason::NoModel);
    }

    #[test]
    fn a_missing_model_is_not_hidden_by_what_the_pipes_saw() {
        let decided = |cause: Option<Reason>, fed: Fed| {
            decide(
                cause,
                Some(ExitStatus::from_raw(5 << 8)),
                fed,
                Heard::Silent,
            )
        };
        let no_model = Outcome::Incomplete(Reason::NoModel);

        assert_eq!(decided(None, Fed::Short(Reason::WorkerExited)), no_model);
        assert_eq!(decided(None, Fed::Delivered), no_model);
        for cause in [Reason::Shutdown, Reason::Superseded] {
            assert_eq!(
                decided(Some(cause), Fed::Delivered),
                Outcome::Incomplete(cause)
            );
        }
    }

    #[test]
    fn a_line_that_is_not_json_breaks_the_protocol() {
        let dir = TempDir::new("garbage");
        let (running, tee) = quick(&dir, "head -c 24 > /dev/null; echo nope; exec sleep 600");
        offer(&tee, 0);

        assert_ends(&dir, &running, Reason::ProtocolBroken);
    }

    #[test]
    fn output_without_a_newline_breaks_the_protocol() {
        let dir = TempDir::new("endless");
        let script = "head -c 24 > /dev/null; head -c 20000 /dev/zero | tr '\\0' x; exec sleep 600";
        let (running, tee) = quick(&dir, script);
        offer(&tee, 0);

        assert_ends(&dir, &running, Reason::ProtocolBroken);
    }

    #[test]
    fn a_phrase_past_what_was_sent_breaks_the_protocol() {
        let dir = TempDir::new("past");
        let phrase = r#"{"kind":"phrase","lane":0,"id":0,"start":0,"end":99999,"text":"x"}"#;
        let (running, tee) = quick(&dir, &answering(&[READY, phrase]));
        meeting(tee, Ending::Whole { position: 720 });

        assert_ends(&dir, &running, Reason::ProtocolBroken);
    }

    #[test]
    fn a_worker_that_never_reads_is_stalled() {
        let dir = TempDir::new("stalled");
        let timeouts = Timeouts {
            stall: Duration::from_secs(10),
            ..patient()
        };
        let (running, tee) = start(&dir, dir.fake("exec sleep 600", timeouts), stepping());
        for index in 0..8 {
            assert_eq!(tee.offer(block(index * 4096, 4096)), Offer::Queued);
        }

        assert_ends(&dir, &running, Reason::WorkerStalled);
    }

    #[test]
    fn a_worker_that_never_answers_hello_is_not_ready_in_time() {
        let dir = TempDir::new("unready");
        let timeouts = Timeouts {
            ready: Duration::from_secs(30),
            ..patient()
        };
        let settings = dir.fake("exec cat > /dev/null", timeouts);
        let (running, tee) = start(&dir, settings, stepping());
        offer(&tee, 0);

        assert_ends(&dir, &running, Reason::NotReady);
    }

    #[test]
    fn a_worker_that_never_exits_after_bye_is_not_finished_in_time() {
        let dir = TempDir::new("lingers");
        let timeouts = Timeouts {
            end: Duration::from_secs(60),
            ..patient()
        };
        let bye = r#"{"kind":"bye","position":240}"#;
        let script = format!("{}; exec sleep 600", answering(&[READY, bye]));
        let (running, tee) = start(&dir, dir.fake(&script, timeouts), stepping());
        offer(&tee, 0);
        tee.close(Ending::Whole { position: 240 });

        assert_ends(&dir, &running, Reason::NotFinished);
    }

    #[test]
    fn a_violation_during_the_meeting_closes_the_feed() {
        let dir = TempDir::new("violation");
        let (running, tee) = quick(&dir, "head -c 24 > /dev/null; echo nope; exec sleep 600");
        offer(&tee, 0);

        assert_eq!(
            running.finished(),
            Outcome::Incomplete(Reason::ProtocolBroken)
        );
        assert_eq!(tee.offer(block(240, FRAMES)), Offer::Gone);
    }

    #[test]
    fn a_failed_recording_is_incomplete_even_with_a_bye() {
        let dir = TempDir::new("failed");
        let (running, tee) = quick(&dir, &answering(&ANSWERS));
        meeting(tee, Ending::Failed { position: 960 });

        assert_ends(&dir, &running, Reason::RecordingFailed);
        assert_eq!(dir.lines().len(), 8);
    }

    #[test]
    fn a_writer_that_died_gives_recording_failed() {
        let dir = TempDir::new("died");
        let (running, tee) = quick(&dir, "exec cat > /dev/null");
        offer(&tee, 0);
        drop(tee);

        assert_ends(&dir, &running, Reason::RecordingFailed);
    }

    #[test]
    fn an_unsupported_rate_is_named() {
        let dir = TempDir::new("unsupported");
        let (running, tee) = quick(&dir, "exec cat > /dev/null");
        tee.close(Ending::Unsupported);

        assert_ends(&dir, &running, Reason::UnsupportedRate);
    }

    #[test]
    fn a_recording_with_no_frames_has_no_audio() {
        let dir = TempDir::new("silent");
        let (running, tee) = quick(&dir, "cat > /dev/null; exit 3");
        tee.close(Ending::Whole { position: 0 });

        assert_ends(&dir, &running, Reason::NoAudio);
    }

    #[test]
    fn frames_that_never_reached_the_feed_are_lost_audio() {
        let dir = TempDir::new("lost");
        let (running, tee) = quick(&dir, "cat > /dev/null; exit 3");
        tee.close(Ending::Whole { position: 5 });

        assert_ends(&dir, &running, Reason::AudioLost);
    }

    #[test]
    fn a_cancelled_supervisor_names_the_cause() {
        for (cancel, reason) in [
            (Cancel::Superseded, Reason::Superseded),
            (Cancel::Shutdown, Reason::Shutdown),
        ] {
            let dir = TempDir::new(&format!("cancel-{cancel:?}"));
            let (running, _tee) = quick(&dir, "exec sleep 600");
            running.supervisor.cancel(cancel);

            assert_ends(&dir, &running, reason);
        }
    }

    #[test]
    fn a_worker_that_does_not_exist_is_not_started() {
        let dir = TempDir::new("missing");
        let settings = Settings {
            program: dir.0.join("mimi-speech"),
            ..dir.fake("", Timeouts::default())
        };
        let (running, tee) = start(&dir, settings, Instant::now);

        assert_ends(&dir, &running, Reason::WorkerNotStarted);
        assert_eq!(tee.offer(block(0, FRAMES)), Offer::Gone);
        assert_eq!(dir.lines().len(), 2);
        assert!(dir.lines()[0].starts_with(r#"{"kind":"start""#));
    }

    #[test]
    fn a_taken_transcript_name_starts_no_worker() {
        let dir = TempDir::new("taken");
        fs::write(dir.transcript(), "somebody else's").unwrap();
        let (running, tee) = quick(&dir, "exec sleep 600");

        assert_eq!(running.finished(), Outcome::Incomplete(Reason::NotWritable));
        assert_eq!(tee.offer(block(0, FRAMES)), Offer::Gone);
        assert!(!dir.pid().exists());
        assert_eq!(
            fs::read_to_string(dir.transcript()).unwrap(),
            "somebody else's"
        );
    }

    #[derive(Clone)]
    struct Dial {
        base: Instant,
        seconds: Arc<AtomicU64>,
        reads: Arc<AtomicU64>,
    }

    impl Dial {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                seconds: Arc::default(),
                reads: Arc::default(),
            }
        }

        fn clock(&self) -> impl Fn() -> Instant + Send + Sync + 'static {
            let dial = self.clone();
            move || {
                dial.reads.fetch_add(1, Ordering::SeqCst);
                dial.base + Duration::from_secs(dial.seconds.load(Ordering::SeqCst))
            }
        }

        fn advance(&self, seconds: u64) {
            self.seconds.fetch_add(seconds, Ordering::SeqCst);
            let seen = self.reads.load(Ordering::SeqCst) + 3;
            until(|| self.reads.load(Ordering::SeqCst) >= seen);
        }
    }

    fn until(met: impl Fn() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !met() {
            assert!(Instant::now() < deadline, "the condition was not met");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn says_ready(transcript: &Path) -> bool {
        fs::read_to_string(transcript)
            .unwrap_or_default()
            .contains(r#""kind":"ready""#)
    }

    #[test]
    fn a_worker_that_answered_ready_is_not_held_to_the_ready_timeout() {
        let dir = TempDir::new("in-time");
        let timeouts = Timeouts {
            ready: Duration::from_secs(30),
            ..patient()
        };
        let script = format!("head -c 24 > /dev/null; echo '{READY}'; exec cat > /dev/null");
        let dial = Dial::new();
        let (running, tee) = start(&dir, dir.fake(&script, timeouts), dial.clock());
        offer(&tee, 0);
        until(|| says_ready(&dir.transcript()));
        dial.advance(100);
        tee.close(Ending::Whole { position: 240 });

        assert_ends(&dir, &running, Reason::WorkerExited);
    }

    #[test]
    fn a_worker_that_ignores_a_feed_that_stopped_is_not_waited_for_forever() {
        let dir = TempDir::new("ignores");
        let timeouts = Timeouts {
            end: Duration::from_secs(60),
            ..patient()
        };
        let (running, tee) = start(&dir, dir.fake("exec sleep 600", timeouts), stepping());
        drop(tee);

        assert_ends(&dir, &running, Reason::RecordingFailed);
    }

    #[test]
    fn a_record_is_in_the_ledger_before_the_worker_can_answer_it() {
        let dir = TempDir::new("entered");
        let script = format!("head -c 1 > /dev/null; echo '{READY}'; exec cat > /dev/null");
        let transcript = dir.transcript();
        let gates = Gates {
            written: Box::new(move || {
                let deadline = Instant::now() + WAIT / 2;
                while !says_ready(&transcript) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
            }),
            ..Gates::open()
        };
        let (tee, tap) = tee(TEE_SLOTS);
        let supervisor = Supervisor::start_gated(
            dir.fake(&script, patient()),
            tap,
            Box::new(Instant::now),
            gates,
        );
        let running = Running {
            supervisor,
            dir: &dir,
        };
        offer(&tee, 0);
        tee.close(Ending::Whole { position: 240 });

        assert_ends(&dir, &running, Reason::WorkerExited);
    }

    #[test]
    fn a_write_that_returned_is_not_a_stall() {
        let dir = TempDir::new("returned");
        let timeouts = Timeouts {
            stall: Duration::from_secs(10),
            ..patient()
        };
        let (written, writes) = mpsc::channel();
        let gates = Gates {
            written: Box::new(move || {
                let _ = written.send(());
            }),
            ..Gates::open()
        };
        let dial = Dial::new();
        let (tee, tap) = tee(TEE_SLOTS);
        let supervisor = Supervisor::start_gated(
            dir.fake("exec cat > /dev/null", timeouts),
            tap,
            Box::new(dial.clock()),
            gates,
        );
        let running = Running {
            supervisor,
            dir: &dir,
        };
        offer(&tee, 0);
        writes.recv_timeout(WAIT).unwrap();
        writes.recv_timeout(WAIT).unwrap();
        dial.advance(100);
        tee.close(Ending::Whole { position: 240 });

        assert_ends(&dir, &running, Reason::WorkerExited);
    }

    #[test]
    fn a_worker_that_leaves_every_gap_unanswered_breaks_the_protocol() {
        let dir = TempDir::new("gaps");
        let (running, tee) = start(
            &dir,
            dir.fake("exec cat > /dev/null", patient()),
            Instant::now,
        );
        for index in 0..=GAPS_MAX as u64 + 1 {
            until(|| match tee.offer(block(index * 2, 1)) {
                Offer::Queued | Offer::Gone => true,
                Offer::Dropped {
                    position: _,
                    frames: _,
                } => false,
            });
        }

        assert_ends(&dir, &running, Reason::ProtocolBroken);
    }

    #[test]
    fn a_worker_that_floods_the_transcript_is_stopped() {
        let dir = TempDir::new("flood");
        let flood = r#"awk 'BEGIN { text = sprintf("%16000s", ""); for (i = 0; i < 4500; i++) printf "{\"kind\":\"phrase\",\"lane\":0,\"id\":%d,\"start\":%d,\"end\":%d,\"text\":\"%s\"}\n", i, i, i + 1, text }'"#;
        let script = format!("cat > /dev/null; echo '{READY}'; {flood}; exec sleep 600");
        let (running, tee) = quick(&dir, &script);
        assert_eq!(tee.offer(block(0, 8192)), Offer::Queued);
        tee.close(Ending::Whole { position: 8192 });

        assert_ends(&dir, &running, Reason::TooLarge);
    }

    #[test]
    fn a_bye_followed_by_a_cut_line_breaks_the_protocol() {
        let dir = TempDir::new("cut");
        let bye = r#"{"kind":"bye","position":240}"#;
        let script = format!("{}; printf cut", answering(&[READY, bye]));
        let (running, tee) = quick(&dir, &script);
        offer(&tee, 0);
        tee.close(Ending::Whole { position: 240 });

        assert_ends(&dir, &running, Reason::ProtocolBroken);
    }

    #[test]
    fn a_bye_followed_by_a_failed_exit_is_not_complete() {
        let dir = TempDir::new("bye-failed");
        let script = format!("{}; exit 3", answering(&ANSWERS));
        let (running, tee) = quick(&dir, &script);
        meeting(tee, Ending::Whole { position: 960 });

        assert_ends(&dir, &running, Reason::WorkerExited);
    }

    #[test]
    fn a_worker_that_cannot_be_executed_is_not_started() {
        let dir = TempDir::new("not-executable");
        let program = dir.0.join("mimi-speech");
        fs::write(&program, "").unwrap();
        let settings = Settings {
            program,
            ..dir.fake("", Timeouts::default())
        };
        let (running, tee) = start(&dir, settings, Instant::now);
        offer(&tee, 0);

        assert_ends(&dir, &running, Reason::WorkerNotStarted);
    }

    #[test]
    fn a_cancel_that_came_after_a_clean_end_changes_nothing() {
        let decided = |status: i32| {
            decide(
                Some(Reason::Superseded),
                Some(ExitStatus::from_raw(status)),
                Fed::Delivered,
                Heard::Bye,
            )
        };

        assert_eq!(decided(0), Outcome::Complete);
        assert_eq!(decided(9), Outcome::Incomplete(Reason::Superseded));
    }

    #[test]
    fn the_reap_is_announced_before_the_end_line_is_written() {
        let dir = TempDir::new("gate");
        let (release, gate) = mpsc::channel::<()>();
        let (tee, tap) = tee(TEE_SLOTS);
        let gates = Gates {
            end: Box::new(move || {
                let _ = gate.recv_timeout(WAIT);
            }),
            ..Gates::open()
        };
        let supervisor = Supervisor::start_gated(
            dir.fake(&answering(&ANSWERS), Timeouts::default()),
            tap,
            Box::new(Instant::now),
            gates,
        );
        let running = Running {
            supervisor,
            dir: &dir,
        };
        meeting(tee, Ending::Whole { position: 960 });

        assert_eq!(running.supervisor.progress(WAIT), Some(Progress::Reaped));
        assert_eq!(running.supervisor.progress(Duration::ZERO), None);
        assert!(!dir.lines().contains(&end_line(Outcome::Complete)));
        drop(release);
        assert_eq!(running.concluded(), Outcome::Complete);
    }
}
