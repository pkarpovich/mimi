mod decide;

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, SecondsFormat};
use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::flag;
use speech_host::Tee;
use tracing::{error, info, warn};

use crate::activity::{ActivityEvent, BundleId, Devices};
use crate::capture::{
    self, Capture, CaptureError, DEFAULT_FRAMES_PER_BLOCK, DEFAULT_SLOTS, Flow, Rebuilds, Verdict,
};
use crate::config::BundlePrefix;
use crate::sink::{self, CompletionHook, Lease, Locks, Origin, Recording, Sink, StartRecord};
use crate::tracks::{TrackSession, Tracking};
use crate::writer::{self, CHANNELS, Finished, Writer, WriterSettings, Written};

const IDLE_TICK: Duration = Duration::from_millis(200);

/// RECOVERY is how often the run loop retries capture it wanted but does not have.
pub const RECOVERY: Duration = Duration::from_secs(2);

pub use decide::{Decider, SessionCommand, SessionStart};

/// Transcripts is where a session gets the writer's end of its live transcript.
pub trait Transcripts {
    /// begin starts the transcript of the recording at `partial` without blocking, if it gets one.
    fn begin(&mut self, partial: &Path, started_at: &str) -> Option<Tee>;
}

impl<T: Transcripts> Transcripts for Option<T> {
    fn begin(&mut self, partial: &Path, started_at: &str) -> Option<Tee> {
        let transcripts = self.as_mut()?;
        transcripts.begin(partial, started_at)
    }
}

/// Settings is what the run loop needs from configuration to record a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub output_dir: PathBuf,
    pub prefixes: Vec<BundlePrefix>,
    pub sample_rate: u32,
    pub bit_rate: u32,
    pub grace: Duration,
    pub completion_hook: CompletionHook,
}

/// Shutdown is what the signal handlers and the executable watch raise; the run loop reads it
/// between events. A signal stops at once; a retirement waits for the session in progress.
#[derive(Debug, Clone, Default)]
pub struct Shutdown {
    now: Arc<AtomicBool>,
    after_session: Arc<AtomicBool>,
}

impl Shutdown {
    pub fn new() -> Self {
        Self::default()
    }

    /// install asks SIGINT and SIGTERM to raise this flag instead of ending the process.
    pub fn install(&self) -> Result<(), io::Error> {
        let Self {
            now,
            after_session: _,
        } = self;
        flag::register(SIGINT, Arc::clone(now))?;
        flag::register(SIGTERM, Arc::clone(now))?;
        Ok(())
    }

    pub fn requested(&self) -> bool {
        let Self {
            now,
            after_session: _,
        } = self;
        now.load(Ordering::Relaxed)
    }

    /// retire asks the run loop to stop as soon as no session is open, so a recording in
    /// progress is finished rather than cut.
    pub fn retire(&self) {
        let Self {
            now: _,
            after_session,
        } = self;
        after_session.store(true, Ordering::Relaxed);
    }

    pub fn retiring(&self) -> bool {
        let Self {
            now: _,
            after_session,
        } = self;
        after_session.load(Ordering::Relaxed)
    }

    /// request raises the flag SIGINT and SIGTERM raise, so whatever watches it stops now.
    pub fn request(&self) {
        let Self {
            now,
            after_session: _,
        } = self;
        now.store(true, Ordering::Relaxed);
    }
}

struct Session {
    partial: PathBuf,
    lease: Lease,
    started_at: DateTime<Local>,
    bundle_id: BundleId,
    label: String,
    writer: Writer,
}

struct Output {
    dir: PathBuf,
    sample_rate: u32,
    bit_rate: u32,
    completion_hook: CompletionHook,
    locks: Locks,
}

enum Recovery {
    None,
    Start(SessionStart),
    Rebuild,
}

/// Alongside is what a session starts beside its recording: participant tracks and a transcript.
pub struct Alongside<'a, K, T> {
    pub tracks: &'a K,
    pub transcripts: &'a mut T,
}

/// run drives sessions until the events end or a shutdown is requested.
pub fn run<K: Tracking, T: Transcripts>(
    settings: Settings,
    devices: Devices,
    capture: &mut impl Capture,
    sink: &impl Sink,
    alongside: Alongside<'_, K, T>,
    events: Receiver<ActivityEvent>,
    shutdown: &Shutdown,
) {
    let Alongside {
        tracks,
        transcripts,
    } = alongside;
    let Settings {
        output_dir,
        prefixes,
        sample_rate,
        bit_rate,
        grace,
        completion_hook,
    } = settings;
    let mut output = Output {
        dir: output_dir,
        sample_rate,
        bit_rate,
        completion_hook,
        locks: Locks::Assumed,
    };
    let mut decider = Decider::new(prefixes, grace);
    let mut devices = devices;
    let mut session = None;
    let mut recovery = Recovery::None;
    let mut recover_at = Instant::now() + RECOVERY;

    while !shutdown.requested() {
        if shutdown.retiring() && session.is_none() {
            info!("retiring with no session open");
            break;
        }
        let event = match events.recv_timeout(IDLE_TICK) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => ActivityEvent::Tick,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let now = Instant::now();

        for command in decider.observe(&event, now) {
            match command {
                SessionCommand::Start(start) => {
                    session = start_session(
                        capture,
                        tracks,
                        &devices,
                        &mut output,
                        transcripts,
                        start.clone(),
                    );
                    recovery = match &session {
                        Some(_) => Recovery::None,
                        None => Recovery::Start(start),
                    };
                }
                SessionCommand::Stop => {
                    recovery = Recovery::None;
                    finish_session(capture, sink, tracks, &output, session.take());
                }
            }
        }

        match event {
            ActivityEvent::InputTaken(_) | ActivityEvent::InputReleased(_) => {}
            ActivityEvent::WindowOpened { provider: _ } | ActivityEvent::WindowClosed => {}
            ActivityEvent::Tick => {}
            ActivityEvent::DevicesChanged(sampled) => {
                devices = sampled;
                match &session {
                    None => {}
                    Some(_) => {
                        recovery = match devices_changed(capture, &devices) {
                            Ok(()) => Recovery::None,
                            Err(_) => Recovery::Rebuild,
                        };
                    }
                }
            }
        }

        if session.is_some()
            && let Some(rate) = capture.refresh()
        {
            info!("capture now delivers at {rate} Hz on the same devices");
        }

        if now >= recover_at {
            recover_at = now + RECOVERY;
            recover(
                capture,
                tracks,
                &devices,
                &mut output,
                transcripts,
                &mut session,
                &mut recovery,
            );
        }
    }

    finish_session(capture, sink, tracks, &output, session.take());
}

fn start_session(
    capture: &mut impl Capture,
    tracks: &impl Tracking,
    devices: &Devices,
    output: &mut Output,
    transcripts: &mut impl Transcripts,
    start: SessionStart,
) -> Option<Session> {
    let SessionStart { bundle_id, label } = start;
    let Output {
        dir,
        sample_rate,
        bit_rate,
        completion_hook,
        locks,
    } = output;
    let created = fs::DirBuilder::new()
        .recursive(true)
        .mode(sink::RECORDINGS_DIR_MODE)
        .create(&dir);
    if let Err(failure) = created {
        error!("{} is not usable: {failure}", dir.display());
        return None;
    }

    let started_at = Local::now();
    let record = StartRecord {
        started_at: started_at.to_rfc3339_opts(SecondsFormat::Secs, false),
        bundle_id: bundle_id.clone(),
        label: label.clone(),
        sample_rate: *sample_rate,
        channels: CHANNELS,
        hook: *completion_hook,
    };
    let stem = sink::file_stem(started_at, &label);
    let (partial, lease) = match sink::reserve(dir, stem, &record, locks, sink::open_leased) {
        Ok(reserved) => reserved,
        Err(failure) => {
            error!(
                "no recording file could be created in {}: {failure}",
                dir.display()
            );
            return None;
        }
    };

    let (producer, consumer) = capture::ring(DEFAULT_SLOTS, DEFAULT_FRAMES_PER_BLOCK);
    if let Err(failure) = capture.start(devices, producer) {
        error!("capture did not start: {failure}");
        let _ = fs::remove_file(&partial);
        lease.discard();
        return None;
    }
    let tee = transcripts.begin(&partial, &record.started_at);
    let writer = writer::spawn(
        WriterSettings {
            path: partial.clone(),
            sample_rate: *sample_rate,
            bit_rate: *bit_rate,
            tee,
        },
        consumer,
        capture.formats(),
    );
    info!(
        "session started by {} at {:?} Hz on {:?} into {}",
        bundle_id.as_str(),
        capture.sample_rate(),
        capture.tracks(),
        partial.display()
    );
    match sink::tracks_dir(&partial) {
        Some(dir) => tracks.begin(TrackSession { dir, started_at }),
        None => warn!(
            "{} names no folder for participant tracks",
            partial.display()
        ),
    }
    Some(Session {
        partial,
        lease,
        started_at,
        bundle_id,
        label,
        writer,
    })
}

fn finish_session(
    capture: &mut impl Capture,
    sink: &impl Sink,
    tracks: &impl Tracking,
    output: &Output,
    session: Option<Session>,
) {
    let Some(session) = session else {
        return;
    };
    let Session {
        partial,
        lease,
        started_at,
        bundle_id,
        label,
        writer,
    } = session;
    let Output {
        dir: _,
        sample_rate,
        bit_rate: _,
        completion_hook: _,
        locks: _,
    } = output;

    capture.stop();
    let Rebuilds { succeeded, failed } = capture.rebuilds();
    let Finished {
        error,
        verdict,
        flow,
        dropped_frames,
    } = writer.finish();
    let written = match error {
        Some(failure) => {
            error!("writing {} failed: {failure}", partial.display());
            Written::Failed
        }
        None => Written::Whole,
    };
    match verdict {
        Verdict::AudioPresent => info!("{} carries audio", partial.display()),
        Verdict::Undecided => info!("{} was too short to judge for silence", partial.display()),
        Verdict::Silent => warn!("{} is digital silence", partial.display()),
    }
    let Flow {
        blocks,
        dropped,
        high_water,
        largest_block,
    } = flow;
    info!(
        "{}: {blocks} blocks, {dropped} dropped, at most {high_water} of {DEFAULT_SLOTS} slots \
         occupied, the largest block {largest_block} of {DEFAULT_FRAMES_PER_BLOCK} frames, \
         {dropped_frames} frames not handed to speech",
        partial.display()
    );

    let recording = Recording {
        partial,
        started_at,
        ended_at: Local::now(),
        bundle_id,
        label,
        sample_rate: *sample_rate,
        channels: CHANNELS,
        device_changes: succeeded,
        failed_device_changes: failed,
        verdict,
        written,
        dropped_blocks: dropped,
        origin: Origin::Session,
        participants: tracks.finish(),
    };
    let Err(failure) = sink.accept(recording, lease) else {
        info!("session ended after {succeeded} rebuilds and {failed} exhausted ones");
        return;
    };
    error!("the recording was not completed: {failure}");
}

fn recover(
    capture: &mut impl Capture,
    tracks: &impl Tracking,
    devices: &Devices,
    output: &mut Output,
    transcripts: &mut impl Transcripts,
    session: &mut Option<Session>,
    recovery: &mut Recovery,
) {
    match recovery {
        Recovery::None => {}
        Recovery::Start(start) => {
            let Some(started) =
                start_session(capture, tracks, devices, output, transcripts, start.clone())
            else {
                return;
            };
            *session = Some(started);
            *recovery = Recovery::None;
        }
        Recovery::Rebuild => {
            let Ok(()) = devices_changed(capture, devices) else {
                return;
            };
            *recovery = Recovery::None;
        }
    }
}

/// devices_changed forwards a device change to capture, which rebuilds only if it has to.
pub fn devices_changed(capture: &mut impl Capture, devices: &Devices) -> Result<(), CaptureError> {
    let Devices {
        input,
        output,
        sample_rate,
    } = devices;
    let Err(failure) = capture.rebuild(devices) else {
        info!("the devices changed to input {input:?}, output {output:?}, {sample_rate:?} Hz");
        return Ok(());
    };
    error!("capture did not rebuild on the current devices: {failure}");
    Err(failure)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, AtomicUsize};
    use std::sync::mpsc;
    use std::thread;

    use speech_host::{Ending, TEE_SLOTS, Taken, Tap, tee};

    use super::*;
    use crate::activity::poller::poll;
    use crate::activity::{
        ActivitySource, AudioProcess, DeviceSource, DeviceUid, InputState, OutputState,
    };
    use crate::capture::{BlockRef, CaptureError, Formats, Producer, TrackKind};
    use crate::finish::Deferred;
    use crate::macos::{self, Lock};
    use crate::sink::LocalFolder;
    use crate::sink::SinkError;
    use crate::tracks::Participant;

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mimi-session-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> PathBuf {
            let Self(path) = self;
            path.clone()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let Self(path) = self;
            let _ = fs::remove_dir_all(path);
        }
    }

    struct FakeCapture {
        rebuilt: Vec<Devices>,
        starts: Arc<AtomicUsize>,
        stops: usize,
        rebuilds: Rebuilds,
        failure: Option<(CaptureError, usize)>,
        start_failure: Option<(CaptureError, usize)>,
        attempts: Arc<AtomicUsize>,
        refreshes: Arc<AtomicUsize>,
        overrun: Overrun,
    }

    #[derive(Clone, Copy)]
    enum Overrun {
        None,
        OneBlock,
    }

    impl FakeCapture {
        fn new(failure: Option<CaptureError>) -> Self {
            Self {
                rebuilt: Vec::new(),
                starts: Arc::new(AtomicUsize::new(0)),
                stops: 0,
                rebuilds: Rebuilds::default(),
                failure: failure.map(|failure| (failure, usize::MAX)),
                start_failure: None,
                attempts: Arc::new(AtomicUsize::new(0)),
                refreshes: Arc::new(AtomicUsize::new(0)),
                overrun: Overrun::None,
            }
        }

        fn failing_to_start(failure: CaptureError) -> Self {
            let mut capture = Self::new(None);
            capture.start_failure = Some((failure, usize::MAX));
            capture
        }

        fn failing_the_first_start(failure: CaptureError) -> Self {
            let mut capture = Self::new(None);
            capture.start_failure = Some((failure, 1));
            capture
        }

        fn failing_the_first_rebuild(failure: CaptureError) -> Self {
            let mut capture = Self::new(None);
            capture.failure = Some((failure, 1));
            capture
        }

        fn attempts(&self) -> Arc<AtomicUsize> {
            Arc::clone(&self.attempts)
        }

        fn starts(&self) -> Arc<AtomicUsize> {
            Arc::clone(&self.starts)
        }
    }

    fn owed(failure: &mut Option<(CaptureError, usize)>) -> Option<CaptureError> {
        let Some((failure, remaining)) = failure else {
            return None;
        };
        if *remaining == 0 {
            return None;
        }
        *remaining -= 1;
        Some(*failure)
    }

    impl Capture for FakeCapture {
        fn start(&mut self, _devices: &Devices, producer: Producer) -> Result<(), CaptureError> {
            match self.overrun {
                Overrun::None => {}
                Overrun::OneBlock => {
                    let samples = vec![0.0; DEFAULT_FRAMES_PER_BLOCK + 1];
                    producer.push(BlockRef {
                        microphone: &[],
                        system: &samples,
                        frames: samples.len(),
                        host_time: 0,
                        generation: 1,
                    });
                }
            }
            self.starts.fetch_add(1, Ordering::Relaxed);
            self.rebuilds = Rebuilds::default();
            let Some(failure) = owed(&mut self.start_failure) else {
                return Ok(());
            };
            Err(failure)
        }

        fn stop(&mut self) {
            self.stops += 1;
        }

        fn rebuild(&mut self, devices: &Devices) -> Result<(), CaptureError> {
            self.rebuilt.push(devices.clone());
            self.attempts.fetch_add(1, Ordering::Relaxed);
            let Some(failure) = owed(&mut self.failure) else {
                self.rebuilds.succeeded += 1;
                return Ok(());
            };
            self.rebuilds.failed += 1;
            Err(failure)
        }

        fn refresh(&mut self) -> Option<f64> {
            self.refreshes.fetch_add(1, Ordering::Relaxed);
            None
        }

        fn sample_rate(&self) -> Option<f64> {
            None
        }

        fn tracks(&self) -> &[TrackKind] {
            &[]
        }

        fn formats(&self) -> Formats {
            Formats::new()
        }

        fn rebuilds(&self) -> Rebuilds {
            self.rebuilds
        }
    }

    #[derive(Default)]
    struct FakeSink(Mutex<Vec<Recording>>);

    impl FakeSink {
        fn accepted(&self) -> Vec<Recording> {
            let Self(accepted) = self;
            accepted.lock().expect("the accepted recordings").clone()
        }
    }

    impl Sink for FakeSink {
        fn accept(&self, recording: Recording, _lease: Lease) -> Result<(), SinkError> {
            let Self(accepted) = self;
            accepted
                .lock()
                .expect("the accepted recordings")
                .push(recording);
            Ok(())
        }
    }

    struct BlockedSink {
        entered: mpsc::Sender<()>,
        gate: mpsc::Receiver<()>,
    }

    impl Sink for BlockedSink {
        fn accept(&self, _recording: Recording, _lease: Lease) -> Result<(), SinkError> {
            let Self { entered, gate } = self;
            let _ = entered.send(());
            let _ = gate.recv();
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeTracks {
        begun: Mutex<Vec<TrackSession>>,
        participants: Vec<Participant>,
    }

    impl Tracking for FakeTracks {
        fn begin(&self, session: TrackSession) {
            self.begun.lock().expect("the begun sessions").push(session);
        }

        fn finish(&self) -> Vec<Participant> {
            self.participants.clone()
        }
    }

    #[derive(Default)]
    struct FakeTranscripts {
        begun: Vec<(PathBuf, String)>,
        taps: Vec<Tap>,
    }

    impl Transcripts for FakeTranscripts {
        fn begin(&mut self, partial: &Path, started_at: &str) -> Option<Tee> {
            let (tee, tap) = tee(TEE_SLOTS);
            self.begun
                .push((partial.to_path_buf(), started_at.to_owned()));
            self.taps.push(tap);
            Some(tee)
        }
    }

    struct HeldTranscripts {
        gate: Option<mpsc::Receiver<()>>,
        ended: mpsc::Sender<()>,
    }

    impl Transcripts for HeldTranscripts {
        fn begin(&mut self, _partial: &Path, _started_at: &str) -> Option<Tee> {
            let (tee, tap) = tee(TEE_SLOTS);
            let gate = self.gate.take()?;
            let ended = self.ended.clone();
            thread::spawn(move || {
                let _ = gate.recv_timeout(Duration::from_secs(20));
                while !is_end(tap.take(Duration::from_secs(1))) {}
                let _ = ended.send(());
            });
            Some(tee)
        }
    }

    fn is_end(taken: Taken) -> bool {
        match taken {
            Taken::Ended(_) => true,
            Taken::Block(_) | Taken::Idle => false,
        }
    }

    #[test]
    fn a_session_begins_one_transcript_and_hands_its_tee_to_the_writer() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::new(None);
        let sink = FakeSink::default();
        let mut transcripts = FakeTranscripts::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the take");
        drop(events);

        run(
            settings(dir.path(), Duration::from_millis(10)),
            devices("BuiltInMicrophoneDevice"),
            &mut capture,
            &sink,
            Alongside {
                tracks: &FakeTracks::default(),
                transcripts: &mut transcripts,
            },
            incoming,
            &shutdown,
        );

        let accepted = sink.accepted();
        assert_eq!(accepted.len(), 1);
        let FakeTranscripts { begun, taps } = transcripts;
        assert_eq!(
            begun,
            vec![(
                accepted[0].partial.clone(),
                accepted[0]
                    .started_at
                    .to_rfc3339_opts(SecondsFormat::Secs, false)
            )]
        );
        assert_eq!(
            taps[0].take(Duration::ZERO),
            Taken::Ended(Some(Ending::Whole { position: 0 })),
            "the writer closed the tee it was handed"
        );
    }

    #[test]
    fn a_capture_that_does_not_start_begins_no_transcript() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::failing_to_start(CaptureError::NoOutputDevice);
        let sink = FakeSink::default();
        let mut transcripts = FakeTranscripts::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the take");
        drop(events);

        run(
            settings(dir.path(), Duration::from_millis(10)),
            devices("BuiltInMicrophoneDevice"),
            &mut capture,
            &sink,
            Alongside {
                tracks: &FakeTracks::default(),
                transcripts: &mut transcripts,
            },
            incoming,
            &shutdown,
        );

        assert_eq!(capture.starts.load(Ordering::Relaxed), 1);
        assert!(transcripts.begun.is_empty());
    }

    #[test]
    fn a_transcript_still_held_open_does_not_keep_the_next_session_from_starting() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::new(None);
        let starts = capture.starts();
        let sink = FakeSink::default();
        let (release, gate) = mpsc::channel();
        let (ended, endings) = mpsc::channel();
        let mut transcripts = HeldTranscripts {
            gate: Some(gate),
            ended,
        };
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the first take");
        events
            .send(ActivityEvent::InputReleased(process(InputState::Idle)))
            .expect("send the release");

        let (first_ended, started, held) = thread::scope(|scope| {
            scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_millis(10)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut transcripts,
                    },
                    incoming,
                    &shutdown,
                );
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while sink.accepted().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            let first_ended = !sink.accepted().is_empty();
            events
                .send(ActivityEvent::InputTaken(process(InputState::Running)))
                .expect("send the second take");
            while starts.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            let started = starts.load(Ordering::Relaxed);
            let held = endings.try_recv();
            shutdown.request();
            drop(events);
            (first_ended, started, held)
        });
        drop(release);

        assert!(first_ended, "the first session ended");
        assert_eq!(started, 2);
        assert_eq!(held, Err(mpsc::TryRecvError::Empty));
        assert_eq!(endings.recv_timeout(Duration::from_secs(5)), Ok(()));
    }

    struct FakeActivity {
        processes: Vec<Vec<AudioProcess>>,
        devices: Vec<Devices>,
        snapshots: AtomicUsize,
        samples: AtomicUsize,
    }

    impl ActivitySource for FakeActivity {
        fn snapshot(&self) -> Vec<AudioProcess> {
            let index = self.snapshots.fetch_add(1, Ordering::Relaxed);
            let index = index.min(self.processes.len() - 1);
            self.processes[index].clone()
        }
    }

    impl DeviceSource for FakeActivity {
        fn devices(&self) -> Devices {
            let index = self.samples.fetch_add(1, Ordering::Relaxed);
            let index = index.min(self.devices.len() - 1);
            self.devices[index].clone()
        }
    }

    fn recording_in_progress(dir: &Path) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        let mut found = false;
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            if entry.path().extension() == Some(OsStr::new("partial")) {
                found = true;
                break;
            }
        }
        found
    }

    fn devices(input: &str) -> Devices {
        Devices {
            input: Some(DeviceUid::new(input)),
            output: Some(DeviceUid::new("BuiltInSpeakerDevice")),
            sample_rate: Some(48_000.0),
        }
    }

    fn process(input: InputState) -> AudioProcess {
        AudioProcess {
            object: 11,
            bundle_id: Some(BundleId::new("company.thebrowser.browser.helper")),
            pid: 4242,
            input,
            output: OutputState::Idle,
        }
    }

    fn settings(dir: PathBuf, grace: Duration) -> Settings {
        Settings {
            output_dir: dir,
            prefixes: vec![BundlePrefix::new("company.thebrowser.")],
            sample_rate: 24_000,
            bit_rate: 96_000,
            grace,
            completion_hook: CompletionHook::Absent,
        }
    }

    #[test]
    fn a_device_change_reaches_capture_as_a_rebuild() {
        let mut capture = FakeCapture::new(None);
        assert_eq!(
            devices_changed(&mut capture, &devices("BuiltInMicrophoneDevice")),
            Ok(())
        );
        assert_eq!(capture.rebuilt, vec![devices("BuiltInMicrophoneDevice")]);
        assert_eq!(capture.stops, 0, "a device change does not end the session");
    }

    #[test]
    fn a_rebuild_that_failed_leaves_the_session_recording() {
        let mut capture = FakeCapture::new(Some(CaptureError::NoOutputDevice));
        assert_eq!(
            devices_changed(&mut capture, &devices("20-F4-D4-60-E4-29:input")),
            Err(CaptureError::NoOutputDevice)
        );
        assert_eq!(capture.rebuilt.len(), 1);
        assert_eq!(
            capture.stops, 0,
            "an exhausted rebuild keeps the file rather than ending the session"
        );
    }

    #[test]
    fn a_shutdown_request_is_visible_to_the_run_loop() {
        let shutdown = Shutdown::new();
        assert!(!shutdown.requested());
        let other = shutdown.clone();
        other.request();
        assert!(shutdown.requested());
    }

    #[test]
    fn one_meeting_produces_one_recording_across_a_device_change() {
        let dir = TempDir::new();
        let source = FakeActivity {
            processes: vec![
                vec![process(InputState::Running)],
                vec![process(InputState::Running)],
                vec![process(InputState::Idle)],
            ],
            devices: vec![
                devices("BuiltInMicrophoneDevice"),
                devices("BuiltInMicrophoneDevice"),
                devices("20-F4-D4-60-E4-29:input"),
            ],
            snapshots: AtomicUsize::new(0),
            samples: AtomicUsize::new(0),
        };
        let mut capture = FakeCapture::new(None);
        let sink = FakeSink::default();
        let participant = Participant {
            track: "101334367".to_owned(),
            name: Some("Ann".to_owned()),
            file: "101334367.m4a".to_owned(),
            offset_ms: 1000,
            seconds: 2.0,
        };
        let tracks = FakeTracks {
            begun: Mutex::new(Vec::new()),
            participants: vec![participant.clone()],
        };
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| poll(&source, Duration::from_millis(5), stopped, events));
            scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_millis(150)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &tracks,
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });

            let deadline = Instant::now() + Duration::from_secs(10);
            while sink.accepted().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            shutdown.request();
            stop.send(()).expect("stop the poller");
        });

        let accepted = sink.accepted();
        assert_eq!(accepted.len(), 1, "one meeting is one recording");
        let Recording {
            partial,
            started_at,
            ended_at,
            bundle_id,
            label,
            sample_rate,
            channels,
            device_changes,
            failed_device_changes,
            verdict,
            written,
            dropped_blocks,
            origin,
            participants,
        } = &accepted[0];
        assert_eq!(*origin, Origin::Session);
        assert_eq!(*dropped_blocks, 0);
        assert!(
            partial.starts_with(dir.path()),
            "{} is written where it will live",
            partial.display()
        );
        assert!(partial.exists(), "the in-progress file is on disk");
        assert!(ended_at >= started_at);
        assert_eq!(
            bundle_id,
            &BundleId::new("company.thebrowser.browser.helper")
        );
        assert_eq!(
            label, "thebrowser",
            "the allow-list label the file was named after reaches the sink"
        );
        assert_eq!(*sample_rate, 24_000);
        assert_eq!(*channels, 2);
        assert_eq!(*device_changes, 1);
        assert_eq!(*failed_device_changes, 0);
        assert_eq!(*verdict, Verdict::Undecided);
        assert_eq!(
            *written,
            Written::Whole,
            "a session whose writer never failed says so in the sidecar"
        );
        assert_eq!(
            participants,
            &vec![participant],
            "what the tracks list at the end reaches the sink"
        );
        let begun = tracks.begun.lock().expect("the begun sessions").clone();
        assert_eq!(
            begun,
            vec![TrackSession {
                dir: sink::tracks_dir(partial).expect("a partial names its tracks folder"),
                started_at: *started_at,
            }],
            "a session that started tells the tracks where its folder is and when it began"
        );

        assert_eq!(capture.starts.load(Ordering::Relaxed), 1);
        assert_eq!(capture.stops, 1);
        assert!(
            capture.refreshes.load(Ordering::Relaxed) > 0,
            "a running session keeps asking capture whether its delivered rate moved"
        );
        assert_eq!(
            capture.rebuilt,
            vec![devices("20-F4-D4-60-E4-29:input")],
            "the devices-changed event reached capture"
        );
    }

    #[test]
    fn the_blocks_the_ring_dropped_reach_the_recording() {
        let dir = TempDir::new();
        let source = FakeActivity {
            processes: vec![vec![process(InputState::Running)]],
            devices: vec![devices("BuiltInMicrophoneDevice")],
            snapshots: AtomicUsize::new(0),
            samples: AtomicUsize::new(0),
        };
        let mut capture = FakeCapture::new(None);
        capture.overrun = Overrun::OneBlock;
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| poll(&source, Duration::from_millis(5), stopped, events));
            scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_secs(3600)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });

            let deadline = Instant::now() + Duration::from_secs(10);
            while !recording_in_progress(&dir.path()) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            shutdown.request();
            stop.send(()).expect("stop the poller");
        });

        let accepted = sink.accepted();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].dropped_blocks, 1);
    }

    #[test]
    fn a_shutdown_closes_the_recording_in_progress_through_the_session_end_path() {
        let dir = TempDir::new();
        let source = FakeActivity {
            processes: vec![vec![process(InputState::Running)]],
            devices: vec![devices("BuiltInMicrophoneDevice")],
            snapshots: AtomicUsize::new(0),
            samples: AtomicUsize::new(0),
        };
        let mut capture = FakeCapture::new(None);
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| poll(&source, Duration::from_millis(5), stopped, events));
            scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_secs(3600)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });

            let deadline = Instant::now() + Duration::from_secs(10);
            while !recording_in_progress(&dir.path()) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            shutdown.request();
            stop.send(()).expect("stop the poller");
        });

        assert_eq!(
            sink.accepted().len(),
            1,
            "the meeting still in progress is handed to the sink"
        );
        assert_eq!(capture.stops, 1);
    }

    #[test]
    fn an_exhausted_rebuild_keeps_the_recording_and_is_reported_in_the_sidecar() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::new(Some(CaptureError::NoOutputDevice));
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the take");
        events
            .send(ActivityEvent::DevicesChanged(devices(
                "20-F4-D4-60-E4-29:input",
            )))
            .expect("send the device change");
        drop(events);

        run(
            settings(dir.path(), Duration::from_millis(10)),
            devices("BuiltInMicrophoneDevice"),
            &mut capture,
            &sink,
            Alongside {
                tracks: &FakeTracks::default(),
                transcripts: &mut FakeTranscripts::default(),
            },
            incoming,
            &shutdown,
        );

        let accepted = sink.accepted();
        assert_eq!(accepted.len(), 1, "an exhausted rebuild keeps the file");
        assert_eq!(accepted[0].device_changes, 0);
        assert_eq!(
            accepted[0].failed_device_changes, 1,
            "a capture that never came back must say so in the sidecar"
        );
    }

    #[test]
    fn an_output_directory_it_created_is_reachable_only_by_its_owner() {
        let dir = TempDir::new();
        let nested = dir.path().join("nested/recordings");
        let mut capture = FakeCapture::new(None);
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the take");
        drop(events);

        run(
            settings(nested.clone(), Duration::from_millis(10)),
            devices("BuiltInMicrophoneDevice"),
            &mut capture,
            &sink,
            Alongside {
                tracks: &FakeTracks::default(),
                transcripts: &mut FakeTranscripts::default(),
            },
            incoming,
            &shutdown,
        );

        let mode = fs::metadata(&nested)
            .expect("the created output directory")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "meetings must not land in a directory group or other can read"
        );
    }

    #[test]
    fn a_capture_that_does_not_start_records_nothing() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::failing_to_start(CaptureError::NoOutputDevice);
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the take");
        drop(events);

        run(
            settings(dir.path(), Duration::from_millis(10)),
            devices("BuiltInMicrophoneDevice"),
            &mut capture,
            &sink,
            Alongside {
                tracks: &FakeTracks::default(),
                transcripts: &mut FakeTranscripts::default(),
            },
            incoming,
            &shutdown,
        );

        assert_eq!(capture.starts.load(Ordering::Relaxed), 1);
        assert_eq!(sink.accepted().len(), 0, "nothing was recorded");
        assert_eq!(
            fs::read_dir(dir.path())
                .expect("the output directory")
                .count(),
            0,
            "a capture that never started leaves neither the audio nor its start record"
        );
        assert_eq!(
            capture.refreshes.load(Ordering::Relaxed),
            0,
            "with no session open there is no delivered rate to ask about"
        );
    }

    #[test]
    fn a_session_holds_its_start_record_until_the_sink_has_completed_it() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::new(None);
        let starts = capture.starts();
        let sink = LocalFolder::new(None);
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();
        let mut settings = settings(dir.path(), Duration::from_millis(10));
        settings.completion_hook = CompletionHook::Configured;
        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the take");

        let (held, described) = thread::scope(|scope| {
            scope.spawn(|| {
                run(
                    settings,
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while starts.load(Ordering::Relaxed) < 1 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            let mut held = None;
            let mut described = None;
            for entry in fs::read_dir(dir.path()).expect("the output directory") {
                let path = entry.expect("an entry").path();
                if path.to_string_lossy().ends_with(".json.partial") {
                    let record = fs::File::open(&path).expect("the start record");
                    held = Some(macos::try_lock(&record));
                    described = Some(fs::read(&path).expect("the described session"));
                }
            }
            drop(events);
            (held, described)
        });

        assert_eq!(held, Some(Lock::HeldByAnother));
        let described = described.expect("a start record");
        let record: StartRecord = serde_json::from_slice(&described).expect("a start record");
        assert_eq!(record.hook, CompletionHook::Configured);
        assert!(
            !recording_in_progress(&dir.path()),
            "completing the session removes its start record"
        );
    }

    #[test]
    fn a_start_that_failed_is_retried_while_the_meeting_still_holds_the_microphone() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::failing_the_first_start(CaptureError::NoOutputDevice);
        let starts = capture.starts();
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the take");

        thread::scope(|scope| {
            scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_secs(3600)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });

            // The retry is waited for by counting starts rather than by watching for the
            // in-progress file: the failed attempt reserves a file too, and removes it again.
            let deadline = Instant::now() + RECOVERY * 5;
            while starts.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            shutdown.request();
            drop(events);
        });

        assert_eq!(
            capture.starts.load(Ordering::Relaxed),
            2,
            "a meeting that keeps the microphone emits no second take, so the retry must come from the run loop"
        );
        assert_eq!(
            sink.accepted().len(),
            1,
            "the session that started late is still handed to the sink"
        );
    }

    #[test]
    fn an_exhausted_rebuild_is_retried_until_capture_comes_back() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::failing_the_first_rebuild(CaptureError::NoOutputDevice);
        let attempts = capture.attempts();
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the take");
        events
            .send(ActivityEvent::DevicesChanged(devices(
                "20-F4-D4-60-E4-29:input",
            )))
            .expect("send the device change");

        thread::scope(|scope| {
            scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_secs(3600)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });

            let deadline = Instant::now() + RECOVERY * 5;
            while attempts.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            shutdown.request();
            drop(events);
        });

        assert_eq!(
            capture.rebuilt.len(),
            2,
            "a rebuild that exhausted its attempts must be tried again without a second device change"
        );
        let accepted = sink.accepted();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].device_changes, 1);
        assert_eq!(accepted[0].failed_device_changes, 1);
    }

    #[test]
    fn a_blocked_finalization_does_not_keep_the_next_session_from_starting() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::new(None);
        let starts = capture.starts();
        let (entered, entries) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let sink = Deferred::spawn(BlockedSink { entered, gate });
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(process(InputState::Running)))
            .expect("send the first take");
        events
            .send(ActivityEvent::InputReleased(process(InputState::Idle)))
            .expect("send the release");

        let (first_ended, started) = thread::scope(|scope| {
            scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_millis(10)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });

            let first_ended = entries.recv_timeout(Duration::from_secs(5)).is_ok();
            events
                .send(ActivityEvent::InputTaken(process(InputState::Running)))
                .expect("send the second take");
            let deadline = Instant::now() + Duration::from_secs(5);
            while starts.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            let started = starts.load(Ordering::Relaxed);
            drop(release);
            shutdown.request();
            drop(events);
            (first_ended, started)
        });
        sink.join();

        assert!(first_ended, "the first session reached the inner sink");
        assert_eq!(
            started, 2,
            "the second session starts while the first is still being finalized"
        );
    }

    #[test]
    fn a_meeting_that_never_starts_hands_nothing_to_the_sink() {
        let dir = TempDir::new();
        let mut capture = FakeCapture::new(None);
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();

        events
            .send(ActivityEvent::InputTaken(AudioProcess {
                object: 3,
                bundle_id: Some(BundleId::new("com.apple.CoreSpeech")),
                pid: 77,
                input: InputState::Running,
                output: OutputState::Idle,
            }))
            .expect("send the event");
        drop(events);

        run(
            settings(dir.path(), Duration::from_millis(10)),
            devices("BuiltInMicrophoneDevice"),
            &mut capture,
            &sink,
            Alongside {
                tracks: &FakeTracks::default(),
                transcripts: &mut FakeTranscripts::default(),
            },
            incoming,
            &shutdown,
        );

        assert_eq!(capture.starts.load(Ordering::Relaxed), 0);
        assert_eq!(sink.accepted().len(), 0);
    }

    #[test]
    fn a_retirement_with_no_session_open_ends_the_run_loop_at_once() {
        let dir = TempDir::new();
        let source = FakeActivity {
            processes: vec![vec![process(InputState::Idle)]],
            devices: vec![devices("BuiltInMicrophoneDevice")],
            snapshots: AtomicUsize::new(0),
            samples: AtomicUsize::new(0),
        };
        let mut capture = FakeCapture::new(None);
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        shutdown.retire();
        let (events, incoming) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| poll(&source, Duration::from_millis(5), stopped, events));
            let runner = scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_millis(150)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !runner.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                runner.is_finished(),
                "a retirement with nothing recording must not wait for a signal"
            );
            let _ = stop.send(());
        });

        assert!(sink.accepted().is_empty(), "nothing was recorded");
        assert!(!shutdown.requested(), "no signal was involved");
    }

    #[test]
    fn a_retirement_during_a_recording_waits_for_the_meeting_to_end() {
        let dir = TempDir::new();
        let mut processes = vec![vec![process(InputState::Running)]; 20];
        processes.push(vec![process(InputState::Idle)]);
        let source = FakeActivity {
            processes,
            devices: vec![devices("BuiltInMicrophoneDevice")],
            snapshots: AtomicUsize::new(0),
            samples: AtomicUsize::new(0),
        };
        let mut capture = FakeCapture::new(None);
        let starts = capture.starts();
        let sink = FakeSink::default();
        let shutdown = Shutdown::new();
        let (events, incoming) = mpsc::channel();
        let (stop, stopped) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| poll(&source, Duration::from_millis(5), stopped, events));
            let runner = scope.spawn(|| {
                run(
                    settings(dir.path(), Duration::from_millis(50)),
                    devices("BuiltInMicrophoneDevice"),
                    &mut capture,
                    &sink,
                    Alongside {
                        tracks: &FakeTracks::default(),
                        transcripts: &mut FakeTranscripts::default(),
                    },
                    incoming,
                    &shutdown,
                );
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while starts.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                starts.load(Ordering::Relaxed),
                1,
                "the meeting is being recorded"
            );
            shutdown.retire();
            assert!(
                !runner.is_finished(),
                "a retirement must not cut the recording in progress"
            );
            while !runner.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(
                runner.is_finished(),
                "the loop ends once the meeting is over"
            );
            let _ = stop.send(());
        });

        assert_eq!(
            sink.accepted().len(),
            1,
            "the recording that was in progress reached the sink whole"
        );
        assert!(!shutdown.requested(), "no signal was involved");
    }
}
