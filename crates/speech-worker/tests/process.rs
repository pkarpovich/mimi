#![forbid(unsafe_code)]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use speech_protocol::{EXIT_NO_MODEL, Header, Hello, Kind, Lanes, Line, Lines, PROTOCOL, Rate};

const RATE: u32 = 44_100;
const DEADLINE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);

// macOS marks a new pipe close-on-exec only after creating it, so a spawn on another test
// thread can inherit the read end of stdout and keep it open after this side has dropped it.
static SPAWN: Mutex<()> = Mutex::new(());

enum Dropped {
    Neither,
    Stdout,
    Stderr,
}

struct Worker(Child);

impl Worker {
    fn wait(&mut self) -> ExitStatus {
        let Self(child) = self;
        let started = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            assert!(
                started.elapsed() < DEADLINE,
                "the worker is still running after {DEADLINE:?}"
            );
            thread::sleep(POLL);
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let Self(child) = self;
        let _ = child.kill();
        let _ = child.wait();
    }
}

struct Outcome {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

fn drain(mut pipe: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).unwrap();
        bytes
    })
}

fn work(input: Vec<u8>, dropped: Dropped) -> Outcome {
    run(&[], input, dropped)
}

fn spawn(arguments: &[&str]) -> Worker {
    let guard = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    let child = Command::new(env!("CARGO_BIN_EXE_mimi-speech"))
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(guard);
    Worker(child)
}

fn run(arguments: &[&str], input: Vec<u8>, dropped: Dropped) -> Outcome {
    let mut worker = spawn(arguments);
    let Worker(child) = &mut worker;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (stdout, stderr) = match dropped {
        Dropped::Neither => (Some(drain(stdout)), Some(drain(stderr))),
        Dropped::Stdout => {
            drop(stdout);
            (None, Some(drain(stderr)))
        }
        Dropped::Stderr => {
            drop(stderr);
            (Some(drain(stdout)), None)
        }
    };
    let writer = thread::spawn(move || {
        let Err(error) = stdin.write_all(&input) else {
            return;
        };
        assert_eq!(error.kind(), ErrorKind::BrokenPipe, "{error}");
    });
    let status = worker.wait();
    writer.join().unwrap();
    Outcome {
        code: status.code(),
        stdout: match stdout {
            Some(reader) => reader.join().unwrap(),
            None => Vec::new(),
        },
        stderr: match stderr {
            Some(reader) => String::from_utf8(reader.join().unwrap()).unwrap(),
            None => String::new(),
        },
    }
}

fn record(kind: Kind, frames: u32, position: u64, payload: &[u8]) -> Vec<u8> {
    let header = Header {
        kind,
        frames,
        position,
        payload_len: payload.len() as u32,
    };
    let mut bytes = header.encode().to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

fn hello() -> Vec<u8> {
    let hello = Hello {
        protocol: PROTOCOL,
        rate: Rate::new(RATE).unwrap(),
        lanes: Lanes::new(2).unwrap(),
    };
    record(Kind::Hello, 0, 0, &hello.payload())
}

fn pcm(position: u64, frames: u32) -> Vec<u8> {
    record(Kind::Pcm, frames, position, &vec![0; frames as usize * 8])
}

fn lines(output: &[u8]) -> Vec<Line> {
    let mut decoder = Lines::default();
    let mut found = Vec::new();
    let mut rest = output;
    while !rest.is_empty() {
        let (consumed, line) = decoder.feed(rest).unwrap();
        rest = &rest[consumed..];
        if let Some(line) = line {
            found.push(line);
        }
    }
    decoder.finish().unwrap();
    found
}

fn ready() -> Line {
    Line::Ready {
        protocol: PROTOCOL,
        engine: "inert".to_owned(),
    }
}

fn phrase(lane: u8, id: u64, start: u64, end: u64) -> Line {
    Line::Phrase {
        lane,
        id,
        start,
        end,
        text: format!("{} frames", end - start),
    }
}

#[test]
fn a_whole_session_is_answered_and_exits_0() {
    let mut input = hello();
    input.extend(pcm(0, 50_000));
    input.extend(record(Kind::Gap, 100, 50_000, &[]));
    input.extend(pcm(50_100, 1_000));
    input.extend(record(Kind::End, 0, 51_100, &[]));
    let Outcome {
        code,
        stdout,
        stderr,
    } = work(input, Dropped::Neither);
    assert_eq!(
        lines(&stdout),
        [
            ready(),
            phrase(0, 0, 0, 44_100),
            phrase(1, 1, 0, 44_100),
            phrase(0, 2, 44_100, 50_000),
            phrase(1, 3, 44_100, 50_000),
            Line::Gap {
                start: 50_000,
                end: 50_100
            },
            phrase(0, 4, 50_100, 51_100),
            phrase(1, 5, 50_100, 51_100),
            Line::Bye { position: 51_100 },
        ]
    );
    assert_eq!(stderr, "");
    assert_eq!(code, Some(0));
}

#[test]
fn input_cut_inside_a_record_exits_2() {
    let mut input = hello();
    let cut = pcm(0, 1_000);
    input.extend_from_slice(&cut[..cut.len() / 2]);
    let Outcome {
        code,
        stdout,
        stderr,
    } = work(input, Dropped::Neither);
    assert_eq!(code, Some(2), "{stderr}");
    assert_eq!(lines(&stdout), [ready()]);
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
}

#[test]
fn input_that_stops_without_end_exits_3() {
    let mut input = hello();
    input.extend(pcm(0, 1_000));
    let Outcome {
        code,
        stdout,
        stderr,
    } = work(input, Dropped::Neither);
    assert_eq!(code, Some(3), "{stderr}");
    assert_eq!(lines(&stdout), [ready()]);
}

#[test]
fn a_closed_stdout_exits_4_without_a_panic() {
    let Outcome {
        code,
        stdout: _,
        stderr,
    } = work(hello(), Dropped::Stdout);
    assert_eq!(code, Some(4), "{stderr}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(
        stderr.starts_with("mimi-speech: a line cannot be written: "),
        "{stderr}"
    );
}

#[test]
fn a_closed_stderr_keeps_the_exit_code() {
    let mut input = hello();
    let cut = pcm(0, 1_000);
    input.extend_from_slice(&cut[..cut.len() / 2]);
    let Outcome {
        code,
        stdout,
        stderr: _,
    } = work(input, Dropped::Stderr);
    assert_eq!(code, Some(2));
    assert_eq!(lines(&stdout), [ready()]);
}

#[test]
fn a_missing_model_exits_5_without_a_line() {
    let mut input = hello();
    input.extend(pcm(0, 1_000));
    let Outcome {
        code,
        stdout,
        stderr,
    } = run(
        &["--model", "/nonexistent/mimi-model"],
        input,
        Dropped::Neither,
    );
    assert_eq!(code, Some(i32::from(EXIT_NO_MODEL)), "{stderr}");
    assert_eq!(stdout, b"");
    assert_eq!(
        stderr,
        "mimi-speech: no model directory at /nonexistent/mimi-model\n"
    );
}

#[test]
fn a_refused_record_ends_the_worker_while_stdin_is_open() {
    let mut worker = spawn(&[]);
    let Worker(child) = &mut worker;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let mut input = hello();
    input.extend(pcm(0, 10));
    input.extend(pcm(11, 10));
    stdin.write_all(&input).unwrap();

    let status = worker.wait();

    assert_eq!(status.code(), Some(2));
    assert_eq!(lines(&stdout.join().unwrap()), [ready()]);
    assert!(!stderr.join().unwrap().is_empty());
    drop(stdin);
}

struct ModelDir(PathBuf);

impl Drop for ModelDir {
    fn drop(&mut self) {
        let Self(path) = self;
        let _ = fs::remove_dir_all(path);
    }
}

#[test]
fn audio_is_taken_off_the_pipe_while_the_model_loads() {
    let dir =
        ModelDir(std::env::temp_dir().join(format!("mimi-speech-load-{}", std::process::id())));
    let ModelDir(path) = &dir;
    fs::create_dir(path).unwrap();
    let manifest = path.join("manifest.json");
    let guard = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        Command::new("mkfifo")
            .arg(&manifest)
            .status()
            .unwrap()
            .success()
    );
    drop(guard);
    let mut worker = spawn(&["--model", path.to_str().unwrap()]);
    let Worker(child) = &mut worker;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = drain(child.stdout.take().unwrap());
    let stderr = drain(child.stderr.take().unwrap());
    let mut input = hello();
    for index in 0..4 {
        input.extend(pcm(index * 50_000, 50_000));
    }
    let (sender, written) = mpsc::channel();
    thread::spawn(move || {
        stdin.write_all(&input).unwrap();
        sender.send(stdin).unwrap();
    });

    let stdin = written
        .recv_timeout(DEADLINE)
        .expect("the worker does not read while it loads");
    // Opening a FIFO waits for the other end, which a dead worker never provides.
    let (sender, released) = mpsc::channel();
    thread::spawn(move || sender.send(fs::write(manifest, "not a manifest")));
    let status = worker.wait();

    assert_eq!(status.code(), Some(i32::from(EXIT_NO_MODEL)));
    released
        .recv_timeout(DEADLINE)
        .expect("the worker never opened the manifest")
        .unwrap();
    assert_eq!(stdout.join().unwrap(), b"");
    assert!(!stderr.join().unwrap().is_empty());
    drop(stdin);
}

#[test]
fn an_unknown_argument_exits_64() {
    for arguments in [&["--verbose"][..], &["--model"], &["--model", "a", "b"]] {
        let Outcome {
            code,
            stdout,
            stderr,
        } = run(arguments, Vec::new(), Dropped::Neither);
        assert_eq!(code, Some(64), "{arguments:?}: {stderr}");
        assert_eq!(stdout, b"");
        assert_eq!(stderr, "mimi-speech: usage: mimi-speech [--model <dir>]\n");
    }
}
