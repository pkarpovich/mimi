mod recover;

use std::fs;
use std::fs::{File, OpenOptions};
use std::io;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{SendError, Sender};

use chrono::{DateTime, Local, SecondsFormat};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{info, warn};

use crate::activity::BundleId;
use crate::capture::Verdict;
use crate::remux::{self, M4A_EXTENSION, Remuxed};
use crate::tracks::Participant;
use crate::writer::Written;

const PARTIAL_EXTENSION: &str = "partial";
const STAGED_EXTENSION: &str = "staged";

/// AUDIO_EXTENSION is what a recording kept as the ADTS it was written as is named with.
pub const AUDIO_EXTENSION: &str = "aac";

/// SIDECAR_EXTENSION is what tells a recording's metadata apart from the recording itself.
pub const SIDECAR_EXTENSION: &str = "json";

/// TRACKS_EXTENSION names the folder that holds a recording's participant tracks.
pub const TRACKS_EXTENSION: &str = "tracks";

/// RECORDING_MODE keeps a meeting readable by the user who recorded it and nobody else.
pub const RECORDING_MODE: u32 = 0o600;

/// RECORDINGS_DIR_MODE is the mode `output_dir` is created with when it does not exist yet.
pub const RECORDINGS_DIR_MODE: u32 = 0o700;

/// Recording is the finished session a sink accepts, with every field its sidecar carries.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    pub partial: PathBuf,
    pub started_at: DateTime<Local>,
    pub ended_at: DateTime<Local>,
    pub bundle_id: BundleId,
    pub label: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub device_changes: u32,
    pub failed_device_changes: u32,
    pub verdict: Verdict,
    pub written: Written,
    pub dropped_blocks: u64,
    pub origin: Origin,
    pub participants: Vec<Participant>,
}

/// Origin is whether the session that recorded a file ended it, or a later start had to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Session,
    Recovery,
}

#[derive(Debug, Error)]
pub enum SinkError {
    #[error("{0} is not an in-progress recording")]
    NotPartial(PathBuf),
    #[error("renaming {path}: {source}")]
    Rename { path: PathBuf, source: io::Error },
    #[error("describing {path}: {source}")]
    Describe {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("writing {path}: {source}")]
    Sidecar { path: PathBuf, source: io::Error },
    #[error("{0} is left from an earlier attempt and could not be removed")]
    Leftover(PathBuf),
}

/// Sink is what a finished recording is handed to; v1 has one, the local folder.
pub trait Sink {
    fn accept(&self, recording: Recording, lease: Lease) -> Result<(), SinkError>;
}

/// CompletionHook records whether a completion hook was configured when a session started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompletionHook {
    Configured,
    Absent,
}

/// StartRecord is what a session writes about itself before it records anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRecord {
    pub started_at: String,
    pub bundle_id: BundleId,
    pub label: String,
    pub sample_rate: u32,
    pub channels: u32,
    pub hook: CompletionHook,
}

/// Locked is a locked start record that unlocks when dropped.
#[derive(Debug)]
pub struct Locked(File);

impl Drop for Locked {
    fn drop(&mut self) {
        let Self(file) = self;
        // A child being spawned holds a copy of the descriptor until it execs, so closing alone
        // can leave the record locked after its owner is gone.
        let _ = file.unlock();
    }
}

/// Lease is the hold a session keeps on its start record for as long as it lives.
#[derive(Debug)]
pub enum Lease {
    Held { _record: Locked, path: PathBuf },
    Absent,
}

impl Lease {
    /// discard removes the start record while the lock on it is still held.
    pub fn discard(self) {
        match self {
            Self::Held { _record: _, path } => {
                remove(&path);
            }
            Self::Absent => {}
        }
    }
}

/// LocalFolder completes a recording where it was written, next to its own bytes.
#[derive(Clone)]
pub struct LocalFolder(Option<Sender<PathBuf>>);

impl LocalFolder {
    /// new builds the local sink, publishing every sidecar it writes when a hook is configured.
    pub fn new(hook: Option<Sender<PathBuf>>) -> Self {
        Self(hook)
    }
}

impl Sink for LocalFolder {
    fn accept(&self, recording: Recording, lease: Lease) -> Result<(), SinkError> {
        self.complete(&recording, lease, Step::Promote, CompletionHook::Configured)
    }
}

impl LocalFolder {
    fn complete(
        &self,
        recording: &Recording,
        lease: Lease,
        step: Step,
        wanted: CompletionHook,
    ) -> Result<(), SinkError> {
        let Self(hook) = self;
        let hook = match wanted {
            CompletionHook::Configured => hook.as_ref(),
            CompletionHook::Absent => None,
        };
        let on_complete = hook.map(|_| OnComplete::Pending);
        let completed = commit(recording, step, &lease, on_complete)?;
        drop(lease);

        let Some(hook) = hook else {
            return Ok(());
        };
        if let Err(SendError(sidecar)) = hook.send(completed) {
            info!(
                "{} stays pending for the next start: the completion hook has stopped",
                sidecar.display()
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum Step {
    Promote,
    Publish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Audio {
    M4a,
    Adts,
}

#[derive(Debug, PartialEq, Eq)]
enum Cleanup {
    Finished,
    Unfinished,
}

fn commit(
    recording: &Recording,
    step: Step,
    lease: &Lease,
    on_complete: Option<OnComplete>,
) -> Result<PathBuf, SinkError> {
    let partial = &recording.partial;
    let Some((dir, stem)) = claimed(partial) else {
        return Err(SinkError::NotPartial(partial.clone()));
    };
    let audio = match step {
        Step::Promote => promote(dir, stem)?,
        Step::Publish => Audio::Adts,
    };
    publish(recording, (dir, stem), audio, lease, on_complete)
}

fn promote(dir: &Path, stem: &str) -> Result<Audio, SinkError> {
    let source = partial_path(dir, stem);
    let m4a = audio_path(dir, stem, Audio::M4a);
    let remuxing = m4a_partial_path(dir, stem);
    match remux::to_m4a(&source, &remuxing) {
        Ok(Remuxed { path, packets }) => {
            rename(&path, &m4a)?;
            info!("{} carries {packets} packets", m4a.display());
            Ok(Audio::M4a)
        }
        Err(error) => {
            remove(&remuxing);
            if let (Ok(true), Ok(true)) = (regular_file(&source), regular_file(&m4a)) {
                match remove(&m4a) {
                    Removal::Gone => {}
                    Removal::Left => return Err(SinkError::Leftover(m4a)),
                }
            }
            let adts = audio_path(dir, stem, Audio::Adts);
            rename(&source, &adts)?;
            warn!("{} was kept as it is: {error}", adts.display());
            Ok(Audio::Adts)
        }
    }
}

fn publish(
    recording: &Recording,
    (dir, stem): (&Path, &str),
    audio: Audio,
    lease: &Lease,
    on_complete: Option<OnComplete>,
) -> Result<PathBuf, SinkError> {
    let completed = audio_path(dir, stem, audio);
    let described = match serde_json::to_vec_pretty(&sidecar(recording, &completed, on_complete)) {
        Ok(described) => described,
        Err(source) => {
            return Err(SinkError::Describe {
                path: completed,
                source,
            });
        }
    };
    let staged = staged_path(dir, stem);
    if let Err(source) = write_private(&staged, &described) {
        return Err(SinkError::Sidecar {
            path: staged,
            source,
        });
    }
    let sidecar = dir.join(format!("{stem}.{SIDECAR_EXTENSION}"));
    rename(&staged, &sidecar)?;

    match clean(dir, stem, audio, lease) {
        Cleanup::Finished => {}
        Cleanup::Unfinished => warn!(
            "{} is complete, but what it was made from could not all be removed",
            sidecar.display()
        ),
    }
    Ok(sidecar)
}

fn clean(dir: &Path, stem: &str, audio: Audio, lease: &Lease) -> Cleanup {
    let mut leftovers = vec![m4a_partial_path(dir, stem), staged_path(dir, stem)];
    match audio {
        Audio::M4a => leftovers.push(partial_path(dir, stem)),
        Audio::Adts => {}
    }
    let mut cleanup = Cleanup::Finished;
    for leftover in leftovers {
        match remove(&leftover) {
            Removal::Gone => {}
            Removal::Left => cleanup = Cleanup::Unfinished,
        }
    }
    match cleanup {
        Cleanup::Finished => {}
        Cleanup::Unfinished => return Cleanup::Unfinished,
    }
    match lease {
        Lease::Held { _record: _, path } => match remove(path) {
            Removal::Gone => Cleanup::Finished,
            Removal::Left => Cleanup::Unfinished,
        },
        Lease::Absent => Cleanup::Finished,
    }
}

fn rename(from: &Path, to: &Path) -> Result<(), SinkError> {
    fs::rename(from, to).map_err(|source| SinkError::Rename {
        path: from.to_path_buf(),
        source,
    })
}

/// regular_file answers whether the name itself is a regular file, without following a link.
pub fn regular_file(path: &Path) -> Result<bool, io::Error> {
    Ok(fs::symlink_metadata(path)?.is_file())
}

/// beside is the path of `file` next to `sidecar`, when it names the recording that sidecar is for.
pub fn beside(sidecar: &Path, file: &str) -> Option<PathBuf> {
    let mut components = Path::new(file).components();
    let (Some(Component::Normal(name)), None) = (components.next(), components.next()) else {
        return None;
    };
    let named = Path::new(name);
    if named.file_stem() != sidecar.file_stem() {
        return None;
    }
    let extension = named.extension()?;
    let mut audio = false;
    for candidate in [M4A_EXTENSION, AUDIO_EXTENSION] {
        if extension == candidate {
            audio = true;
            break;
        }
    }
    if !audio {
        return None;
    }
    Some(sidecar.with_file_name(name))
}

/// OnComplete is how far the completion hook has got with the recording beside it.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum OnComplete {
    Pending,
    Done { at: String },
}

#[derive(Debug, Serialize, PartialEq)]
struct Sidecar {
    file: String,
    started_at: String,
    ended_at: String,
    duration_seconds: i64,
    bundle_id: String,
    label: String,
    sample_rate: u32,
    channels: u32,
    device_changes: u32,
    failed_device_changes: u32,
    silent: bool,
    write_failed: bool,
    #[serde(skip_serializing_if = "none_dropped")]
    dropped_blocks: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    recovered: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    participants: Vec<SidecarParticipant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    on_complete: Option<OnComplete>,
}

#[derive(Debug, Serialize, PartialEq)]
struct SidecarParticipant {
    track: String,
    name: Option<String>,
    file: String,
    offset_ms: i64,
    seconds: f64,
}

fn none_dropped(blocks: &u64) -> bool {
    *blocks == 0
}

fn sidecar(recording: &Recording, completed: &Path, on_complete: Option<OnComplete>) -> Sidecar {
    let Recording {
        partial: _,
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
    } = recording;
    let recovered = match origin {
        Origin::Session => false,
        Origin::Recovery => true,
    };
    let silent = match verdict {
        Verdict::Silent => true,
        Verdict::AudioPresent => false,
        Verdict::Undecided => false,
    };
    let write_failed = match written {
        Written::Failed => true,
        Written::Whole => false,
    };
    let file = match completed.file_name() {
        Some(file) => file.to_string_lossy().into_owned(),
        None => String::new(),
    };
    let stem = match completed.file_stem() {
        Some(stem) => stem.to_string_lossy().into_owned(),
        None => String::new(),
    };
    let mut described = Vec::new();
    for Participant {
        track,
        name,
        file,
        offset_ms,
        seconds,
    } in participants
    {
        described.push(SidecarParticipant {
            track: track.clone(),
            name: name.clone(),
            file: format!("{stem}.{TRACKS_EXTENSION}/{file}"),
            offset_ms: *offset_ms,
            seconds: *seconds,
        });
    }
    Sidecar {
        file,
        started_at: started_at.to_rfc3339_opts(SecondsFormat::Secs, false),
        ended_at: ended_at.to_rfc3339_opts(SecondsFormat::Secs, false),
        duration_seconds: ended_at
            .signed_duration_since(started_at)
            .num_seconds()
            .max(0),
        bundle_id: bundle_id.as_str().to_owned(),
        label: label.clone(),
        sample_rate: *sample_rate,
        channels: *channels,
        device_changes: *device_changes,
        failed_device_changes: *failed_device_changes,
        silent,
        write_failed,
        dropped_blocks: *dropped_blocks,
        recovered,
        participants: described,
        on_complete,
    }
}

/// file_stem is the name a recording's audio file and its sidecar share.
pub fn file_stem(started_at: DateTime<Local>, label: &str) -> String {
    format!("{}-{label}", started_at.format("%Y-%m-%dT%H-%M-%S"))
}

/// open_leased creates a start record and takes its lock in the same call.
pub fn open_leased(path: &Path) -> Result<File, io::Error> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(RECORDING_MODE)
        .custom_flags(libc::O_EXLOCK | libc::O_NOFOLLOW)
        .open(path)
}

/// Locks is what reservations have learned so far about the file system of the output directory.
pub enum Locks {
    Assumed,
    Missing,
}

/// reserve claims the first stem in `dir` no other recording has taken, and leases it.
pub fn reserve(
    dir: &Path,
    stem: String,
    record: &StartRecord,
    locks: &mut Locks,
    open: impl Fn(&Path) -> Result<File, io::Error>,
) -> Result<(PathBuf, Lease), io::Error> {
    let described = serde_json::to_vec_pretty(record)?;
    let mut candidate = stem.clone();
    let mut suffix: u32 = 2;
    loop {
        match locks {
            Locks::Assumed => {
                let path = start_record_path(dir, &candidate);
                match open(&path) {
                    Ok(file) => {
                        // The name exists before the lock on it does, so a recovery can take the
                        // still empty record in between and unlink it, leaving this lease on a
                        // nameless file.
                        if file.metadata()?.nlink() > 0
                            && let Some(partial) =
                                claim_leased(dir, &candidate, &file, &path, &described)?
                        {
                            return Ok((
                                partial,
                                Lease::Held {
                                    _record: Locked(file),
                                    path,
                                },
                            ));
                        }
                    }
                    Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(failure) if lacks_flock(&failure) => {
                        *locks = Locks::Missing;
                        continue;
                    }
                    Err(failure) => return Err(failure),
                }
            }
            Locks::Missing => {
                if let Some(partial) = claim_audio(dir, &candidate)? {
                    warn!(
                        "{} has no file locks, so this session cannot be recovered after a crash",
                        dir.display()
                    );
                    return Ok((partial, Lease::Absent));
                }
            }
        }
        candidate = format!("{stem}-{suffix}");
        suffix += 1;
    }
}

fn claim_leased(
    dir: &Path,
    stem: &str,
    mut file: &File,
    path: &Path,
    described: &[u8],
) -> Result<Option<PathBuf>, io::Error> {
    let partial = match claim_audio(dir, stem) {
        Ok(Some(partial)) => partial,
        Ok(None) => {
            remove(path);
            return Ok(None);
        }
        Err(failure) => {
            remove(path);
            return Err(failure);
        }
    };
    if let Err(failure) = file.write_all(described).and_then(|()| file.sync_all()) {
        remove(&partial);
        remove(path);
        return Err(failure);
    }
    Ok(Some(partial))
}

fn claim_audio(dir: &Path, stem: &str) -> Result<Option<PathBuf>, io::Error> {
    // The name is claimed by creating the file, never by looking first: a second recorder
    // walking the same stems in the same second must not be handed a name this one is about to
    // write. The completed siblings are then checked *after* the claim exists, because a
    // recorder that finished in the meantime renamed its own `.partial` away - looking before
    // the claim leaves a window where this reservation lands on a finished recording and the
    // rename at the end of the session overwrites it.
    let path = partial_path(dir, stem);
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(RECORDING_MODE)
        .open(&path);
    match created {
        Ok(_) => {}
        Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists => return Ok(None),
        Err(failure) => return Err(failure),
    }
    if finished(dir, stem) {
        remove(&path);
        return Ok(None);
    }
    Ok(Some(path))
}

fn lacks_flock(failure: &io::Error) -> bool {
    let Some(code) = failure.raw_os_error() else {
        return false;
    };
    code == libc::ENOTSUP || code == libc::EOPNOTSUPP
}

enum Removal {
    Gone,
    Left,
}

fn remove(path: &Path) -> Removal {
    if let Err(failure) = fs::remove_file(path)
        && failure.kind() != io::ErrorKind::NotFound
    {
        warn!("{} could not be removed: {failure}", path.display());
        return Removal::Left;
    }
    Removal::Gone
}

fn start_record_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.{SIDECAR_EXTENSION}.{PARTIAL_EXTENSION}"))
}

/// tracks_dir is the folder beside an in-progress recording that its participant tracks go in.
pub fn tracks_dir(partial: &Path) -> Option<PathBuf> {
    let (dir, stem) = claimed(partial)?;
    Some(dir.join(format!("{stem}.{TRACKS_EXTENSION}")))
}

fn partial_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.{AUDIO_EXTENSION}.{PARTIAL_EXTENSION}"))
}

fn m4a_partial_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.{M4A_EXTENSION}.{PARTIAL_EXTENSION}"))
}

fn staged_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.{SIDECAR_EXTENSION}.{STAGED_EXTENSION}"))
}

fn audio_path(dir: &Path, stem: &str, audio: Audio) -> PathBuf {
    let extension = match audio {
        Audio::M4a => M4A_EXTENSION,
        Audio::Adts => AUDIO_EXTENSION,
    };
    dir.join(format!("{stem}.{extension}"))
}

/// write_private replaces `path` with `contents`, readable by the user who recorded it and nobody else.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<(), io::Error> {
    // `mode` and `truncate` only describe a file this call creates. A name that is already taken -
    // a stale `<sidecar>.tmp` a crash left behind - would otherwise be written through whatever it
    // points at, keeping whatever mode it was given: O_NOFOLLOW refuses the symlink, and the mode
    // is set on the descriptor rather than trusted from the creation.
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(RECORDING_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(RECORDING_MODE))?;
    file.write_all(contents)?;
    file.sync_all()
}

fn finished(dir: &Path, stem: &str) -> bool {
    let names = [
        format!("{stem}.{AUDIO_EXTENSION}"),
        format!("{stem}.{SIDECAR_EXTENSION}"),
        format!("{stem}.{M4A_EXTENSION}"),
    ];
    let mut found = false;
    for name in names {
        if dir.join(name).exists() {
            found = true;
            break;
        }
    }
    found
}

fn claimed(partial: &Path) -> Option<(&Path, &str)> {
    let dir = partial.parent()?;
    let name = partial.file_name()?.to_str()?;
    let stem = name.strip_suffix(&format!(".{AUDIO_EXTENSION}.{PARTIAL_EXTENSION}"))?;
    if stem.is_empty() {
        return None;
    }
    Some((dir, stem))
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

    use chrono::TimeZone;

    use super::*;
    use crate::capture::{BlockRef, Formats, ring};
    use crate::macos::{self, Lock};
    use crate::writer::{self, Finished, WriterSettings};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    pub(super) struct TempDir(PathBuf);

    impl TempDir {
        pub(super) fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mimi-sink-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        pub(super) fn path(&self) -> &Path {
            let Self(path) = self;
            path
        }

        pub(super) fn touch(&self, name: &str) {
            fs::write(self.path().join(name), b"x").expect("touch");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let Self(path) = self;
            let _ = fs::remove_dir_all(path);
        }
    }

    pub(super) fn started_at() -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 8, 30, 14, 32, 5)
            .single()
            .expect("a local timestamp")
    }

    pub(super) fn encode(path: &Path) {
        let formats = Formats::new();
        formats.publish(1, 48_000.0);
        let (producer, consumer) = ring(16, 2048);
        let samples = vec![0.25; 2048];
        for round in 0..8 {
            producer.push(BlockRef {
                microphone: &samples,
                system: &samples,
                frames: 2048,
                host_time: round,
                generation: 1,
            });
        }
        let writer = writer::spawn(
            WriterSettings {
                path: path.to_path_buf(),
                sample_rate: 24_000,
                bit_rate: 96_000,
                tee: None,
            },
            consumer,
            formats,
        );
        let Finished {
            error,
            verdict: _,
            flow: _,
            dropped_frames: _,
        } = writer.finish();
        assert_eq!(error, None, "the test needs a real recording to remux");
    }

    pub(super) fn recording(partial: PathBuf) -> Recording {
        Recording {
            partial,
            started_at: started_at(),
            ended_at: started_at() + chrono::Duration::seconds(1830),
            bundle_id: BundleId::new("company.thebrowser.browser.helper"),
            label: "thebrowser".to_owned(),
            sample_rate: 24_000,
            channels: 2,
            device_changes: 1,
            failed_device_changes: 0,
            verdict: Verdict::AudioPresent,
            written: Written::Whole,
            dropped_blocks: 0,
            origin: Origin::Session,
            participants: Vec::new(),
        }
    }

    pub(super) fn start_record() -> StartRecord {
        StartRecord {
            started_at: started_at().to_rfc3339_opts(SecondsFormat::Secs, false),
            bundle_id: BundleId::new("us.zoom.xos"),
            label: "zoom".to_owned(),
            sample_rate: 24_000,
            channels: 2,
            hook: CompletionHook::Configured,
        }
    }

    pub(super) fn claim(dir: &Path, stem: &str) -> (PathBuf, Lease) {
        reserve(
            dir,
            stem.to_owned(),
            &start_record(),
            &mut Locks::Assumed,
            open_leased,
        )
        .expect("reserve the stem")
    }

    fn unsupported(path: &Path) -> Result<File, io::Error> {
        File::create_new(path)?;
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    }

    #[test]
    fn a_file_stem_carries_the_local_start_time_and_the_label() {
        assert_eq!(
            file_stem(started_at(), "thebrowser"),
            "2026-08-30T14-32-05-thebrowser"
        );
    }

    #[test]
    fn an_unused_stem_reserves_the_file_it_was_asked_for() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        let (reserved, _lease) = claim(dir.path(), &stem);
        assert_eq!(reserved, partial_path(dir.path(), &stem));
        assert!(
            reserved.exists(),
            "the reservation is on disk, not just a name"
        );
    }

    #[test]
    fn a_taken_stem_gets_a_numeric_suffix_instead_of_overwriting() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        dir.touch(&format!("{stem}.aac"));
        assert_eq!(
            claim(dir.path(), &stem).0,
            partial_path(dir.path(), &format!("{stem}-2"))
        );

        dir.touch(&format!("{stem}-3.json"));
        assert_eq!(
            claim(dir.path(), &stem).0,
            partial_path(dir.path(), &format!("{stem}-4"))
        );
    }

    #[test]
    fn a_completed_recording_survives_the_walk_past_its_stem() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        dir.touch(&format!("{stem}.aac"));
        dir.touch(&format!("{stem}.json"));

        let (reserved, _lease) = claim(dir.path(), &stem);

        assert_eq!(reserved, partial_path(dir.path(), &format!("{stem}-2")));
        assert_eq!(
            fs::read(dir.path().join(format!("{stem}.aac"))).expect("the completed file"),
            b"x",
            "claiming a stem to test it must leave a finished recording untouched"
        );
        assert!(
            !partial_path(dir.path(), &stem).exists(),
            "the claim that landed on a finished recording is given back"
        );
    }

    #[test]
    fn a_reservation_is_not_handed_out_twice() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        let (first, _first_lease) = claim(dir.path(), &stem);
        let (second, _second_lease) = claim(dir.path(), &stem);
        assert_eq!(first, partial_path(dir.path(), &stem));
        assert_eq!(
            second,
            partial_path(dir.path(), &format!("{stem}-2")),
            "a stem another recorder is already writing is taken"
        );
    }

    #[test]
    fn a_reserved_recording_is_readable_only_by_its_owner() {
        let dir = TempDir::new();
        let (reserved, _lease) = claim(dir.path(), &file_stem(started_at(), "zoom"));
        let mode = fs::metadata(&reserved)
            .expect("the reserved file")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "a meeting must not be readable by group or other"
        );
    }

    #[test]
    fn a_reserved_start_record_stays_locked_until_the_lease_is_dropped() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        let (_partial, lease) = claim(dir.path(), &stem);
        let other = File::open(start_record_path(dir.path(), &stem)).expect("open the record");

        assert_eq!(macos::try_lock(&other), Lock::HeldByAnother);
        drop(lease);
        assert_eq!(macos::try_lock(&other), Lock::Taken);
    }

    #[test]
    fn a_dropped_lease_frees_the_record_even_while_its_descriptor_has_a_copy() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        let (_partial, lease) = claim(dir.path(), &stem);
        let Lease::Held {
            _record: Locked(file),
            path,
        } = &lease
        else {
            panic!("the temporary directory has file locks");
        };
        let _copy = file.try_clone().expect("copy the descriptor");
        let other = File::open(path).expect("open the record");

        drop(lease);

        assert_eq!(macos::try_lock(&other), Lock::Taken);
    }

    #[test]
    fn a_start_record_that_already_exists_moves_the_reservation_on() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        dir.touch(&format!("{stem}.json.partial"));

        let (reserved, _lease) = claim(dir.path(), &stem);

        assert_eq!(reserved, partial_path(dir.path(), &format!("{stem}-2")));
        assert!(!partial_path(dir.path(), &stem).exists());
        assert_eq!(
            fs::read(start_record_path(dir.path(), &stem)).expect("the other record"),
            b"x",
            "a start record somebody else made is left as it was"
        );
    }

    #[test]
    fn a_start_record_removed_before_its_lock_moves_the_reservation_on() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        let taken = start_record_path(dir.path(), &stem);

        let (reserved, _lease) = reserve(
            dir.path(),
            stem.clone(),
            &start_record(),
            &mut Locks::Assumed,
            |path| {
                let file = open_leased(path)?;
                if path == taken {
                    fs::remove_file(path)?;
                }
                Ok(file)
            },
        )
        .expect("reserve the next stem");

        assert_eq!(reserved, partial_path(dir.path(), &format!("{stem}-2")));
        assert!(!partial_path(dir.path(), &stem).exists());
    }

    #[test]
    fn an_audio_file_that_already_exists_gives_the_own_start_record_back() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        dir.touch(&format!("{stem}.aac.partial"));

        let (reserved, _lease) = claim(dir.path(), &stem);

        assert_eq!(reserved, partial_path(dir.path(), &format!("{stem}-2")));
        assert!(!start_record_path(dir.path(), &stem).exists());
        assert_eq!(
            fs::read(partial_path(dir.path(), &stem)).expect("the other audio"),
            b"x"
        );
    }

    #[test]
    fn a_completed_sibling_found_after_both_claims_removes_both() {
        for extension in ["json", "aac", "m4a"] {
            let dir = TempDir::new();
            let stem = file_stem(started_at(), "zoom");
            dir.touch(&format!("{stem}.{extension}"));

            let (reserved, _lease) = claim(dir.path(), &stem);

            assert_eq!(
                reserved,
                partial_path(dir.path(), &format!("{stem}-2")),
                "{extension}"
            );
            assert!(!partial_path(dir.path(), &stem).exists(), "{extension}");
            assert!(
                !start_record_path(dir.path(), &stem).exists(),
                "{extension}"
            );
        }
    }

    #[test]
    fn a_start_record_reads_back_as_it_was_given_and_is_private() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        let (_partial, _lease) = claim(dir.path(), &stem);
        let path = start_record_path(dir.path(), &stem);

        let described = fs::read(&path).expect("read the record");
        assert_eq!(
            serde_json::from_slice::<StartRecord>(&described).expect("parse the record"),
            start_record()
        );
        let described: serde_json::Value = serde_json::from_slice(&described).expect("valid json");
        assert_eq!(described["hook"], "configured");
        let mode = fs::metadata(&path)
            .expect("the record")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn a_start_record_that_cannot_be_written_leaves_neither_file() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");

        reserve(
            dir.path(),
            stem.clone(),
            &start_record(),
            &mut Locks::Assumed,
            |path| {
                File::create_new(path)?;
                File::open(path)
            },
        )
        .expect_err("a record opened for reading takes no contents");

        assert!(!partial_path(dir.path(), &stem).exists());
        assert!(!start_record_path(dir.path(), &stem).exists());
    }

    #[test]
    fn a_stale_m4a_that_cannot_be_removed_stops_the_commit() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");
        let (partial, lease) = claim(dir.path(), &stem);
        fs::write(&partial, b"not audio").expect("an unreadable source");
        let stale = dir.path().join(format!("{stem}.m4a"));
        fs::write(&stale, b"x").expect("a stale m4a");
        let flag = |flag: &str| {
            let flagged = Command::new("chflags").arg(flag).arg(&stale).status();
            assert!(flagged.expect("run chflags").success());
        };
        flag("uchg");

        let accepted = LocalFolder::new(None).accept(recording(partial.clone()), lease);
        flag("nouchg");

        match accepted {
            Err(SinkError::Leftover(path)) => assert_eq!(path, stale),
            Err(
                failure @ (SinkError::NotPartial(_)
                | SinkError::Rename { .. }
                | SinkError::Describe { .. }
                | SinkError::Sidecar { .. }),
            ) => panic!("expected the leftover to stop the commit, got {failure}"),
            Ok(()) => panic!("a second audio file must not be committed beside"),
        }
        assert!(partial.exists(), "the source stays for recovery");
        assert!(start_record_path(dir.path(), &stem).exists());
        assert!(!dir.path().join(format!("{stem}.aac")).exists());
        assert!(!dir.path().join(format!("{stem}.json")).exists());
    }

    #[test]
    fn an_audio_claim_that_fails_gives_the_start_record_back() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");

        let failure = reserve(
            dir.path(),
            stem.clone(),
            &start_record(),
            &mut Locks::Assumed,
            |path| {
                let file = open_leased(path)?;
                let denied = Command::new("chmod")
                    .args(["+a", "everyone deny add_file"])
                    .arg(dir.path())
                    .status()?;
                assert!(denied.success());
                Ok(file)
            },
        )
        .expect_err("no audio file can be created");

        assert_eq!(failure.kind(), io::ErrorKind::PermissionDenied);
        assert!(!start_record_path(dir.path(), &stem).exists());
    }

    #[test]
    fn only_a_file_system_without_flock_falls_back() {
        for (code, falls_back) in [
            (libc::ENOTSUP, true),
            (libc::EOPNOTSUPP, true),
            (libc::EACCES, false),
        ] {
            assert_eq!(
                lacks_flock(&io::Error::from_raw_os_error(code)),
                falls_back,
                "{code}"
            );
        }
    }

    #[test]
    fn without_flock_reservations_stay_apart_and_nothing_is_unlinked() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "zoom");

        let mut locks = Locks::Assumed;

        let (first, first_lease) = reserve(
            dir.path(),
            stem.clone(),
            &start_record(),
            &mut locks,
            unsupported,
        )
        .expect("the first");
        let (second, second_lease) = reserve(
            dir.path(),
            stem.clone(),
            &start_record(),
            &mut locks,
            unsupported,
        )
        .expect("the second");

        assert_eq!(first, partial_path(dir.path(), &stem));
        assert_eq!(second, partial_path(dir.path(), &format!("{stem}-2")));
        for lease in [first_lease, second_lease] {
            match lease {
                Lease::Absent => {}
                Lease::Held { _record: _, path } => panic!("{} is leased", path.display()),
            }
        }
        assert_eq!(
            fs::read(start_record_path(dir.path(), &stem)).expect("left where it was"),
            b"",
            "what the failed open left is neither written nor unlinked"
        );
        assert!(
            !start_record_path(dir.path(), &format!("{stem}-2")).exists(),
            "a file system known to lack locks is not asked again"
        );
    }

    #[test]
    fn a_private_write_over_a_taken_name_narrows_it_and_refuses_a_symlink() {
        let dir = TempDir::new();
        let taken = dir.path().join("taken.json.tmp");
        fs::write(&taken, b"{}").expect("write the file");
        fs::set_permissions(&taken, fs::Permissions::from_mode(0o666))
            .expect("widen the existing file");

        write_private(&taken, b"{\"state\":\"done\"}").expect("write privately");
        let mode = fs::metadata(&taken).expect("the file").permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "a name that was already taken must not keep the mode it was given"
        );

        let elsewhere = dir.path().join("elsewhere.json");
        fs::write(&elsewhere, b"untouched").expect("write the target");
        let planted = dir.path().join("planted.json.tmp");
        std::os::unix::fs::symlink(&elsewhere, &planted).expect("plant the symlink");

        write_private(&planted, b"{\"state\":\"done\"}")
            .expect_err("a symlink is not a file mimi wrote");
        assert_eq!(
            fs::read(&elsewhere).expect("the target"),
            b"untouched",
            "a private write must not reach through a name somebody else planted"
        );
    }

    #[test]
    fn a_partial_path_lives_in_the_output_directory() {
        assert_eq!(
            partial_path(Path::new("/tmp/mimi"), "2026-08-30T14-32-05-zoom"),
            PathBuf::from("/tmp/mimi/2026-08-30T14-32-05-zoom.aac.partial")
        );
    }

    #[test]
    fn a_sidecar_carries_every_documented_field() {
        let described = serde_json::to_value(sidecar(
            &recording(PathBuf::from("/tmp/x.aac.partial")),
            Path::new("/tmp/2026-08-30T14-32-05-thebrowser.m4a"),
            None,
        ))
        .expect("serialize the sidecar");
        assert_eq!(described["file"], "2026-08-30T14-32-05-thebrowser.m4a");
        assert_eq!(described["label"], "thebrowser");
        assert_eq!(
            described["started_at"],
            started_at().to_rfc3339_opts(SecondsFormat::Secs, false)
        );
        assert_eq!(
            described["ended_at"],
            (started_at() + chrono::Duration::seconds(1830))
                .to_rfc3339_opts(SecondsFormat::Secs, false)
        );
        assert_eq!(described["duration_seconds"], 1830);
        assert_eq!(described["bundle_id"], "company.thebrowser.browser.helper");
        assert_eq!(described["sample_rate"], 24_000);
        assert_eq!(described["channels"], 2);
        assert_eq!(described["device_changes"], 1);
        assert_eq!(described["failed_device_changes"], 0);
        assert_eq!(described["silent"], false);
        assert_eq!(described["write_failed"], false);
        assert_eq!(described.get("on_complete"), None);
        assert_eq!(
            described.as_object().expect("an object").len(),
            12,
            "the sidecar carries no field the plan does not document"
        );
    }

    #[test]
    fn a_sidecar_written_under_a_hook_starts_out_pending() {
        let described = serde_json::to_value(sidecar(
            &recording(PathBuf::from("/tmp/x.aac.partial")),
            Path::new("/tmp/2026-08-30T14-32-05-thebrowser.m4a"),
            Some(OnComplete::Pending),
        ))
        .expect("serialize the sidecar");
        assert_eq!(
            described["on_complete"],
            serde_json::json!({"state": "pending"})
        );
        assert_eq!(
            described.as_object().expect("an object").len(),
            13,
            "the hook adds one field and nothing else"
        );
    }

    #[test]
    fn a_sidecar_lists_participant_tracks_from_the_folder_beside_it() {
        let mut recording = recording(PathBuf::from("/tmp/x.aac.partial"));
        recording.participants = vec![
            Participant {
                track: "101334367".to_owned(),
                name: Some("Ann".to_owned()),
                file: "101334367.m4a".to_owned(),
                offset_ms: 18_800,
                seconds: 473.7,
            },
            Participant {
                track: "3266070979".to_owned(),
                name: None,
                file: "3266070979.aac".to_owned(),
                offset_ms: -250,
                seconds: 227.8,
            },
        ];
        let described = serde_json::to_value(sidecar(
            &recording,
            Path::new("/tmp/2026-08-30T14-32-05-thebrowser.m4a"),
            None,
        ))
        .expect("serialize the sidecar");
        assert_eq!(
            described["participants"],
            serde_json::json!([
                {
                    "track": "101334367",
                    "name": "Ann",
                    "file": "2026-08-30T14-32-05-thebrowser.tracks/101334367.m4a",
                    "offset_ms": 18_800,
                    "seconds": 473.7,
                },
                {
                    "track": "3266070979",
                    "name": null,
                    "file": "2026-08-30T14-32-05-thebrowser.tracks/3266070979.aac",
                    "offset_ms": -250,
                    "seconds": 227.8,
                },
            ])
        );
        assert_eq!(
            described["file"], "2026-08-30T14-32-05-thebrowser.m4a",
            "the recording's own file is still the one the hook delivers"
        );
        assert_eq!(described.as_object().expect("an object").len(), 13);
    }

    #[test]
    fn the_tracks_folder_sits_beside_the_recording_under_its_stem() {
        assert_eq!(
            tracks_dir(Path::new("/r/2026-08-30T14-32-05-zoom-2.aac.partial")),
            Some(PathBuf::from("/r/2026-08-30T14-32-05-zoom-2.tracks"))
        );
        assert_eq!(tracks_dir(Path::new("/r/done.aac")), None);
    }

    #[test]
    fn a_delivery_state_survives_a_round_trip_through_json() {
        for state in [
            OnComplete::Pending,
            OnComplete::Done {
                at: "2026-09-02T16:21:03+02:00".to_owned(),
            },
        ] {
            let described = serde_json::to_string(&state).expect("serialize the state");
            assert_eq!(
                serde_json::from_str::<OnComplete>(&described).expect("read the state back"),
                state
            );
        }
    }

    #[test]
    fn a_silent_verdict_marks_the_sidecar_and_an_undecided_one_does_not() {
        let mut recording = recording(PathBuf::from("/tmp/x.aac.partial"));
        recording.verdict = Verdict::Silent;
        assert!(sidecar(&recording, Path::new("/tmp/x.m4a"), None).silent);
        recording.verdict = Verdict::Undecided;
        assert!(!sidecar(&recording, Path::new("/tmp/x.m4a"), None).silent);
    }

    #[test]
    fn a_writer_that_gave_up_marks_the_sidecar() {
        let mut recording = recording(PathBuf::from("/tmp/x.aac.partial"));
        recording.written = Written::Failed;
        assert!(
            sidecar(&recording, Path::new("/tmp/x.m4a"), None).write_failed,
            "a file the writer abandoned part way must not look complete"
        );
    }

    #[test]
    fn accepting_a_recording_renames_it_in_place_and_writes_the_sidecar_beside_it() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let partial = partial_path(dir.path(), &stem);
        fs::write(&partial, b"adts").expect("write the partial file");

        LocalFolder::new(None)
            .accept(recording(partial.clone()), Lease::Absent)
            .expect("accept the recording");

        assert!(!partial.exists(), "the .partial suffix is gone");
        let completed = dir.path().join(format!("{stem}.aac"));
        assert_eq!(fs::read(&completed).expect("the completed file"), b"adts");

        let sidecar = dir.path().join(format!("{stem}.json"));
        let described = fs::read_to_string(&sidecar).expect("the sidecar beside it");
        let described: serde_json::Value =
            serde_json::from_str(&described).expect("valid sidecar json");
        assert_eq!(described["duration_seconds"], 1830);
        assert_eq!(described["device_changes"], 1);
        assert_eq!(
            described["file"],
            format!("{stem}.aac"),
            "a recording the remux left alone is named as the aac it stayed"
        );

        let mode = fs::metadata(&sidecar)
            .expect("the sidecar")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "a sidecar names the meeting application and must not be readable by group or other"
        );
    }

    #[test]
    fn a_remuxed_recording_is_named_by_the_m4a_that_replaced_it() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let partial = partial_path(dir.path(), &stem);
        encode(&partial);

        LocalFolder::new(None)
            .accept(recording(partial), Lease::Absent)
            .expect("accept the recording");

        let described = fs::read_to_string(dir.path().join(format!("{stem}.json")))
            .expect("the sidecar beside it");
        let described: serde_json::Value =
            serde_json::from_str(&described).expect("valid sidecar json");
        assert_eq!(described["file"], format!("{stem}.m4a"));
        assert!(
            dir.path().join(format!("{stem}.m4a")).exists(),
            "the sidecar must name a file that is on disk"
        );
    }

    #[test]
    fn a_hooked_sink_marks_the_sidecar_pending_and_hands_over_its_path() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let partial = partial_path(dir.path(), &stem);
        fs::write(&partial, b"adts").expect("write the partial file");

        let (hook, delivered) = mpsc::channel();
        LocalFolder::new(Some(hook))
            .accept(recording(partial), Lease::Absent)
            .expect("accept the recording");

        let sidecar = dir.path().join(format!("{stem}.json"));
        assert_eq!(
            delivered
                .try_recv()
                .expect("the hook was handed the sidecar"),
            sidecar
        );
        let described = fs::read_to_string(&sidecar).expect("the sidecar beside it");
        let described: serde_json::Value =
            serde_json::from_str(&described).expect("valid sidecar json");
        assert_eq!(
            described["on_complete"],
            serde_json::json!({"state": "pending"}),
            "a recording is pending from the moment its sidecar exists"
        );
    }

    #[test]
    fn a_hook_that_is_gone_does_not_fail_the_recording() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let partial = partial_path(dir.path(), &stem);
        fs::write(&partial, b"adts").expect("write the partial file");

        let (hook, delivered) = mpsc::channel();
        drop(delivered);
        LocalFolder::new(Some(hook))
            .accept(recording(partial), Lease::Absent)
            .expect("a hook thread that ended must not lose the recording");

        assert!(dir.path().join(format!("{stem}.json")).exists());
    }

    #[test]
    fn a_path_without_the_partial_suffix_is_refused() {
        let dir = TempDir::new();
        let completed = dir.path().join("2026-08-30T14-32-05-zoom.aac");
        fs::write(&completed, b"adts").expect("write the file");
        let failure = LocalFolder::new(None)
            .accept(recording(completed.clone()), Lease::Absent)
            .expect_err("a completed file is not an in-progress recording");
        match failure {
            SinkError::NotPartial(path) => assert_eq!(path, completed),
            SinkError::Rename { path: _, source: _ }
            | SinkError::Describe { path: _, source: _ }
            | SinkError::Sidecar { path: _, source: _ }
            | SinkError::Leftover(_) => panic!("{failure}"),
        }
    }

    #[test]
    fn a_missing_partial_file_is_reported_as_a_rename_failure() {
        let dir = TempDir::new();
        let partial = partial_path(dir.path(), "2026-08-30T14-32-05-zoom");
        let failure = LocalFolder::new(None)
            .accept(recording(partial.clone()), Lease::Absent)
            .expect_err("nothing to rename");
        match failure {
            SinkError::Rename { path, source: _ } => assert_eq!(path, partial),
            SinkError::NotPartial(_)
            | SinkError::Describe { path: _, source: _ }
            | SinkError::Sidecar { path: _, source: _ }
            | SinkError::Leftover(_) => panic!("{failure}"),
        }
    }

    pub(super) fn names(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir).expect("the output directory") {
            let entry = entry.expect("an entry");
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        names
    }

    pub(super) fn described(dir: &Path, stem: &str) -> serde_json::Value {
        let described = fs::read(dir.join(format!("{stem}.json"))).expect("the sidecar");
        serde_json::from_slice(&described).expect("valid sidecar json")
    }

    #[test]
    fn a_normal_session_leaves_the_m4a_and_its_sidecar_and_nothing_else() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let (partial, lease) = claim(dir.path(), &stem);
        encode(&partial);

        LocalFolder::new(None)
            .accept(recording(partial), lease)
            .expect("accept the recording");

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.json"), format!("{stem}.m4a")]
        );
    }

    #[test]
    fn the_sidecar_of_a_normal_session_is_byte_for_byte_what_it_was() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let (partial, lease) = claim(dir.path(), &stem);
        encode(&partial);

        LocalFolder::new(None)
            .accept(recording(partial), lease)
            .expect("accept the recording");

        let offset = started_at().format("%:z");
        let expected = format!(
            r#"{{
  "file": "2026-08-30T14-32-05-thebrowser.m4a",
  "started_at": "2026-08-30T14:32:05{offset}",
  "ended_at": "2026-08-30T15:02:35{offset}",
  "duration_seconds": 1830,
  "bundle_id": "company.thebrowser.browser.helper",
  "label": "thebrowser",
  "sample_rate": 24000,
  "channels": 2,
  "device_changes": 1,
  "failed_device_changes": 0,
  "silent": false,
  "write_failed": false
}}"#
        );
        let written =
            fs::read_to_string(dir.path().join(format!("{stem}.json"))).expect("the sidecar");
        assert_eq!(written, expected);
    }

    #[test]
    fn a_sidecar_says_how_many_blocks_were_dropped() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let (partial, lease) = claim(dir.path(), &stem);
        encode(&partial);

        let recording = Recording {
            dropped_blocks: 3,
            ..recording(partial)
        };
        LocalFolder::new(None)
            .accept(recording, lease)
            .expect("accept the recording");

        assert_eq!(described(dir.path(), &stem)["dropped_blocks"], 3);
    }

    #[test]
    fn a_source_the_remux_refuses_is_kept_as_adts_without_a_half_made_m4a() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let (partial, lease) = claim(dir.path(), &stem);
        fs::write(&partial, b"adts").expect("write the partial file");

        LocalFolder::new(None)
            .accept(recording(partial), lease)
            .expect("accept the recording");

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.aac"), format!("{stem}.json")]
        );
        assert_eq!(described(dir.path(), &stem)["file"], format!("{stem}.aac"));
    }

    #[test]
    fn a_session_with_no_packets_is_kept_as_the_file_it_was() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let (partial, lease) = claim(dir.path(), &stem);
        let formats = Formats::new();
        let (_producer, consumer) = ring(16, 2048);
        let writer = writer::spawn(
            WriterSettings {
                path: partial.clone(),
                sample_rate: 24_000,
                bit_rate: 96_000,
                tee: None,
            },
            consumer,
            formats,
        );
        let Finished {
            error,
            verdict: _,
            flow: _,
            dropped_frames: _,
        } = writer.finish();
        assert_eq!(error, None);

        LocalFolder::new(None)
            .accept(recording(partial), lease)
            .expect("accept the recording");

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.aac"), format!("{stem}.json")]
        );
        assert_eq!(described(dir.path(), &stem)["file"], format!("{stem}.aac"));
    }

    #[test]
    fn a_cleanup_that_cannot_remove_the_source_keeps_the_start_record() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let (partial, lease) = claim(dir.path(), &stem);
        fs::remove_file(&partial).expect("give the source name up");
        fs::create_dir(&partial).expect("take the source name");
        fs::write(partial.join("held"), b"x").expect("fill it");
        dir.touch(&format!("{stem}.m4a"));
        dir.touch(&format!("{stem}.json"));

        assert_eq!(
            clean(dir.path(), &stem, Audio::M4a, &lease),
            Cleanup::Unfinished
        );

        assert!(dir.path().join(format!("{stem}.json")).exists());
        assert!(start_record_path(dir.path(), &stem).exists());
    }

    #[test]
    fn an_m4a_an_earlier_attempt_left_goes_when_the_remux_refuses_the_source() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let (partial, lease) = claim(dir.path(), &stem);
        fs::write(&partial, b"adts").expect("write the partial file");
        dir.touch(&format!("{stem}.m4a"));

        LocalFolder::new(None)
            .accept(recording(partial), lease)
            .expect("accept the recording");

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.aac"), format!("{stem}.json")]
        );
        assert_eq!(described(dir.path(), &stem)["file"], format!("{stem}.aac"));
    }

    #[test]
    fn a_missing_source_does_not_cost_an_m4a_already_promoted() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        dir.touch(&format!("{stem}.m4a"));

        LocalFolder::new(None)
            .accept(recording(partial_path(dir.path(), &stem)), Lease::Absent)
            .expect_err("nothing to complete");

        assert_eq!(names(dir.path()), vec![format!("{stem}.m4a")]);
    }

    #[test]
    fn a_session_with_an_absent_lease_completes_too() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let partial = partial_path(dir.path(), &stem);
        encode(&partial);

        LocalFolder::new(None)
            .accept(recording(partial), Lease::Absent)
            .expect("accept the recording");

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.json"), format!("{stem}.m4a")]
        );
    }

    #[test]
    fn a_failure_before_the_commit_leaves_the_source_and_the_start_record() {
        let dir = TempDir::new();
        let stem = file_stem(started_at(), "thebrowser");
        let (partial, lease) = claim(dir.path(), &stem);
        encode(&partial);
        fs::create_dir(staged_path(dir.path(), &stem)).expect("take the staged name");

        let failure = LocalFolder::new(None)
            .accept(recording(partial.clone()), lease)
            .expect_err("a sidecar that cannot be staged is not committed");

        match failure {
            SinkError::Sidecar { path, source: _ } => {
                assert_eq!(path, staged_path(dir.path(), &stem));
            }
            SinkError::NotPartial(_)
            | SinkError::Rename { path: _, source: _ }
            | SinkError::Describe { path: _, source: _ }
            | SinkError::Leftover(_) => panic!("{failure}"),
        }
        assert!(partial.exists());
        assert!(start_record_path(dir.path(), &stem).exists());
        assert!(!dir.path().join(format!("{stem}.json")).exists());
    }
}
