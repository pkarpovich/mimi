use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use speech_protocol::{Rate, millis};
use thiserror::Error;

use crate::monitor::{Event, Lane};

/// TRANSCRIPT_MAX is the size a transcript may reach before its `end` line.
pub const TRANSCRIPT_MAX: u64 = 64 * 1024 * 1024;

const TRANSCRIPT_MODE: u32 = 0o600;
const PARTIAL_SUFFIX: &str = ".aac.partial";

/// Reason is why a transcript does not cover its recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Reason {
    #[serde(rename = "no audio")]
    NoAudio,
    #[serde(rename = "audio lost")]
    AudioLost,
    #[serde(rename = "unsupported rate")]
    UnsupportedRate,
    #[serde(rename = "recording failed")]
    RecordingFailed,
    #[serde(rename = "worker not started")]
    WorkerNotStarted,
    #[serde(rename = "no model")]
    NoModel,
    #[serde(rename = "worker exited")]
    WorkerExited,
    #[serde(rename = "worker stalled")]
    WorkerStalled,
    #[serde(rename = "worker broke the protocol")]
    ProtocolBroken,
    #[serde(rename = "not ready in time")]
    NotReady,
    #[serde(rename = "not finished in time")]
    NotFinished,
    #[serde(rename = "shutdown")]
    Shutdown,
    #[serde(rename = "superseded")]
    Superseded,
    #[serde(rename = "transcript too large")]
    TooLarge,
    #[serde(rename = "transcript not writable")]
    NotWritable,
}

/// Outcome is how a transcript ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", content = "reason", rename_all = "lowercase")]
pub enum Outcome {
    Complete,
    Incomplete(Reason),
}

/// TranscriptLine is one JSON object of a transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TranscriptLine {
    Start {
        started_at: String,
        lanes: [Lane; 2],
    },
    Ready {
        engine: String,
        rate: u32,
    },
    Phrase {
        lane: Lane,
        id: u64,
        start_ms: u64,
        end_ms: u64,
        text: String,
    },
    Gap {
        start_ms: u64,
        end_ms: u64,
    },
    End(Outcome),
}

impl TranscriptLine {
    /// heard is the line an event of the worker becomes; `bye` becomes none.
    pub fn heard(event: Event, rate: Rate) -> Option<Self> {
        let rate = rate.get();
        match event {
            Event::Ready { engine } => Some(Self::Ready { engine, rate }),
            Event::Phrase {
                lane,
                id,
                start,
                end,
                text,
            } => Some(Self::Phrase {
                lane,
                id,
                start_ms: millis(start, rate)?,
                end_ms: millis(end, rate)?,
                text,
            }),
            Event::Gap { start, end } => Some(Self::Gap {
                start_ms: millis(start, rate)?,
                end_ms: millis(end, rate)?,
            }),
            Event::Bye => None,
        }
    }
}

#[derive(Debug, Error)]
pub enum TranscriptError {
    #[error("{} is not the partial file of a recording", .0.display())]
    NotAPartial(PathBuf),
    #[error("the transcript cannot be created: {0}")]
    Create(io::Error),
    #[error("a transcript line cannot be encoded: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("the transcript cannot be written: {0}")]
    Write(io::Error),
    #[error("the transcript would pass {0} bytes")]
    TooLarge(u64),
}

/// Transcript is the `<stem>.live.jsonl` file beside a recording.
#[derive(Debug)]
pub struct Transcript {
    file: File,
    size: u64,
    limit: u64,
}

impl Transcript {
    /// create makes the transcript of the recording at `partial` and writes its `start` line.
    pub fn create(partial: &Path, started_at: String) -> Result<Self, TranscriptError> {
        let path = beside(partial)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(TRANSCRIPT_MODE)
            .open(path)
            .map_err(TranscriptError::Create)?;
        let mut transcript = Self {
            file,
            size: 0,
            limit: TRANSCRIPT_MAX,
        };
        transcript.write(&TranscriptLine::Start {
            started_at,
            lanes: [Lane::Microphone, Lane::System],
        })?;
        Ok(transcript)
    }

    /// write appends one line, refusing any but `end` that would pass the limit.
    pub fn write(&mut self, line: &TranscriptLine) -> Result<(), TranscriptError> {
        let mut text = serde_json::to_vec(line)?;
        text.push(b'\n');
        let size = self
            .size
            .saturating_add(u64::try_from(text.len()).unwrap_or(u64::MAX));
        match line {
            TranscriptLine::Start {
                started_at: _,
                lanes: _,
            }
            | TranscriptLine::Ready { engine: _, rate: _ }
            | TranscriptLine::Phrase {
                lane: _,
                id: _,
                start_ms: _,
                end_ms: _,
                text: _,
            }
            | TranscriptLine::Gap {
                start_ms: _,
                end_ms: _,
            } => {
                if size > self.limit {
                    return Err(TranscriptError::TooLarge(self.limit));
                }
            }
            TranscriptLine::End(_) => {}
        }
        self.file.write_all(&text).map_err(TranscriptError::Write)?;
        self.file.flush().map_err(TranscriptError::Write)?;
        self.size = size;
        Ok(())
    }
}

fn beside(partial: &Path) -> Result<PathBuf, TranscriptError> {
    let Some(name) = partial.file_name().and_then(|name| name.to_str()) else {
        return Err(TranscriptError::NotAPartial(partial.to_path_buf()));
    };
    let Some(stem) = name.strip_suffix(PARTIAL_SUFFIX) else {
        return Err(TranscriptError::NotAPartial(partial.to_path_buf()));
    };
    Ok(partial.with_file_name(format!("{stem}.live.jsonl")))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const STARTED_AT: &str = "2026-12-10T14:32:05+01:00";
    const START: &str = "{\"kind\":\"start\",\"started_at\":\"2026-12-10T14:32:05+01:00\",\"lanes\":[\"microphone\",\"system\"]}\n";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("speech-host-{}-{name}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn partial(&self) -> PathBuf {
            self.0.join("meeting.v2.aac.partial")
        }

        fn transcript(&self) -> PathBuf {
            self.0.join("meeting.v2.live.jsonl")
        }

        fn read(&self) -> String {
            fs::read_to_string(self.transcript()).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn json(line: &TranscriptLine) -> String {
        serde_json::to_string(line).unwrap()
    }

    #[test]
    fn a_missing_model_is_spelled_no_model() {
        let line = TranscriptLine::End(Outcome::Incomplete(Reason::NoModel));

        assert_eq!(
            json(&line),
            r#"{"kind":"end","outcome":"incomplete","reason":"no model"}"#
        );
    }

    fn heard(event: Event, hz: u32) -> Option<String> {
        let line = TranscriptLine::heard(event, Rate::new(hz).unwrap())?;
        Some(json(&line))
    }

    fn gap(start_ms: u64) -> TranscriptLine {
        TranscriptLine::Gap {
            start_ms,
            end_ms: start_ms + 1,
        }
    }

    #[test]
    fn start_line_is_golden() {
        let line = TranscriptLine::Start {
            started_at: STARTED_AT.to_string(),
            lanes: [Lane::Microphone, Lane::System],
        };
        assert_eq!(format!("{}\n", json(&line)), START);
    }

    #[test]
    fn ready_line_carries_the_rate() {
        let event = Event::Ready {
            engine: "inert".to_string(),
        };
        assert_eq!(
            heard(event, 24_000).as_deref(),
            Some(r#"{"kind":"ready","engine":"inert","rate":24000}"#)
        );
    }

    #[test]
    fn phrase_lines_count_milliseconds_at_the_rate() {
        let phrase = |lane| Event::Phrase {
            lane,
            id: 7,
            start: 36_000,
            end: 88_199,
            text: "say \"hi\"\n".to_string(),
        };
        assert_eq!(
            heard(phrase(Lane::Microphone), 24_000).as_deref(),
            Some(
                r#"{"kind":"phrase","lane":"microphone","id":7,"start_ms":1500,"end_ms":3674,"text":"say \"hi\"\n"}"#
            )
        );
        assert_eq!(
            heard(phrase(Lane::System), 44_100).as_deref(),
            Some(
                r#"{"kind":"phrase","lane":"system","id":7,"start_ms":816,"end_ms":1999,"text":"say \"hi\"\n"}"#
            )
        );
    }

    #[test]
    fn gap_lines_count_milliseconds_at_the_rate() {
        let event = Event::Gap {
            start: 44_100,
            end: 66_150,
        };
        assert_eq!(
            heard(event.clone(), 24_000).as_deref(),
            Some(r#"{"kind":"gap","start_ms":1837,"end_ms":2756}"#)
        );
        assert_eq!(
            heard(event, 44_100).as_deref(),
            Some(r#"{"kind":"gap","start_ms":1000,"end_ms":1500}"#)
        );
    }

    #[test]
    fn bye_becomes_no_line() {
        assert_eq!(heard(Event::Bye, 24_000), None);
    }

    #[test]
    fn complete_end_line_has_no_reason() {
        assert_eq!(
            json(&TranscriptLine::End(Outcome::Complete)),
            r#"{"kind":"end","outcome":"complete"}"#
        );
    }

    #[test]
    fn incomplete_end_lines_name_their_reason() {
        let reasons = [
            (Reason::NoAudio, "no audio"),
            (Reason::AudioLost, "audio lost"),
            (Reason::UnsupportedRate, "unsupported rate"),
            (Reason::RecordingFailed, "recording failed"),
            (Reason::WorkerNotStarted, "worker not started"),
            (Reason::WorkerExited, "worker exited"),
            (Reason::WorkerStalled, "worker stalled"),
            (Reason::ProtocolBroken, "worker broke the protocol"),
            (Reason::NotReady, "not ready in time"),
            (Reason::NotFinished, "not finished in time"),
            (Reason::Shutdown, "shutdown"),
            (Reason::Superseded, "superseded"),
            (Reason::TooLarge, "transcript too large"),
            (Reason::NotWritable, "transcript not writable"),
        ];
        for (reason, name) in reasons {
            assert_eq!(
                json(&TranscriptLine::End(Outcome::Incomplete(reason))),
                format!(r#"{{"kind":"end","outcome":"incomplete","reason":"{name}"}}"#)
            );
        }
    }

    #[test]
    fn a_new_transcript_is_private_and_starts_with_the_start_line() {
        let dir = TempDir::new("create");
        let _transcript = Transcript::create(&dir.partial(), STARTED_AT.to_string()).unwrap();
        let mode = fs::metadata(dir.transcript()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(dir.read(), START);
    }

    #[test]
    fn a_taken_name_is_refused_and_left_alone() {
        let dir = TempDir::new("taken");
        fs::write(dir.transcript(), "somebody else's").unwrap();
        let refused = Transcript::create(&dir.partial(), STARTED_AT.to_string());
        let Err(TranscriptError::Create(error)) = refused else {
            panic!("expected a refused creation, got {refused:?}");
        };
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(dir.read(), "somebody else's");
    }

    #[test]
    fn a_path_that_is_not_a_partial_is_refused() {
        let refused = Transcript::create(Path::new("/tmp/meeting.aac"), STARTED_AT.to_string());
        let Err(TranscriptError::NotAPartial(path)) = refused else {
            panic!("expected a refused path, got {refused:?}");
        };
        assert_eq!(path, Path::new("/tmp/meeting.aac"));
    }

    #[test]
    fn the_limit_refuses_a_line_and_still_takes_the_end() {
        let dir = TempDir::new("limit");
        let mut transcript = Transcript::create(&dir.partial(), STARTED_AT.to_string()).unwrap();
        let first = format!("{}\n", json(&gap(1)));
        transcript.limit = u64::try_from(START.len() + first.len()).unwrap();
        transcript.write(&gap(1)).unwrap();
        let refused = transcript.write(&gap(2));
        let Err(TranscriptError::TooLarge(limit)) = refused else {
            panic!("expected the limit, got {refused:?}");
        };
        assert_eq!(limit, transcript.limit);
        assert_eq!(dir.read(), format!("{START}{first}"));
        let end = TranscriptLine::End(Outcome::Incomplete(Reason::TooLarge));
        transcript.write(&end).unwrap();
        assert_eq!(dir.read(), format!("{START}{first}{}\n", json(&end)));
    }
}
