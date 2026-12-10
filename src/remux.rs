use std::path::{Path, PathBuf};

use crate::macos::audiofile::{File, Kind};

const PACKETS_PER_BATCH: u32 = 4096;

#[derive(Debug, thiserror::Error)]
pub enum RemuxError {
    #[error("{} could not be opened: OS status {status}", path.display())]
    Open { path: PathBuf, status: i32 },
    #[error("{} could not be created: OS status {status}", path.display())]
    Create { path: PathBuf, status: i32 },
    #[error("the source format could not be read: OS status {0}")]
    Format(i32),
    #[error("the decoder configuration could not be carried over: OS status {0}")]
    Cookie(i32),
    #[error("reading packets failed at {packet}: OS status {status}")]
    Read { packet: i64, status: i32 },
    #[error("writing packets failed at {packet}: OS status {status}")]
    Write { packet: i64, status: i32 },
    #[error("writing packets stopped short at {packet}: {taken} of {offered} taken")]
    ShortWrite {
        packet: i64,
        offered: u32,
        taken: u32,
    },
    #[error("only {written} of {expected} packets were carried over")]
    Incomplete { expected: u64, written: u64 },
    #[error("{} could not be closed: OS status {status}", path.display())]
    Close { path: PathBuf, status: i32 },
    #[error("the source carries no audio")]
    Empty,
}

/// Remuxed reports what a finished remux produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remuxed {
    pub path: PathBuf,
    pub packets: u64,
}

/// to_m4a rewrites an ADTS recording into an m4a beside it, carrying the packets over untouched.
///
/// ADTS is what the recording is written as, because its frames are self-synchronising and a file
/// left by a crash still plays. It carries no duration, so every reader estimates one - and on an
/// hour-long file macOS estimates 30 hours. m4a states the duration instead.
pub fn to_m4a(source: &Path, destination: &Path) -> Result<Remuxed, RemuxError> {
    let input = File::open(source, Kind::Adts).map_err(|status| RemuxError::Open {
        path: source.to_path_buf(),
        status,
    })?;
    let format = input.format().map_err(RemuxError::Format)?;
    let packet_count = input.packet_count().map_err(RemuxError::Format)?;
    if packet_count == 0 {
        return Err(RemuxError::Empty);
    }
    let packet_size = input
        .packet_size_upper_bound()
        .map_err(RemuxError::Format)?;

    let output =
        File::create(destination, Kind::M4a, &format).map_err(|status| RemuxError::Create {
            path: destination.to_path_buf(),
            status,
        })?;
    if let Some(cookie) = input.magic_cookie() {
        output
            .set_magic_cookie(&cookie)
            .map_err(RemuxError::Cookie)?;
    }

    let buffer_size = packet_size.max(1) * PACKETS_PER_BATCH;
    let mut written = 0u64;
    let mut at = 0i64;
    loop {
        let packets = input
            .read_packets(at, PACKETS_PER_BATCH, buffer_size)
            .map_err(|status| RemuxError::Read { packet: at, status })?;
        if packets.count == 0 {
            break;
        }
        let count = output
            .write_packets(at, &packets)
            .map_err(|status| RemuxError::Write { packet: at, status })?;
        if count < packets.count {
            return Err(RemuxError::ShortWrite {
                packet: at,
                offered: packets.count,
                taken: count,
            });
        }
        written += u64::from(count);
        at += i64::from(count);
    }
    carried_over(packet_count, written)?;
    output.close().map_err(|status| RemuxError::Close {
        path: destination.to_path_buf(),
        status,
    })?;

    Ok(Remuxed {
        path: destination.to_path_buf(),
        packets: written,
    })
}

fn carried_over(expected: u64, written: u64) -> Result<(), RemuxError> {
    if written != expected {
        return Err(RemuxError::Incomplete { expected, written });
    }
    Ok(())
}

/// M4A_EXTENSION is what a remuxed recording is named with.
pub const M4A_EXTENSION: &str = "m4a";

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::capture::{BlockRef, Formats, ring};
    use crate::writer::{self, Finished, WriterSettings};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mimi-remux-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("a temporary directory");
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

    fn encode(path: &Path) {
        let formats = Formats::new();
        formats.publish(1, 48_000.0);
        let (producer, consumer) = ring(64, 4096);
        let tone = vec![0.25; 4096];
        for round in 0..32 {
            producer.push(BlockRef {
                microphone: &tone,
                system: &tone,
                frames: 4096,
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

    fn packet_count(path: &Path, kind: Kind) -> u64 {
        let file = File::open(path, kind).expect("a readable recording");
        file.packet_count().expect("a packet count")
    }

    #[test]
    fn a_recording_remuxes_with_every_packet_it_holds() {
        let dir = TempDir::new();
        let source = dir.join("session.aac.partial");
        let destination = dir.join("session.m4a.partial");
        encode(&source);

        let Remuxed { path, packets } =
            to_m4a(&source, &destination).expect("a whole recording remuxes");

        assert_eq!(path, destination);
        assert!(packets > 0);
        assert_eq!(packets, packet_count(&source, Kind::Adts));
        assert_eq!(packets, packet_count(&destination, Kind::M4a));
    }

    #[test]
    fn a_source_cut_mid_frame_remuxes_the_whole_packets_it_still_holds() {
        let dir = TempDir::new();
        let source = dir.join("session.aac.partial");
        let destination = dir.join("session.m4a.partial");
        encode(&source);
        let whole = packet_count(&source, Kind::Adts);
        let mut bytes = fs::read(&source).expect("the encoded recording");
        bytes.truncate(bytes.len() - 500);
        fs::write(&source, bytes).expect("the cut recording");
        let held = packet_count(&source, Kind::Adts);
        assert!(held > 0 && held < whole);

        let Remuxed { path: _, packets } =
            to_m4a(&source, &destination).expect("a cut recording remuxes");

        assert_eq!(packets, held);
        assert_eq!(packet_count(&destination, Kind::M4a), held);
    }

    #[test]
    fn an_empty_file_is_an_error() {
        let dir = TempDir::new();
        let source = dir.join("session.aac.partial");
        fs::write(&source, []).expect("an empty file");

        let error = to_m4a(&source, &dir.join("session.m4a.partial"))
            .expect_err("an empty file holds nothing to remux");

        match error {
            RemuxError::Open { .. } => {}
            other @ (RemuxError::Create { .. }
            | RemuxError::Format(_)
            | RemuxError::Cookie(_)
            | RemuxError::Read { .. }
            | RemuxError::Write { .. }
            | RemuxError::ShortWrite { .. }
            | RemuxError::Incomplete { .. }
            | RemuxError::Close { .. }
            | RemuxError::Empty) => {
                panic!("expected an open error, got {other:?}")
            }
        }
    }

    #[test]
    fn a_copy_that_carried_fewer_packets_than_the_source_holds_is_an_error() {
        assert!(carried_over(82, 82).is_ok());
        match carried_over(82, 52) {
            Err(RemuxError::Incomplete {
                expected: 82,
                written: 52,
            }) => {}
            other @ (Ok(())
            | Err(
                RemuxError::Open { .. }
                | RemuxError::Create { .. }
                | RemuxError::Format(_)
                | RemuxError::Cookie(_)
                | RemuxError::Read { .. }
                | RemuxError::Write { .. }
                | RemuxError::ShortWrite { .. }
                | RemuxError::Close { .. }
                | RemuxError::Empty
                | RemuxError::Incomplete { .. },
            )) => {
                panic!("expected an incomplete copy, got {other:?}")
            }
        }
    }

    #[test]
    fn a_missing_source_is_an_open_error_rather_than_a_panic() {
        let missing = std::env::temp_dir().join("mimi-remux-missing.aac");
        let _ = std::fs::remove_file(&missing);
        let destination = missing.with_extension(M4A_EXTENSION);
        let error = to_m4a(&missing, &destination).expect_err("a missing source cannot be remuxed");
        match error {
            RemuxError::Open { .. } => {}
            other @ (RemuxError::Create { .. }
            | RemuxError::Format(_)
            | RemuxError::Cookie(_)
            | RemuxError::Read { .. }
            | RemuxError::Write { .. }
            | RemuxError::ShortWrite { .. }
            | RemuxError::Incomplete { .. }
            | RemuxError::Close { .. }
            | RemuxError::Empty) => {
                panic!("expected an open error, got {other:?}")
            }
        }
    }
}
