mod message;
mod place;

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use tracing::{info, warn};

use crate::remux;
use crate::sink::{AUDIO_EXTENSION, RECORDING_MODE, RECORDINGS_DIR_MODE};
use crate::writer::{MonoFile, WriterError};
use message::{Level, Message, RATE, Reason, Throttle};
use place::Placement;

const TRACK_BIT_RATE: u32 = 64_000;
const FINISH_TIMEOUT: Duration = Duration::from_secs(60);
const SILENCE_CHUNK: usize = 4800;
static SILENCE: [f32; SILENCE_CHUNK] = [0.0; SILENCE_CHUNK];

/// TrackSession is where the participant tracks of one recording are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSession {
    pub dir: PathBuf,
    pub started_at: DateTime<Local>,
}

/// Participant is one finished track: its file inside the session's folder and where it starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Participant {
    pub track: String,
    pub name: Option<String>,
    pub file: String,
    pub offset_ms: i64,
    pub seconds: f64,
}

/// Tracking is what a session tells about its start and end, and what it gets back.
pub trait Tracking {
    fn begin(&self, session: TrackSession);
    fn finish(&self) -> Vec<Participant>;
}

enum Input {
    Message(String),
    Begin(TrackSession),
    Finish(Sender<Vec<Participant>>),
}

/// Messages is where the window hands every line the meeting page posts; posting never blocks.
#[derive(Debug, Clone)]
pub struct Messages(Sender<Input>);

impl Messages {
    pub fn post(&self, json: String) {
        let Self(input) = self;
        if input.send(Input::Message(json)).is_err() {
            warn!("a meeting page message arrived after the track thread ended");
        }
    }
}

/// Tracks is the handle on the thread that owns every participant track file.
#[derive(Debug, Clone)]
pub struct Tracks(Sender<Input>);

/// spawn starts the thread that writes participant tracks.
pub fn spawn() -> Tracks {
    let (input, inputs) = mpsc::channel();
    thread::spawn(move || {
        let mut recorder = Recorder::default();
        for input in inputs {
            recorder.handle(input, Instant::now());
        }
        let participants = recorder.finish();
        if !participants.is_empty() {
            warn!(
                "{} participant tracks were closed by the shutdown, not by a session end",
                participants.len()
            );
        }
    });
    Tracks(input)
}

impl Tracks {
    pub fn messages(&self) -> Messages {
        let Self(input) = self;
        Messages(input.clone())
    }
}

impl Tracking for Tracks {
    fn begin(&self, session: TrackSession) {
        let Self(input) = self;
        if input.send(Input::Begin(session)).is_err() {
            warn!("the track thread has ended; this session records no participant tracks");
        }
    }

    fn finish(&self) -> Vec<Participant> {
        let Self(input) = self;
        let (reply, replied) = mpsc::channel();
        if input.send(Input::Finish(reply)).is_err() {
            warn!("the track thread has ended; no participant tracks are listed");
            return Vec::new();
        }
        match replied.recv_timeout(FINISH_TIMEOUT) {
            Ok(participants) => participants,
            Err(RecvTimeoutError::Timeout) => {
                warn!(
                    "the participant tracks were not closed within {FINISH_TIMEOUT:?}; none are listed"
                );
                Vec::new()
            }
            Err(RecvTimeoutError::Disconnected) => {
                warn!("the track thread ended while closing the tracks; none are listed");
                Vec::new()
            }
        }
    }
}

#[derive(Default)]
struct Recorder {
    epoch: Option<f64>,
    names: HashMap<String, String>,
    session: Option<Active>,
    throttle: Throttle,
}

struct Active {
    dir: PathBuf,
    started_ms: i64,
    shift: Option<i64>,
    folder: Folder,
    lanes: Vec<Lane>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Folder {
    Absent,
    Ready,
    Unusable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    Writing,
    Failed,
}

struct Lane {
    track: String,
    stem: String,
    file: Option<MonoFile>,
    health: Health,
    start: i64,
    end: i64,
}

impl Recorder {
    fn handle(&mut self, input: Input, now: Instant) {
        match input {
            Input::Message(json) => match message::parse(&json) {
                Ok(message) => self.message(message, now),
                Err(reason) => self.refuse(reason, now),
            },
            Input::Begin(session) => self.begin(session),
            Input::Finish(reply) => {
                let participants = self.finish();
                if reply.send(participants).is_err() {
                    warn!("the session stopped waiting before its participant tracks were closed");
                }
            }
        }
    }

    fn refuse(&mut self, reason: Reason, now: Instant) {
        let Some(held) = self.throttle.admit(reason, now) else {
            return;
        };
        if held == 0 {
            warn!("dropped {reason}");
            return;
        }
        warn!("dropped {reason}, and {held} more since the last warning");
    }

    fn message(&mut self, message: Message, now: Instant) {
        match message {
            Message::Epoch { wall_ms } => {
                self.epoch = Some(wall_ms);
                if let Some(active) = &mut self.session {
                    active.shift = Some(place::shift(wall_ms, active.started_ms));
                }
            }
            Message::Participant { track, name } => {
                self.names.insert(track, name);
            }
            Message::Note { level, text } => match level {
                Level::Info => info!("meeting page: {text}"),
                Level::Warn => warn!("meeting page: {text}"),
            },
            Message::Pcm {
                track,
                pos,
                samples,
            } => {
                if let Err(reason) = self.pcm(track, pos, &samples) {
                    self.refuse(reason, now);
                }
            }
        }
    }

    fn begin(&mut self, session: TrackSession) {
        let discarded = self.finish();
        if !discarded.is_empty() {
            warn!(
                "a session began before the last one finished; its {} participant tracks are not listed",
                discarded.len()
            );
        }
        let TrackSession { dir, started_at } = session;
        let started_ms = started_at.timestamp_millis();
        self.session = Some(Active {
            dir,
            started_ms,
            shift: self.epoch.map(|epoch| place::shift(epoch, started_ms)),
            folder: Folder::Absent,
            lanes: Vec::new(),
        });
    }

    fn pcm(&mut self, track: String, pos: i64, samples: &[f32]) -> Result<(), Reason> {
        let Some(active) = &mut self.session else {
            return Ok(());
        };
        let Some(shift) = active.shift else {
            return Err(Reason::Epoch);
        };
        let Some(pos) = pos.checked_add(shift) else {
            return Err(Reason::Position);
        };

        let mut found = None;
        for (index, lane) in active.lanes.iter().enumerate() {
            if lane.track == track {
                found = Some(index);
                break;
            }
        }
        let end = match found {
            Some(index) => Some(active.lanes[index].end),
            None => None,
        };
        let (silence, skip) = match place::place(end, pos, samples.len()) {
            Placement::Stale => return Ok(()),
            Placement::TooFar => return Err(Reason::Gap),
            Placement::Append { silence, skip } => (silence, skip),
        };

        let index = match found {
            Some(index) => index,
            None => {
                active.open_folder()?;
                active.lanes.push(Lane::open(&active.dir, track, pos));
                active.lanes.len() - 1
            }
        };
        active.lanes[index].append(silence, &samples[skip..]);
        Ok(())
    }

    fn finish(&mut self) -> Vec<Participant> {
        let Some(active) = self.session.take() else {
            return Vec::new();
        };
        let Active {
            dir,
            started_ms: _,
            shift: _,
            folder: _,
            lanes,
        } = active;
        let mut participants = Vec::new();
        for lane in lanes {
            let Some(participant) = lane.close(&dir, &self.names) else {
                continue;
            };
            participants.push(participant);
        }
        participants
    }
}

impl Active {
    fn open_folder(&mut self) -> Result<(), Reason> {
        match self.folder {
            Folder::Ready => return Ok(()),
            Folder::Unusable => return Err(Reason::Directory),
            Folder::Absent => {}
        }
        self.folder = match create_folder(&self.dir) {
            Ok(()) => Folder::Ready,
            Err(failure) => {
                warn!(
                    "{} could not be created for participant tracks: {failure}",
                    self.dir.display()
                );
                Folder::Unusable
            }
        };
        match self.folder {
            Folder::Ready => Ok(()),
            Folder::Unusable => Err(Reason::Directory),
            Folder::Absent => Err(Reason::Directory),
        }
    }
}

fn create_folder(dir: &Path) -> Result<(), io::Error> {
    let created = fs::DirBuilder::new().mode(RECORDINGS_DIR_MODE).create(dir);
    let Err(failure) = created else {
        return Ok(());
    };
    if failure.kind() != io::ErrorKind::AlreadyExists {
        return Err(failure);
    }
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(failure);
    }
    Ok(())
}

fn claim(path: &Path) -> Result<(), io::Error> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(RECORDING_MODE)
        .open(path)?;
    Ok(())
}

fn claim_track(dir: &Path, track: &str) -> Result<(String, PathBuf), io::Error> {
    let name = place::file_name(track);
    let mut stem = name.clone();
    let mut suffix: u32 = 2;
    loop {
        let path = dir.join(format!("{stem}.{AUDIO_EXTENSION}"));
        match claim(&path) {
            Ok(()) => return Ok((stem, path)),
            Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {}
            Err(failure) => return Err(failure),
        }
        stem = format!("{name}-{suffix}");
        suffix += 1;
    }
}

impl Lane {
    fn open(dir: &Path, track: String, start: i64) -> Self {
        let opened = match claim_track(dir, &track) {
            Ok((stem, path)) => match MonoFile::create(&path, RATE, TRACK_BIT_RATE) {
                Ok(file) => (stem, Some(file)),
                Err(failure) => {
                    warn!("the track for {track} could not be opened: {failure}");
                    (stem, None)
                }
            },
            Err(failure) => {
                warn!("no file could be claimed for the track of {track}: {failure}");
                (String::new(), None)
            }
        };
        let (stem, file) = opened;
        Self {
            track,
            stem,
            file,
            health: Health::Writing,
            start,
            end: start,
        }
    }

    fn append(&mut self, silence: i64, samples: &[f32]) {
        let Self {
            track,
            stem: _,
            file,
            health,
            start: _,
            end,
        } = self;
        let Some(file) = file else {
            return;
        };
        match health {
            Health::Failed => return,
            Health::Writing => {}
        }
        let written = write_silence(file, silence).and_then(|()| file.write(samples));
        let Err(failure) = written else {
            *end += silence + samples.len() as i64;
            return;
        };
        warn!("the track for {track} stopped at a write failure: {failure}");
        *health = Health::Failed;
    }

    fn close(self, dir: &Path, names: &HashMap<String, String>) -> Option<Participant> {
        let Self {
            track,
            stem,
            file,
            health: _,
            start,
            end,
        } = self;
        let Some(file) = file else {
            warn!("the track for {track} was never opened and is left out");
            return None;
        };
        if let Err(failure) = file.close() {
            warn!("the track for {track} did not close and is left out: {failure}");
            return None;
        }

        let written = dir.join(format!("{stem}.{AUDIO_EXTENSION}"));
        let m4a = written.with_extension(remux::M4A_EXTENSION);
        let kept = match claim(&m4a).map_err(|failure| failure.to_string()) {
            Ok(()) => match remux::to_m4a(&written, &m4a) {
                Ok(remux::Remuxed {
                    path: _,
                    packets: _,
                }) => {
                    if let Err(failure) = fs::remove_file(&written) {
                        warn!("{} could not be removed: {failure}", written.display());
                    }
                    m4a
                }
                Err(failure) => {
                    warn!("{} was kept as it is: {failure}", written.display());
                    let _ = fs::remove_file(&m4a);
                    written
                }
            },
            Err(failure) => {
                warn!("{} was kept as it is: {failure}", written.display());
                written
            }
        };
        if let Err(failure) = fs::set_permissions(&kept, fs::Permissions::from_mode(RECORDING_MODE))
        {
            warn!("{} could not be made private: {failure}", kept.display());
        }
        let file = match kept.file_name() {
            Some(file) => file.to_string_lossy().into_owned(),
            None => String::new(),
        };
        Some(Participant {
            name: names.get(&track).cloned(),
            track,
            file,
            offset_ms: place::milliseconds(start),
            seconds: place::seconds(end - start),
        })
    }
}

fn write_silence(file: &MonoFile, frames: i64) -> Result<(), WriterError> {
    let mut remaining = frames;
    while remaining > 0 {
        let chunk = remaining.min(SILENCE_CHUNK as i64) as usize;
        file.write(&SILENCE[..chunk])?;
        remaining -= chunk as i64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::atomic::{AtomicU32, Ordering};

    use chrono::TimeZone;

    use super::*;
    use crate::macos::audiofile::{File, Kind};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mimi-tracks-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn tracks(&self) -> PathBuf {
            let Self(path) = self;
            path.join("2026-12-06T22-31-03-meet.tracks")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.tracks(), fs::Permissions::from_mode(0o700));
            let Self(path) = self;
            let _ = fs::remove_dir_all(path);
        }
    }

    fn started_at() -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 6, 22, 31, 3)
            .single()
            .expect("a local timestamp")
    }

    fn session(dir: &TempDir) -> Input {
        Input::Begin(TrackSession {
            dir: dir.tracks(),
            started_at: started_at(),
        })
    }

    fn epoch(after_start_ms: f64) -> Message {
        Message::Epoch {
            wall_ms: started_at().timestamp_millis() as f64 + after_start_ms,
        }
    }

    fn named(track: &str, name: &str) -> Message {
        Message::Participant {
            track: track.to_owned(),
            name: name.to_owned(),
        }
    }

    fn tone(track: &str, pos: i64, frames: usize) -> Message {
        let mut samples = Vec::with_capacity(frames);
        for frame in 0..frames {
            let at = (pos + frame as i64) as f32 / RATE as f32;
            samples.push(0.5 * (TAU * 440.0 * at).sin());
        }
        Message::Pcm {
            track: track.to_owned(),
            pos,
            samples,
        }
    }

    fn finish(recorder: &mut Recorder) -> Vec<Participant> {
        let (reply, replied) = mpsc::channel();
        recorder.handle(Input::Finish(reply), Instant::now());
        replied.try_recv().expect("finish replies at once")
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path)
            .expect("the path exists")
            .permissions()
            .mode()
            & 0o777
    }

    fn duration(path: &Path) -> f64 {
        let file = File::open(path, Kind::M4a).expect("the m4a opens");
        let packets = file.packet_count().expect("the m4a counts its packets");
        packets as f64 * 1024.0 / f64::from(RATE)
    }

    #[test]
    fn a_tone_becomes_a_private_mono_m4a_as_long_as_its_track() {
        let dir = TempDir::new();
        let now = Instant::now();
        let mut recorder = Recorder::default();
        recorder.handle(session(&dir), now);
        recorder.message(epoch(1000.0), now);
        recorder.message(named("101334367", "Ann"), now);
        for block in 0..10 {
            recorder.message(tone("101334367", block * 4800, 4800), now);
        }
        recorder.message(tone("101334367", 0, 4800), now);
        recorder.message(tone("101334367", 45_600, 4800), now);
        for block in 15..20 {
            recorder.message(tone("101334367", block * 4800, 4800), now);
        }

        let participants = finish(&mut recorder);
        assert_eq!(
            participants,
            vec![Participant {
                track: "101334367".to_owned(),
                name: Some("Ann".to_owned()),
                file: "101334367.m4a".to_owned(),
                offset_ms: 1000,
                seconds: 2.0,
            }],
            "1.05 s of tone, 0.45 s of filled silence and 0.5 s of tone, the repeated block dropped"
        );

        let tracks = dir.tracks();
        assert_eq!(mode(&tracks), RECORDINGS_DIR_MODE);
        let m4a = tracks.join("101334367.m4a");
        assert_eq!(mode(&m4a), RECORDING_MODE);
        assert!(
            !tracks.join("101334367.aac").exists(),
            "the ADTS a clean finish remuxed is removed"
        );
        let seconds = duration(&m4a);
        assert!(
            (2.0..2.1).contains(&seconds),
            "{seconds} s of AAC for 2 s of track, beyond the encoder's priming"
        );
    }

    #[test]
    fn an_open_track_is_readable_adts_before_the_session_finishes() {
        let dir = TempDir::new();
        let now = Instant::now();
        let mut recorder = Recorder::default();
        recorder.handle(session(&dir), now);
        recorder.message(epoch(0.0), now);
        for block in 0..10 {
            recorder.message(tone("7", block * 4800, 4800), now);
        }

        let adts = dir.tracks().join("7.aac");
        assert_eq!(mode(&adts), RECORDING_MODE);
        let file = File::open(&adts, Kind::Adts).expect("a crash leaves an ADTS file that opens");
        assert!(file.packet_count().expect("count the packets") > 0);
        drop(file);
        assert_eq!(finish(&mut recorder).len(), 1);
    }

    #[test]
    fn a_session_without_audio_leaves_no_folder_and_lists_nobody() {
        let dir = TempDir::new();
        let now = Instant::now();
        let mut recorder = Recorder::default();
        recorder.handle(session(&dir), now);
        recorder.message(epoch(0.0), now);
        recorder.message(named("1", "Ann"), now);
        assert_eq!(finish(&mut recorder), Vec::new());
        assert!(
            !dir.tracks().exists(),
            "a native-app session writes no tracks folder"
        );
    }

    #[test]
    fn audio_outside_a_session_is_dropped_while_the_epoch_and_names_are_kept() {
        let dir = TempDir::new();
        let now = Instant::now();
        let mut recorder = Recorder::default();
        recorder.message(epoch(-500.0), now);
        recorder.message(named("1", "Ann"), now);
        recorder.message(tone("1", 0, 4800), now);
        assert!(!dir.tracks().exists(), "audio before begin is not written");

        recorder.handle(session(&dir), now);
        recorder.message(tone("1", 48_000, 4800), now);
        let participants = finish(&mut recorder);
        assert_eq!(
            participants,
            vec![Participant {
                track: "1".to_owned(),
                name: Some("Ann".to_owned()),
                file: "1.m4a".to_owned(),
                offset_ms: 500,
                seconds: 0.1,
            }],
            "the epoch and the name sent before the session still apply to it"
        );

        recorder.message(tone("1", 52_800, 4800), now);
        assert_eq!(
            finish(&mut recorder),
            Vec::new(),
            "audio after finish is dropped"
        );
    }

    #[test]
    fn audio_before_any_epoch_is_dropped() {
        let dir = TempDir::new();
        let now = Instant::now();
        let mut recorder = Recorder::default();
        recorder.handle(session(&dir), now);
        recorder.message(tone("1", 0, 4800), now);
        assert_eq!(finish(&mut recorder), Vec::new());
        assert!(!dir.tracks().exists());
    }

    #[test]
    fn a_block_too_far_past_its_track_is_dropped_and_the_track_goes_on() {
        let dir = TempDir::new();
        let now = Instant::now();
        let mut recorder = Recorder::default();
        recorder.handle(session(&dir), now);
        recorder.message(epoch(0.0), now);
        recorder.message(tone("1", 0, 4800), now);
        recorder.message(tone("1", 4800 + place::MAX_GAP + 1, 4800), now);
        recorder.message(tone("1", 4800, 4800), now);
        let participants = finish(&mut recorder);
        assert_eq!(participants.len(), 1);
        assert_eq!(participants[0].seconds, 0.2);
    }

    #[test]
    fn a_track_that_cannot_be_opened_leaves_the_others_alone() {
        let dir = TempDir::new();
        let now = Instant::now();
        let mut recorder = Recorder::default();
        recorder.handle(session(&dir), now);
        recorder.message(epoch(0.0), now);
        recorder.message(tone("a", 0, 4800), now);

        fs::set_permissions(dir.tracks(), fs::Permissions::from_mode(0o500))
            .expect("close the folder");
        recorder.message(tone("b", 0, 4800), now);
        fs::set_permissions(dir.tracks(), fs::Permissions::from_mode(0o700))
            .expect("reopen the folder");
        recorder.message(tone("a", 4800, 4800), now);
        recorder.message(tone("b", 4800, 4800), now);

        let participants = finish(&mut recorder);
        let mut tracks = Vec::new();
        for Participant {
            track,
            name: _,
            file,
            offset_ms: _,
            seconds,
        } in participants
        {
            tracks.push((track, file, seconds));
        }
        assert_eq!(
            tracks,
            vec![("a".to_owned(), "a.m4a".to_owned(), 0.2)],
            "the track whose file could not be claimed is left out, the other is whole"
        );
    }

    #[test]
    fn keys_that_clean_to_the_same_name_get_files_of_their_own() {
        let dir = TempDir::new();
        let now = Instant::now();
        let mut recorder = Recorder::default();
        recorder.handle(session(&dir), now);
        recorder.message(epoch(0.0), now);
        recorder.message(tone("1:3", 0, 4800), now);
        recorder.message(tone("1_3", 0, 4800), now);
        let participants = finish(&mut recorder);
        let mut files = Vec::new();
        for Participant {
            track: _,
            name: _,
            file,
            offset_ms: _,
            seconds: _,
        } in participants
        {
            files.push(file);
        }
        assert_eq!(files, vec!["1_3.m4a".to_owned(), "1_3-2.m4a".to_owned()]);
    }

    #[test]
    fn finishing_without_a_session_lists_nobody() {
        let mut recorder = Recorder::default();
        assert_eq!(finish(&mut recorder), Vec::new());
    }

    #[test]
    fn the_thread_takes_page_json_and_hands_back_the_participants() {
        let dir = TempDir::new();
        let tracks = spawn();
        let messages = tracks.messages();
        messages.post(format!(
            r#"{{"kind":"epoch","wallMs":{}}}"#,
            started_at().timestamp_millis()
        ));
        messages.post(r#"{"kind":"participant","track":"9","name":"Bo"}"#.to_owned());
        messages.post("not json".to_owned());
        messages.post(r#"{"kind":"capture-stats"}"#.to_owned());
        tracks.begin(TrackSession {
            dir: dir.tracks(),
            started_at: started_at(),
        });
        messages.post(format!(
            r#"{{"kind":"pcm","track":"9","pos":2400,"rate":48000,"b64":"{}"}}"#,
            "AAAAPwAAAD8AAAA/".repeat(1600)
        ));
        messages.post(r#"{"kind":"note","level":"info","text":"capture started"}"#.to_owned());

        assert_eq!(
            tracks.finish(),
            vec![Participant {
                track: "9".to_owned(),
                name: Some("Bo".to_owned()),
                file: "9.m4a".to_owned(),
                offset_ms: 50,
                seconds: 0.1,
            }]
        );
    }
}
