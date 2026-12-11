use std::fs;
use std::fs::{File, OpenOptions};
use std::io;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use chrono::{DateTime, Local};
use serde::Deserialize;
use tracing::{info, warn};

use super::{
    AUDIO_EXTENSION, Audio, Cleanup, Lease, LocalFolder, Locked, Origin, PARTIAL_EXTENSION,
    Recording, SIDECAR_EXTENSION, StartRecord, Step, audio_path, beside, clean, lacks_flock,
    m4a_partial_path, partial_path, regular_file, remove, staged_path, start_record_path,
};
use crate::capture::Verdict;
use crate::macos::{self, Lock};
use crate::remux::M4A_EXTENSION;
use crate::writer::Written;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Interrupted {
    started_at: DateTime<Local>,
    record: StartRecord,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Record {
    Empty,
    Unparsable,
    Valid(Interrupted),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Committed {
    Absent,
    Valid(Audio),
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Absent,
    Empty,
    Filled,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    record: Record,
    sidecar: Committed,
    source: Entry,
    adts: Entry,
    m4a: Entry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Obstacle {
    Record,
    Sidecar,
    Files,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Discard,
    Clean(Audio),
    Remux(Interrupted),
    Describe(Interrupted),
    Abandon,
    Leave(Obstacle),
}

fn decide(found: Found) -> Action {
    let Found {
        record,
        sidecar,
        source,
        adts,
        m4a,
    } = found;
    let interrupted = match record {
        Record::Empty => return Action::Discard,
        Record::Unparsable => return Action::Leave(Obstacle::Record),
        Record::Valid(interrupted) => interrupted,
    };
    match sidecar {
        Committed::Valid(audio) => return Action::Clean(audio),
        Committed::Invalid => return Action::Leave(Obstacle::Sidecar),
        Committed::Absent => {}
    }
    match source {
        Entry::Filled => match adts {
            Entry::Absent => Action::Remux(interrupted),
            Entry::Empty | Entry::Filled | Entry::Other => Action::Leave(Obstacle::Files),
        },
        Entry::Empty => match (adts, m4a) {
            (Entry::Absent, Entry::Absent) => Action::Abandon,
            (Entry::Absent, Entry::Empty | Entry::Filled | Entry::Other)
            | (Entry::Empty | Entry::Filled | Entry::Other, Entry::Absent)
            | (
                Entry::Empty | Entry::Filled | Entry::Other,
                Entry::Empty | Entry::Filled | Entry::Other,
            ) => Action::Leave(Obstacle::Files),
        },
        Entry::Absent => match m4a {
            Entry::Absent => match adts {
                Entry::Absent => Action::Abandon,
                Entry::Empty | Entry::Filled => Action::Describe(interrupted),
                Entry::Other => Action::Leave(Obstacle::Files),
            },
            Entry::Empty | Entry::Filled | Entry::Other => Action::Leave(Obstacle::Files),
        },
        Entry::Other => Action::Leave(Obstacle::Files),
    }
}

struct Listing {
    claimed: Vec<String>,
    recording: Vec<String>,
}

impl LocalFolder {
    /// recover completes every session in `dir` that was started and that nobody holds any more.
    pub fn recover(&self, dir: &Path, stop: impl Fn() -> bool) {
        let Some(Listing { claimed, recording }) = list(dir) else {
            return;
        };
        for stem in claimed {
            if stop() {
                return;
            }
            self.recover_session(dir, &stem);
        }
        report_unclaimed(dir, recording);
    }

    fn recover_session(&self, dir: &Path, stem: &str) {
        let path = start_record_path(dir, stem);
        let Some(record) = take(&path) else {
            return;
        };
        let Locked(file) = &record;
        let found = observe(dir, stem, file);
        let lease = Lease::Held {
            _record: record,
            path,
        };
        match decide(found) {
            Action::Discard => lease.discard(),
            Action::Clean(audio) => tidy(dir, stem, audio, &lease),
            Action::Remux(interrupted) => {
                self.resume(dir, stem, interrupted, Step::Promote, lease);
            }
            Action::Describe(interrupted) => {
                self.resume(dir, stem, interrupted, Step::Publish, lease);
            }
            Action::Abandon => {
                info!("{stem} was interrupted before anything was recorded");
                tidy(dir, stem, Audio::M4a, &lease);
            }
            Action::Leave(obstacle) => {
                let reason = match obstacle {
                    Obstacle::Record => "its start record cannot be read",
                    Obstacle::Sidecar => "its sidecar does not name its recording",
                    Obstacle::Files => "its files are in a state mimi does not leave behind",
                };
                warn!("{stem} in {} is left alone: {reason}", dir.display());
            }
        }
    }

    fn resume(&self, dir: &Path, stem: &str, interrupted: Interrupted, step: Step, lease: Lease) {
        let source = match step {
            Step::Promote => partial_path(dir, stem),
            Step::Publish => audio_path(dir, stem, Audio::Adts),
        };
        let ended_at = match fs::symlink_metadata(&source).and_then(|found| found.modified()) {
            Ok(modified) => DateTime::<Local>::from(modified),
            Err(failure) => {
                warn!("{} could not be looked at: {failure}", source.display());
                return;
            }
        };
        remove(&m4a_partial_path(dir, stem));
        remove(&staged_path(dir, stem));

        let Interrupted { started_at, record } = interrupted;
        let StartRecord {
            started_at: _,
            bundle_id,
            label,
            sample_rate,
            channels,
            hook,
        } = record;
        let recording = Recording {
            partial: partial_path(dir, stem),
            started_at,
            ended_at,
            bundle_id,
            label,
            sample_rate,
            channels,
            device_changes: 0,
            failed_device_changes: 0,
            verdict: Verdict::Undecided,
            written: Written::Failed,
            dropped_blocks: 0,
            origin: Origin::Recovery,
            participants: Vec::new(),
        };
        match self.complete(&recording, lease, step, hook) {
            Ok(()) => info!("{stem} was recovered after an interrupted session"),
            Err(failure) => warn!("{stem} could not be recovered: {failure}"),
        }
    }
}

fn tidy(dir: &Path, stem: &str, audio: Audio, lease: &Lease) {
    match clean(dir, stem, audio, lease) {
        Cleanup::Finished => {}
        Cleanup::Unfinished => warn!(
            "what an interrupted session left of {stem} in {} could not all be removed",
            dir.display()
        ),
    }
}

fn list(dir: &Path) -> Option<Listing> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => return None,
        Err(failure) => {
            warn!(
                "{} could not be read for interrupted sessions: {failure}",
                dir.display()
            );
            return None;
        }
    };

    let record_suffix = format!(".{SIDECAR_EXTENSION}.{PARTIAL_EXTENSION}");
    let source_suffix = format!(".{AUDIO_EXTENSION}.{PARTIAL_EXTENSION}");
    let mut claimed = Vec::new();
    let mut recording = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(stem) = name.strip_suffix(&record_suffix) {
            claimed.push(stem.to_owned());
        }
        if let Some(stem) = name.strip_suffix(&source_suffix) {
            recording.push(stem.to_owned());
        }
    }
    claimed.sort();
    recording.sort();
    Some(Listing { claimed, recording })
}

fn unclaimed(dir: &Path, recording: Vec<String>) -> Vec<String> {
    let mut unclaimed = Vec::new();
    for stem in recording {
        // The record is looked for first: a session that is committing removes its source before
        // its record, so the other order would report a recording that has just completed.
        let record = entry(&start_record_path(dir, &stem));
        let source = partial_path(dir, &stem);
        // A file system without flock keeps the empty record its failed open created.
        match (record, entry(&source)) {
            (Entry::Absent, Entry::Empty | Entry::Filled | Entry::Other)
            | (Entry::Empty, Entry::Filled) => unclaimed.push(source.display().to_string()),
            (Entry::Absent, Entry::Absent)
            | (Entry::Empty, Entry::Absent | Entry::Empty | Entry::Other)
            | (
                Entry::Filled | Entry::Other,
                Entry::Absent | Entry::Empty | Entry::Filled | Entry::Other,
            ) => {}
        }
    }
    unclaimed
}

fn report_unclaimed(dir: &Path, recording: Vec<String>) {
    let unclaimed = unclaimed(dir, recording);
    if !unclaimed.is_empty() {
        warn!(
            "left alone, with no start record to complete them from: {}",
            unclaimed.join(", ")
        );
    }
}

fn take(path: &Path) -> Option<Locked> {
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match opened {
        Ok(file) => file,
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => return None,
        Err(failure) => {
            warn!("{} could not be opened: {failure}", path.display());
            return None;
        }
    };
    let held = match file.metadata() {
        Ok(held) => held,
        Err(failure) => {
            warn!("{} could not be looked at: {failure}", path.display());
            return None;
        }
    };
    if !held.is_file() {
        warn!("{} is not a start record mimi wrote", path.display());
        return None;
    }
    match macos::try_lock(&file) {
        Lock::Taken => {}
        Lock::HeldByAnother => return None,
        Lock::Failed(code) => {
            if !lacks_flock(&io::Error::from_raw_os_error(code)) {
                warn!("{} could not be locked: error {code}", path.display());
            }
            return None;
        }
    }
    let Ok(named) = fs::symlink_metadata(path) else {
        return None;
    };
    if named.dev() != held.dev() || named.ino() != held.ino() {
        return None;
    }
    Some(Locked(file))
}

fn observe(dir: &Path, stem: &str, file: &File) -> Found {
    Found {
        record: read_record(file),
        sidecar: committed(&dir.join(format!("{stem}.{SIDECAR_EXTENSION}"))),
        source: entry(&partial_path(dir, stem)),
        adts: entry(&audio_path(dir, stem, Audio::Adts)),
        m4a: entry(&audio_path(dir, stem, Audio::M4a)),
    }
}

fn read_record(mut file: &File) -> Record {
    let mut described = Vec::new();
    if let Err(failure) = file.read_to_end(&mut described) {
        warn!("a start record could not be read: {failure}");
        return Record::Unparsable;
    }
    if described.is_empty() {
        return Record::Empty;
    }
    let Ok(record) = serde_json::from_slice::<StartRecord>(&described) else {
        return Record::Unparsable;
    };
    let Ok(started_at) = DateTime::parse_from_rfc3339(&record.started_at) else {
        return Record::Unparsable;
    };
    Record::Valid(Interrupted {
        started_at: started_at.with_timezone(&Local),
        record,
    })
}

#[derive(Deserialize)]
struct Named {
    file: String,
}

fn committed(sidecar: &Path) -> Committed {
    match entry(sidecar) {
        Entry::Absent => return Committed::Absent,
        Entry::Empty | Entry::Other => return Committed::Invalid,
        Entry::Filled => {}
    }
    let Ok(described) = fs::read(sidecar) else {
        return Committed::Invalid;
    };
    let Ok(Named { file }) = serde_json::from_slice(&described) else {
        return Committed::Invalid;
    };
    let Some(recording) = beside(sidecar, &file) else {
        return Committed::Invalid;
    };
    let Ok(true) = regular_file(&recording) else {
        return Committed::Invalid;
    };
    if recording
        .extension()
        .is_some_and(|found| found == M4A_EXTENSION)
    {
        return Committed::Valid(Audio::M4a);
    }
    Committed::Valid(Audio::Adts)
}

fn entry(path: &Path) -> Entry {
    let found = match fs::symlink_metadata(path) {
        Ok(found) => found,
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => return Entry::Absent,
        Err(failure) => {
            warn!("{} could not be looked at: {failure}", path.display());
            return Entry::Other;
        }
    };
    if !found.is_file() {
        return Entry::Other;
    }
    if found.len() == 0 {
        return Entry::Empty;
    }
    Entry::Filled
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use chrono::SecondsFormat;

    use super::*;
    use crate::hook;
    use crate::sink::tests::{
        TempDir, claim, described, encode, names, recording, start_record, started_at,
    };
    use crate::sink::{CompletionHook, Locks, Sink, SinkError, file_stem, open_leased, reserve};

    fn interrupted() -> Interrupted {
        Interrupted {
            started_at: started_at(),
            record: start_record(),
        }
    }

    fn found(sidecar: Committed, source: Entry, adts: Entry, m4a: Entry) -> Found {
        Found {
            record: Record::Valid(interrupted()),
            sidecar,
            source,
            adts,
            m4a,
        }
    }

    const ENTRIES: [Entry; 4] = [Entry::Absent, Entry::Empty, Entry::Filled, Entry::Other];

    #[test]
    fn an_empty_record_is_discarded_whatever_else_is_there() {
        let mut state = found(
            Committed::Invalid,
            Entry::Filled,
            Entry::Other,
            Entry::Filled,
        );
        state.record = Record::Empty;
        assert_eq!(decide(state), Action::Discard);
    }

    #[test]
    fn an_unparsable_record_leaves_everything() {
        let mut state = found(
            Committed::Valid(Audio::M4a),
            Entry::Filled,
            Entry::Absent,
            Entry::Filled,
        );
        state.record = Record::Unparsable;
        assert_eq!(decide(state), Action::Leave(Obstacle::Record));
    }

    #[test]
    fn a_valid_sidecar_means_only_cleanup_is_left() {
        for audio in [Audio::M4a, Audio::Adts] {
            let state = found(
                Committed::Valid(audio),
                Entry::Filled,
                Entry::Filled,
                Entry::Filled,
            );
            assert_eq!(decide(state), Action::Clean(audio));
        }
    }

    #[test]
    fn an_invalid_sidecar_leaves_everything() {
        let state = found(
            Committed::Invalid,
            Entry::Filled,
            Entry::Absent,
            Entry::Absent,
        );
        assert_eq!(decide(state), Action::Leave(Obstacle::Sidecar));
    }

    #[test]
    fn a_source_with_audio_in_it_is_remuxed() {
        for m4a in ENTRIES {
            let state = found(Committed::Absent, Entry::Filled, Entry::Absent, m4a);
            assert_eq!(decide(state), Action::Remux(interrupted()), "{m4a:?}");
        }
    }

    #[test]
    fn an_empty_source_alone_means_nothing_was_recorded() {
        let state = found(
            Committed::Absent,
            Entry::Empty,
            Entry::Absent,
            Entry::Absent,
        );
        assert_eq!(decide(state), Action::Abandon);
    }

    #[test]
    fn a_renamed_adts_without_a_sidecar_is_described() {
        for adts in [Entry::Empty, Entry::Filled] {
            let state = found(Committed::Absent, Entry::Absent, adts, Entry::Absent);
            assert_eq!(decide(state), Action::Describe(interrupted()), "{adts:?}");
        }
    }

    #[test]
    fn a_record_with_no_files_at_all_is_abandoned() {
        let state = found(
            Committed::Absent,
            Entry::Absent,
            Entry::Absent,
            Entry::Absent,
        );
        assert_eq!(decide(state), Action::Abandon);
    }

    #[test]
    fn a_combination_the_commit_order_does_not_produce_leaves_everything() {
        for (source, adts, m4a) in [
            (Entry::Filled, Entry::Filled, Entry::Absent),
            (Entry::Empty, Entry::Absent, Entry::Filled),
            (Entry::Empty, Entry::Filled, Entry::Absent),
            (Entry::Absent, Entry::Absent, Entry::Filled),
            (Entry::Absent, Entry::Filled, Entry::Filled),
            (Entry::Absent, Entry::Other, Entry::Absent),
            (Entry::Other, Entry::Absent, Entry::Absent),
        ] {
            let state = found(Committed::Absent, source, adts, m4a);
            assert_eq!(
                decide(state),
                Action::Leave(Obstacle::Files),
                "{source:?} {adts:?} {m4a:?}"
            );
        }
    }

    fn stem() -> String {
        file_stem(started_at(), "zoom")
    }

    fn abandon(dir: &TempDir, stem: &str) -> PathBuf {
        let (partial, lease) = claim(dir.path(), stem);
        drop(lease);
        partial
    }

    fn recover(dir: &TempDir) {
        LocalFolder::new(None).recover(dir.path(), || false);
    }

    fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut contents = Vec::new();
        for name in names(dir) {
            let bytes = fs::read(dir.join(&name)).expect("a file");
            contents.push((name, bytes));
        }
        contents
    }

    fn set_modified(path: &Path, at: SystemTime) {
        File::options()
            .write(true)
            .open(path)
            .expect("open the source")
            .set_modified(at)
            .expect("set the modification time");
    }

    #[test]
    fn a_dead_session_is_completed_and_says_so() {
        let dir = TempDir::new();
        let stem = stem();
        let partial = abandon(&dir, &stem);
        encode(&partial);
        let ended = UNIX_EPOCH + Duration::from_secs(1_790_000_000);
        set_modified(&partial, ended);
        let (sender, delivered) = mpsc::channel();

        LocalFolder::new(Some(sender)).recover(dir.path(), || false);

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.json"), format!("{stem}.m4a")]
        );
        let sidecar = described(dir.path(), &stem);
        assert_eq!(sidecar["recovered"], true);
        assert_eq!(sidecar["write_failed"], true);
        assert_eq!(sidecar["silent"], false);
        assert_eq!(sidecar["device_changes"], 0);
        assert_eq!(sidecar.get("dropped_blocks"), None);
        assert_eq!(sidecar["label"], "zoom");
        assert_eq!(
            sidecar["ended_at"],
            DateTime::<Local>::from(ended).to_rfc3339_opts(SecondsFormat::Secs, false)
        );
        let path = dir.path().join(format!("{stem}.json"));
        assert_eq!(delivered.try_recv().expect("the hook was told"), path);
        let jobs = hook::scan(dir.path());
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].sidecar, path);
    }

    #[test]
    fn a_recovered_recording_is_published_only_when_a_hook_was_and_is_configured() {
        for (then, now, publishes) in [
            (CompletionHook::Configured, CompletionHook::Configured, true),
            (CompletionHook::Configured, CompletionHook::Absent, false),
            (CompletionHook::Absent, CompletionHook::Configured, false),
            (CompletionHook::Absent, CompletionHook::Absent, false),
        ] {
            let dir = TempDir::new();
            let stem = stem();
            let record = StartRecord {
                hook: then,
                ..start_record()
            };
            let (partial, lease) = reserve(
                dir.path(),
                stem.clone(),
                &record,
                &mut Locks::Assumed,
                open_leased,
            )
            .expect("reserve the stem");
            drop(lease);
            encode(&partial);
            let (sender, delivered) = mpsc::channel();
            let sink = match now {
                CompletionHook::Configured => LocalFolder::new(Some(sender)),
                CompletionHook::Absent => LocalFolder::new(None),
            };

            sink.recover(dir.path(), || false);

            let sidecar = described(dir.path(), &stem);
            assert_eq!(
                sidecar.get("on_complete").is_some(),
                publishes,
                "{then:?} then, {now:?} now"
            );
            assert_eq!(
                delivered.try_recv().is_ok(),
                publishes,
                "{then:?} then, {now:?} now"
            );
        }
    }

    #[test]
    fn an_empty_record_goes_and_nothing_else_does() {
        let dir = TempDir::new();
        let stem = stem();
        fs::write(start_record_path(dir.path(), &stem), b"").expect("an empty record");
        dir.touch(&format!("{stem}.aac.partial"));

        recover(&dir);

        assert_eq!(names(dir.path()), vec![format!("{stem}.aac.partial")]);
    }

    #[test]
    fn a_session_that_recorded_nothing_leaves_nothing() {
        let dir = TempDir::new();
        let stem = stem();
        abandon(&dir, &stem);
        dir.touch(&format!("{stem}.json.staged"));

        recover(&dir);

        assert_eq!(names(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn a_record_whose_files_are_gone_goes_too() {
        let dir = TempDir::new();
        let stem = stem();
        let partial = abandon(&dir, &stem);
        fs::remove_file(partial).expect("remove the source");
        dir.touch(&format!("{stem}.m4a.partial"));

        recover(&dir);

        assert_eq!(names(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn a_renamed_adts_gets_its_sidecar() {
        let dir = TempDir::new();
        let stem = stem();
        let partial = abandon(&dir, &stem);
        fs::write(&partial, b"adts").expect("write the source");
        fs::rename(&partial, dir.path().join(format!("{stem}.aac"))).expect("rename");
        dir.touch(&format!("{stem}.json.staged"));

        recover(&dir);

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.aac"), format!("{stem}.json")]
        );
        assert_eq!(described(dir.path(), &stem)["file"], format!("{stem}.aac"));
        assert_eq!(described(dir.path(), &stem)["recovered"], true);
    }

    #[test]
    fn a_committed_session_is_cleaned_without_a_new_sidecar_or_a_second_delivery() {
        let dir = TempDir::new();
        let stem = stem();
        abandon(&dir, &stem);
        dir.touch(&format!("{stem}.m4a"));
        dir.touch(&format!("{stem}.m4a.partial"));
        dir.touch(&format!("{stem}.json.staged"));
        let sidecar = dir.path().join(format!("{stem}.json"));
        let written = format!(r#"{{"file":"{stem}.m4a","on_complete":{{"state":"pending"}}}}"#);
        fs::write(&sidecar, &written).expect("write the sidecar");
        let (sender, delivered) = mpsc::channel();

        LocalFolder::new(Some(sender)).recover(dir.path(), || false);

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.json"), format!("{stem}.m4a")]
        );
        assert_eq!(fs::read_to_string(&sidecar).expect("the sidecar"), written);
        assert!(delivered.try_recv().is_err());
    }

    #[test]
    fn a_committed_adts_keeps_whatever_else_holds_the_source_name() {
        let dir = TempDir::new();
        let stem = stem();
        abandon(&dir, &stem);
        dir.touch(&format!("{stem}.aac"));
        fs::write(
            dir.path().join(format!("{stem}.json")),
            format!(r#"{{"file":"{stem}.aac"}}"#),
        )
        .expect("write the sidecar");

        recover(&dir);

        assert_eq!(
            names(dir.path()),
            vec![
                format!("{stem}.aac"),
                format!("{stem}.aac.partial"),
                format!("{stem}.json")
            ]
        );
    }

    #[test]
    fn states_that_cannot_be_judged_are_left_as_they_were() {
        let valid = serde_json::to_vec(&start_record()).expect("describe the record");
        for (record, sidecar) in [
            (b"not json".to_vec(), None),
            (valid, Some(r#"{"file":"../elsewhere.m4a"}"#)),
        ] {
            let dir = TempDir::new();
            let stem = stem();
            fs::write(start_record_path(dir.path(), &stem), &record).expect("write the record");
            dir.touch(&format!("{stem}.aac.partial"));
            if let Some(sidecar) = sidecar {
                fs::write(dir.path().join(format!("{stem}.json")), sidecar)
                    .expect("write the sidecar");
            }
            let before = contents(dir.path());

            recover(&dir);

            assert_eq!(contents(dir.path()), before);
        }
    }

    fn fail_before_the_commit(dir: &TempDir, stem: &str) -> PathBuf {
        let (partial, lease) = claim(dir.path(), stem);
        encode(&partial);
        fs::create_dir(staged_path(dir.path(), stem)).expect("take the staged name");
        let failure = LocalFolder::new(None)
            .accept(recording(partial.clone()), lease)
            .expect_err("the sidecar cannot be staged");
        match failure {
            SinkError::Sidecar { path: _, source: _ } => {}
            SinkError::NotPartial(_)
            | SinkError::Rename { path: _, source: _ }
            | SinkError::Describe { path: _, source: _ }
            | SinkError::Leftover(_) => panic!("{failure}"),
        }
        assert!(dir.path().join(format!("{stem}.m4a")).exists());
        fs::remove_dir(staged_path(dir.path(), stem)).expect("free the staged name");
        partial
    }

    #[test]
    fn a_failed_first_attempt_is_completed_with_one_audio_file() {
        let dir = TempDir::new();
        let stem = stem();
        fail_before_the_commit(&dir, &stem);

        recover(&dir);

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.json"), format!("{stem}.m4a")]
        );
    }

    #[test]
    fn a_failed_first_attempt_whose_source_the_remux_now_refuses_ends_as_adts_alone() {
        let dir = TempDir::new();
        let stem = stem();
        let partial = fail_before_the_commit(&dir, &stem);
        fs::write(&partial, b"adts").expect("replace the source");

        recover(&dir);

        assert_eq!(
            names(dir.path()),
            vec![format!("{stem}.aac"), format!("{stem}.json")]
        );
    }

    #[test]
    fn a_session_whose_lease_is_held_is_not_touched() {
        let dir = TempDir::new();
        let stem = stem();
        let (partial, _lease) = claim(dir.path(), &stem);
        encode(&partial);
        let before = contents(dir.path());

        recover(&dir);

        assert_eq!(contents(dir.path()), before);
    }

    #[test]
    fn an_audio_file_without_a_start_record_is_not_touched() {
        let dir = TempDir::new();
        let partial = partial_path(dir.path(), &stem());
        encode(&partial);
        let before = contents(dir.path());

        recover(&dir);

        assert_eq!(contents(dir.path()), before);
    }

    #[test]
    fn a_stop_ends_the_walk_before_the_next_start_record() {
        let dir = TempDir::new();
        let first = file_stem(started_at(), "a");
        let second = file_stem(started_at(), "b");
        abandon(&dir, &first);
        abandon(&dir, &second);
        let asked = Cell::new(0);

        LocalFolder::new(None).recover(dir.path(), || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        });

        assert_eq!(
            names(dir.path()),
            vec![
                format!("{second}.aac.partial"),
                format!("{second}.json.partial")
            ]
        );
    }

    #[test]
    fn a_directory_that_does_not_exist_has_nothing_to_recover() {
        let dir = TempDir::new();
        let missing = dir.path().join("missing");

        LocalFolder::new(None).recover(&missing, || false);

        assert!(!missing.exists());
    }

    #[test]
    fn a_source_is_unclaimed_without_a_record_or_beside_the_one_a_failed_lock_left() {
        let dir = TempDir::new();
        for (stem, record, source) in [
            ("bare", None, "x"),
            ("unlockable", Some(""), "x"),
            ("claiming", Some(""), ""),
            ("claimed", Some("{}"), "x"),
        ] {
            if let Some(record) = record {
                fs::write(start_record_path(dir.path(), stem), record).expect("the record");
            }
            fs::write(partial_path(dir.path(), stem), source).expect("the source");
        }
        let mut stems = Vec::new();
        for stem in ["bare", "claimed", "claiming", "gone", "unlockable"] {
            stems.push(stem.to_owned());
        }

        assert_eq!(
            unclaimed(dir.path(), stems),
            [
                partial_path(dir.path(), "bare").display().to_string(),
                partial_path(dir.path(), "unlockable").display().to_string(),
            ]
        );
    }

    #[test]
    fn a_start_record_name_that_is_not_a_file_is_passed_over_without_waiting() {
        let dir = TempDir::new();
        let pipe = start_record_path(dir.path(), "pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("run mkfifo").success());
        let folder = start_record_path(dir.path(), "folder");
        fs::create_dir(&folder).expect("a directory in the way");
        dir.touch("pipe.aac.partial");
        dir.touch("folder.aac.partial");
        let before = names(dir.path());

        LocalFolder::new(None).recover(dir.path(), || false);

        assert_eq!(names(dir.path()), before);
    }

    #[test]
    fn a_second_recovery_changes_nothing() {
        let dir = TempDir::new();
        let stem = stem();
        let partial = abandon(&dir, &stem);
        encode(&partial);
        recover(&dir);
        let after_the_first = contents(dir.path());

        recover(&dir);

        assert_eq!(contents(dir.path()), after_the_first);
    }
}
