#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use speech_protocol::{Header, Hello, Kind, Lanes, Line, Lines, PROTOCOL, Rate};
use speech_worker::engine::{Engine, Unit};
use speech_worker::gigaam::{GigaAm, Stream};
use speech_worker::greedy::Token;
use speech_worker::model::Model;
use speech_worker::words::Vocabulary;

const MODEL: &str = "Library/Application Support/mimi/models/gigaam-v4";
const ENGINE: &str = "gigaam-v4";
const RATE: u32 = 16_000;
const STREAM_PIECE: usize = 10_240;
const RECORD: usize = 160;
const LANES: u8 = 2;
const DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(10);

#[derive(Deserialize)]
struct Expected {
    tokens: Vec<u32>,
    frames: Vec<u64>,
    text: String,
}

struct Clip {
    samples: Vec<f32>,
    expected: Expected,
}

fn main() -> ExitCode {
    let Err(message) = run() else {
        return ExitCode::SUCCESS;
    };
    eprintln!("parity: {message}");
    ExitCode::FAILURE
}

fn run() -> Result<(), String> {
    let worker = worker_argument()?;
    let Some(home) = env::var_os("HOME") else {
        return Err("HOME is not set".to_owned());
    };
    let dir = PathBuf::from(home).join(MODEL);

    let started = Instant::now();
    let mut model = Model::open(&dir).map_err(|error| error.to_string())?;
    println!("model loaded in {:.1} s", started.elapsed().as_secs_f64());

    let clip = clip(&dir)?;
    let vocabulary = model.vocabulary();
    one_stream(&mut model, &vocabulary, &clip)?;

    let mut engine = GigaAm::new(model, vocabulary);
    two_lanes(&mut engine, &clip)?;
    flush_and_reset(&mut engine, &clip)?;
    drop(engine);

    let Some(worker) = worker else {
        return Ok(());
    };
    process(&worker, &dir, &clip)
}

fn worker_argument() -> Result<Option<PathBuf>, String> {
    let mut arguments = Vec::new();
    for argument in env::args_os().skip(1) {
        arguments.push(argument);
    }
    match arguments.as_slice() {
        [] => Ok(None),
        [flag, path] if flag == "--worker" => Ok(Some(PathBuf::from(path))),
        [..] => Err("usage: parity [--worker <path>]".to_owned()),
    }
}

fn clip(dir: &Path) -> Result<Clip, String> {
    let path = dir.join("parity/clip.f32");
    let bytes = fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let (values, rest) = bytes.as_chunks::<4>();
    if values.is_empty() || !rest.is_empty() {
        return Err(format!("{} is not float32 audio", path.display()));
    }
    let mut samples = Vec::with_capacity(values.len());
    for value in values {
        samples.push(f32::from_le_bytes(*value));
    }

    let path = dir.join("parity/tokens.json");
    let text = fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let expected: Expected =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Clip { samples, expected })
}

fn rate() -> Result<Rate, String> {
    Rate::new(RATE).ok_or_else(|| format!("{RATE} Hz is not a protocol rate"))
}

fn lanes(count: u8) -> Result<Lanes, String> {
    Lanes::new(count).ok_or_else(|| format!("{count} lanes are out of range"))
}

fn one_stream(model: &mut Model, vocabulary: &Arc<Vocabulary>, clip: &Clip) -> Result<(), String> {
    let Clip { samples, expected } = clip;
    let Expected {
        tokens: ids,
        frames,
        text,
    } = expected;

    let mut stream = Stream::new(model, rate()?).map_err(|error| error.to_string())?;
    let mut tokens: Vec<Token> = Vec::new();
    for piece in samples.chunks(STREAM_PIECE) {
        let packets = stream
            .push(model, piece)
            .map_err(|error| error.to_string())?;
        for packet in packets {
            tokens.extend(packet);
        }
    }
    tokens.extend(stream.finish(model).map_err(|error| error.to_string())?);

    if ids.len() != frames.len() {
        return Err("tokens.json has unequal lists of tokens and frames".to_owned());
    }
    for index in 0..ids.len().max(tokens.len()) {
        let found = tokens.get(index).map(|token| (token.id, token.frame));
        let wanted = ids.get(index).copied().zip(frames.get(index).copied());
        if found != wanted {
            return Err(format!(
                "token {index} differs: (id, frame) is {found:?} instead of {wanted:?}"
            ));
        }
    }
    let found = vocabulary.text(&tokens);
    if found.trim_start() != text {
        return Err(format!("the text is {found:?} instead of {text:?}"));
    }
    println!("one stream: {} tokens and their frames match", tokens.len());
    Ok(())
}

fn feed(
    engine: &mut GigaAm<Model>,
    samples: &[f32],
    base: u64,
    units: &mut Vec<Unit>,
) -> Result<(), String> {
    let mut end = base;
    for record in samples.chunks(RECORD) {
        let mut interleaved = Vec::with_capacity(record.len() * usize::from(LANES));
        for sample in record {
            for _ in 0..LANES {
                interleaved.push(*sample);
            }
        }
        end += record.len() as u64;
        units.extend(
            engine
                .pcm(end, &interleaved)
                .map_err(|error| error.to_string())?,
        );
    }
    units.extend(engine.flush().map_err(|error| error.to_string())?);
    Ok(())
}

fn by_lane(units: &[Unit]) -> Result<Vec<Vec<&Unit>>, String> {
    let mut lanes: Vec<Vec<&Unit>> = vec![Vec::new(); usize::from(LANES)];
    for unit in units {
        let Some(lane) = lanes.get_mut(usize::from(unit.lane)) else {
            return Err(format!("a unit is on the unknown lane {}", unit.lane));
        };
        let previous_end = lane.last().map_or(0, |previous| previous.end);
        if unit.start < previous_end || unit.end <= unit.start {
            return Err(format!(
                "the unit {unit:?} overlaps the one before it, which ends at {previous_end}"
            ));
        }
        lane.push(unit);
    }
    Ok(lanes)
}

fn all_placed(engine: &GigaAm<Model>) -> Result<(), String> {
    if engine.unplaced() != 0 {
        return Err(format!("{} units had no room", engine.unplaced()));
    }
    Ok(())
}

fn two_lanes(engine: &mut GigaAm<Model>, clip: &Clip) -> Result<(), String> {
    let Clip { samples, expected } = clip;

    let started = Instant::now();
    engine
        .start(rate()?, lanes(LANES)?)
        .map_err(|error| error.to_string())?;
    let mut units = Vec::new();
    feed(engine, samples, 0, &mut units)?;
    let elapsed = started.elapsed().as_secs_f64();

    let mut texts = Vec::new();
    for lane in by_lane(&units)? {
        let mut parts = Vec::new();
        for unit in lane {
            parts.push(unit.text.as_str());
        }
        texts.push(parts);
    }
    for parts in &texts {
        if *parts != texts[0] {
            return Err(format!("the lanes differ: {parts:?} and {:?}", texts[0]));
        }
        let found = parts.concat();
        if found.trim_start() != expected.text {
            return Err(format!(
                "a lane reads {found:?} instead of {:?}",
                expected.text
            ));
        }
    }
    all_placed(engine)?;

    let seconds = samples.len() as f64 / f64::from(RATE);
    println!("two lanes: both read the text of the clip");
    println!(
        "speed: {seconds:.1} s on each of {LANES} lanes in {elapsed:.1} s, {:.1} times real time per lane",
        seconds * f64::from(LANES) / elapsed
    );
    Ok(())
}

fn flush_and_reset(engine: &mut GigaAm<Model>, clip: &Clip) -> Result<(), String> {
    let middle = clip.samples.len() / 2;
    let (head, tail) = clip.samples.split_at(middle);
    let position = middle as u64;

    engine
        .start(rate()?, lanes(LANES)?)
        .map_err(|error| error.to_string())?;
    let mut units = Vec::new();
    feed(engine, head, 0, &mut units)?;
    engine.reset(position).map_err(|error| error.to_string())?;
    let before = units.len();
    feed(engine, tail, position, &mut units)?;

    let after = &units[before..];
    if after.is_empty() {
        return Err("no unit came after the reset".to_owned());
    }
    for unit in after {
        if unit.start < position {
            return Err(format!(
                "the unit {unit:?} starts before the reset position {position}"
            ));
        }
    }
    by_lane(&units)?;
    all_placed(engine)?;
    println!(
        "flush and reset: {} units after position {position}, all at or past it",
        after.len()
    );
    Ok(())
}

fn record(kind: Kind, frames: usize, position: usize, payload: &[u8]) -> Vec<u8> {
    let header = Header {
        kind,
        frames: frames as u32,
        position: position as u64,
        payload_len: payload.len() as u32,
    };
    let mut bytes = header.encode().to_vec();
    bytes.extend_from_slice(payload);
    bytes
}

fn session(samples: &[f32]) -> Result<Vec<u8>, String> {
    let hello = Hello {
        protocol: PROTOCOL,
        rate: rate()?,
        lanes: lanes(1)?,
    };
    let mut bytes = record(Kind::Hello, 0, 0, &hello.payload());
    for (index, piece) in samples.chunks(RECORD).enumerate() {
        let mut payload = Vec::with_capacity(piece.len() * 4);
        for sample in piece {
            payload.extend_from_slice(&sample.to_le_bytes());
        }
        bytes.extend(record(Kind::Pcm, piece.len(), index * RECORD, &payload));
    }
    bytes.extend(record(Kind::End, 0, samples.len(), &[]));
    Ok(bytes)
}

fn reap(child: &Mutex<Child>) -> Result<ExitStatus, String> {
    loop {
        let status = child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_wait()
            .map_err(|error| format!("the worker cannot be reaped: {error}"))?;
        if let Some(status) = status {
            return Ok(status);
        }
        thread::sleep(POLL);
    }
}

fn kill(child: &Mutex<Child>) {
    let _ = child.lock().unwrap_or_else(PoisonError::into_inner).kill();
}

fn exchange(worker: &Path, dir: &Path, input: Vec<u8>) -> Result<(Vec<u8>, ExitStatus), String> {
    let mut child = Command::new(worker)
        .arg("--model")
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("{} did not start: {error}", worker.display()))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let child = Arc::new(Mutex::new(child));
    let (Some(mut stdin), Some(mut stdout)) = (stdin, stdout) else {
        kill(&child);
        reap(&child)?;
        return Err("the worker has no pipes".to_owned());
    };

    let (done, finished) = mpsc::channel::<()>();
    let watched = Arc::clone(&child);
    let watchdog = thread::spawn(move || {
        let late = finished.recv_timeout(DEADLINE) == Err(RecvTimeoutError::Timeout);
        if late {
            kill(&watched);
        }
        late
    });
    let writer = thread::spawn(move || stdin.write_all(&input));

    let mut output = Vec::new();
    let read = stdout.read_to_end(&mut output);
    if read.is_err() {
        kill(&child);
    }
    let status = reap(&child);
    drop(done);
    let late = watchdog.join().map_err(|_| "the watchdog panicked")?;
    let written = writer.join().map_err(|_| "the writer panicked")?;

    if late {
        return Err(format!("the worker did not finish within {DEADLINE:?}"));
    }
    read.map_err(|error| format!("the output of the worker cannot be read: {error}"))?;
    let status = status?;
    written.map_err(|error| format!("the worker did not take its input ({status}): {error}"))?;
    Ok((output, status))
}

fn process(worker: &Path, dir: &Path, clip: &Clip) -> Result<(), String> {
    let Clip { samples, expected } = clip;
    let (output, status) = exchange(worker, dir, session(samples)?)?;
    if status.code() != Some(0) {
        return Err(format!("the worker ended with {status}"));
    }

    let mut decoder = Lines::default();
    let mut rest = output.as_slice();
    let mut ready = false;
    let mut bye = false;
    let mut text = String::new();
    while !rest.is_empty() {
        let (consumed, line) = decoder.feed(rest).map_err(|error| error.to_string())?;
        rest = &rest[consumed..];
        let Some(line) = line else { continue };
        if bye {
            return Err(format!("the worker wrote {line:?} after bye"));
        }
        match line {
            Line::Ready {
                protocol,
                ref engine,
            } => {
                if ready || protocol != PROTOCOL || engine != ENGINE {
                    return Err(format!("the worker wrote {line:?}"));
                }
                ready = true;
            }
            Line::Phrase {
                lane: _,
                id: _,
                start: _,
                end: _,
                text: ref phrase,
            } => {
                if !ready {
                    return Err(format!("the worker wrote {line:?} before ready"));
                }
                text.push_str(phrase);
            }
            Line::Gap { start: _, end: _ } => {
                return Err(format!("the worker wrote {line:?} without a gap"));
            }
            Line::Bye { position } => {
                if !ready || position != samples.len() as u64 {
                    return Err(format!("the worker wrote {line:?}"));
                }
                bye = true;
            }
        }
    }
    decoder.finish().map_err(|error| error.to_string())?;

    if !bye {
        return Err("the worker wrote no bye".to_owned());
    }
    if text.trim_start() != expected.text {
        return Err(format!(
            "the worker reads {text:?} instead of {:?}",
            expected.text
        ));
    }
    println!(
        "worker {}: ready, the text of the clip, bye, exit 0",
        worker.display()
    );
    Ok(())
}
