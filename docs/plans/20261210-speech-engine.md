# The speech engine inside the worker

## Overview

- `mimi-speech` gets a real engine: GigaAM-v4 RNN-T in streaming mode, run through ONNX Runtime on the CPU, 640 ms of context. With it the live transcript `<stem>.live.jsonl` carries what was said, per lane. The worker holds a word until the next word starts or a packet brings no token. In a replay of saved runs that was 0.64 s in the median, 1.28 s at the 95th percentile and 1.92 s at most. These are measurements: the only bound is that a word in progress is released once it is longer than 64 pieces. The delay from the microphone to the file is measured in a real meeting after this plan, not promised by it.
- The inert engine of the wire step stays. It is one implementation of an `Engine` trait and keeps the protocol and supervisor tests independent of any model.
- The model is not in the bundle and mimi never downloads it. One script builds a model directory on the user's machine. A missing or broken model ends a transcript as incomplete with the reason `no model`. It never touches the recording.
- Measured before this plan, with a throwaway Rust program on this machine (M1 Max, load average above 30): the loop below gives token ids and token frames identical to the vendor's Python loop on a 29 s synthetic clip, 9.2 times real time per lane with two lanes in turn, a peak footprint of 1.10 GB, 3.2 s to load, and a statically linked binary of 27.6 MB. The same program with the library's default device policy: 7.5 s to load, 6.4 times real time, 1.26 GB.
- The model directory has one fixed place for every build of mimi. A preview build beside the release shares it, so the model is on the disk once.
- Not in this plan: the two-step open of the session's start record in `src/sink.rs`. It is a change of its own.

## Context (from discovery)

- Base: `main` after the pull request that adds `crates/speech-protocol`, `crates/speech-worker` and `crates/speech-host` is merged. This plan does not start before that.
- `crates/speech-worker/src/main.rs`: `Worker<W>` with `accept(record)`, `Session { rate, lanes, held, end }`, `Printer<W>` that numbers phrases, `WorkerError::exit_code` (2 broken stream, 3 input ended, 4 cannot write). `ready` is printed when `hello` is accepted. After `end` the worker prints `bye` and exits while stdin is still open. Tests: inline in `main.rs`, `tests/process.rs`, `tests/host.rs`.
- `crates/speech-protocol`: `Line::{Ready, Phrase { lane, id, start, end, text }, Gap, Bye}`, `Record::{Hello, Pcm, Gap, End}`, `Rate`, `Lanes`, `millis`.
- `crates/speech-host`: `monitor.rs` refuses a phrase that is empty, ends past what was sent, overlaps the previous phrase of its lane, starts before the last gap's end or spans a waiting gap. It refuses a `gap` line that does not equal the gap the host is waiting for. `supervisor.rs` `decide(cause, status, fed, heard)` is a pure private function: `Complete` first, then an explicit `cause` (shutdown, superseded, a timeout, a broken protocol), then exit codes 126 and 127 as `WorkerNotStarted`, then what the feed and the reader saw. A failed write is `Fed::Short`, not a `cause`. `Timeouts`: ready 30 s, end 10 s, stall 10 s. `tee.rs`: `TEE_SLOTS` 512 blocks.
- `src/speech.rs`: `beside(switch, program)` finds `mimi-speech` next to the running executable and passes no arguments.
- `scripts/bundle.sh` copies one binary into `Contents/MacOS` and signs the bundle. `.github/workflows/ci.yml` runs `mise run check` on `macos-latest` behind `Swatinem/rust-cache@v2`. `release.yml` builds the default members for `aarch64-apple-darwin`.
- Already in the branch when this plan starts, written by hand because they need a Python environment: `scripts/speech-model.fish` with `scripts/speech-model/` (the export, the oracle, the generator of the test fixtures, the pinned requirements), `crates/speech-worker/tests/data/signal.f32` and `mel.f32` (a synthetic signal and its torchaudio log-mel), `crates/speech-worker/tests/data/echo.onnx` (a graph of about a hundred bytes: input `a` float `[1, n]`, output `next_a` = `a + 1`). The model directory is installed on the machine that executes this plan.

## Development Approach

- **Testing approach**: regular, code first and tests in the same task.
- Complete each task fully before the next one. Every task ends with `mise run check` and `cargo +1.100.0 clippy --all-targets -- -D warnings`, both green.
- Every new item has a caller in the task that adds it, or is `pub` in the library target of `speech-worker`. A task that adds a module adds its `pub mod` line to `src/lib.rs` in the same task. No `#[allow]`, no `#[expect]`, no ignored test, no cargo feature that hides a test.
- No test sleeps to prove an order. A test that needs "A waited for B" holds B on a channel.
- A test never needs the model directory. What only the real model can prove is one explicit command, `mise run speech-parity`, which fails when the model is absent. It is run in tasks 11 and 12 and is not part of `mise run check`.
- `mise run speech-parity` and the bundle check of task 11 can be run on the machine that executes this plan: the model is installed and nothing in them needs a person. They are never marked as skipped. If one of them still fails after the code was fixed, the task has failed: write the failure down with a `!` line and stop.
- `#![forbid(unsafe_code)]` stays on both targets of `speech-worker`. `ort` is used through its safe API only.
- Before adding `ort` or `rubato`, read the docs of the exact release on docs.rs. Do not write their API from memory. `ort` is pinned as `=2.0.0-rc.15`. `rubato` takes the current release.
- Code style is the repository's `CLAUDE.md`: no comments, `for` loops, `let ... else`, explicit matches, newtypes, tests inline at the bottom of the file.
- Update this plan when the work deviates from it: `+` for a task that was found, `!` for a blocker.

## Testing Strategy

- Pure parts in CI: the log-mel against the golden file, the resampler's counts and delay, the greedy loop over a scripted scorer, the word units, the placement of a unit on the timeline, the validation of a model directory and of a graph signature, the backlog.
- The real runtime in CI without the model: `echo.onnx` is opened with the same session options as the model and run twice, the second time with the first run's output as its input, bound by name.
- The process in CI: `tests/process.rs` and `tests/host.rs` stay green with the inert engine. New cases: `--model` on a missing directory exits 5 before `ready`, and through the real supervisor the transcript ends `incomplete` with `no model`.
- Local only: `mise run speech-parity`.

## Progress Tracking

- Mark a finished item `[x]` at once. Keep the plan in step with the work.

## Implementation Steps

### Task 1: a missing model has its own exit code and its own reason

- [x] verify the base: `git merge-base --is-ancestor origin/main HEAD` succeeds and `crates/speech-host/src/supervisor.rs` exists. Note the starting commit in a `+` line under this task for task 12
- [x] verify what the branch brings: `scripts/speech-model.fish`, `crates/speech-worker/tests/data/signal.f32` (128 000 bytes), `mel.f32` (50 944 bytes) and `echo.onnx` exist, and the model directory holds `manifest.json`, the five files it lists, `parity/clip.f32` and `parity/tokens.json`. A missing one is a blocker: write it down and stop
- [x] `crates/speech-protocol/src/lib.rs`: `pub const EXIT_NO_MODEL: u8 = 5;`
- [x] `crates/speech-host/src/transcript.rs`: `Reason::NoModel`, written as `"no model"`
- [x] `crates/speech-host/src/supervisor.rs` `decide`: an exit code of `EXIT_NO_MODEL` answers `Incomplete(Reason::NoModel)`, in the arm that already handles 126 and 127. It stays after `Complete` and after `cause`, so a shutdown or a superseded session keeps its own reason, and before the match on `(heard, fed)`, so a write that failed because the worker was gone does not hide it
- [x] tests that call `decide` directly, with `ExitStatusExt::from_raw(5 << 8)`: no cause with `Fed::Short(Reason::WorkerExited)` and `Heard::Silent` gives `NoModel`. The same with `Fed::Delivered` gives `NoModel`. A cause of `Shutdown` and of `Superseded` with exit 5 keeps the cause
- [x] test through the supervisor, modelled on the existing test of a worker that exits: a fake `/bin/sh -c 'exit 5'` ends the transcript with `no model`
- [x] test in `transcript.rs`: the reason is spelled `no model`
- [x] run the gate
+ starting commit for task 12: `2e502b0`

### Task 2: the worker is a library with an `Engine`, a reader thread and a backlog

- [x] `crates/speech-worker/Cargo.toml`: add a `[lib]` target (`src/lib.rs`) beside the `mimi-speech` binary. `src/main.rs` keeps only argument handling and the exit code
- [x] `src/engine.rs`: `pub trait Engine { fn name(&self) -> &'static str; fn start(&mut self, rate: Rate, lanes: Lanes) -> Result<(), EngineError>; fn pcm(&mut self, end: u64, samples: &[f32]) -> Result<Vec<Unit>, EngineError>; fn flush(&mut self) -> Result<Vec<Unit>, EngineError>; fn reset(&mut self, position: u64) -> Result<(), EngineError>; }` and `pub struct Unit { pub lane: u8, pub start: u64, pub end: u64, pub text: String }`. `flush` returns what is still held, `reset` starts every lane again at `position`
- [x] `src/inert.rs`: the engine of today, one unit per `rate` frames per lane with the text `"{frames} frames"`, behind the trait. Its output through the process is byte for byte what `tests/process.rs` and `tests/host.rs` expect today
- [x] `src/worker.rs`: the record loop over `Engine`. `hello` calls `start` and prints `ready` with `engine.name()`. `pcm` prints the units. `gap` prints the units of `flush`, then calls `reset(gap end)`, then prints the gap line. A failed `reset` ends the worker like any engine error, without the gap line and without `bye`. `end` prints the units of `flush`, then `bye`. Position checks and exit codes stay as they are
- [x] `src/backlog.rs`: `pub fn backlog(limit: u64) -> (Sender, Receiver)`, a queue of records bounded by what it holds. The limit and the costs are milliseconds of audio. `pub fn cost(frames: u32, rate: Rate) -> u64` is pure: `frames * 1000 / rate`, at least 1. A `pcm` record costs that, every other record costs 1. `pub fn admits(held: u64, cost: u64, limit: u64) -> bool` is pure: true when the queue is empty, or when `held + cost <= limit`. `Sender::push(record, cost)` waits until `admits`, and answers an error when the receiver is gone, also while it waits. It never drops. `BACKLOG_MILLIS` is 10 000: the host gives a worker 10 s to finish after `end`, and a backlog longer than that can only be drained in time by an engine that is faster than it needs to be. The reader learns the rate from `hello`, which it passes on like any record
- [x] the binary: `thread::spawn` starts a reader that turns stdin into records and pushes them, with a read or decode error as the last item. It is never joined: the worker must exit after `bye` and after an error while stdin is still open, and returning from `main` ends the process. The main thread owns the engine and stdout and takes records from the backlog
- [x] the inline tests of `main.rs` move to `worker.rs` and pass with the inert engine. Only their setup changes
- [x] tests for the backlog: `cost` of 480 frames at 48 000 Hz and of 240 frames at 24 000 Hz is 10, and of 1 frame is 1. `admits` on an empty queue with a cost over the limit, at the limit, one over it. With a limit of 4 and a producer thread that pushes 100 records, the consumer gets all of them in order. A producer that waits on a full queue gets the error when the receiver is dropped (the test joins the producer, it does not sleep)
- [x] tests for the worker loop with a scripted engine: `flush` is called before a gap line and before `bye`, `reset` gets the gap's end, an engine error ends the loop with exit code 2, and a `reset` that fails on a gap ends it with exit code 2 after the flushed units and before any gap line
- [x] `tests/process.rs` and `tests/host.rs` pass unchanged
- [x] run the gate

### Task 3: the log-mel

- [x] `src/mel.rs`: `pub struct Mel` with `Mel::new()` and `pub fn frame(&self, samples: &[f32; 320], out: &mut Vec<f32>)`, exactly as in "The log-mel" under Technical Details
- [x] `pub struct Framer`: `push(&mut self, samples: &[f32]) -> usize` appends 64 values per finished frame to an inner buffer and keeps the samples the next frame needs. `take(&mut self, frames: usize) -> Vec<f32>`, `pending(&self) -> usize`
- [x] test: `tests/data/signal.f32` gives `tests/data/mel.f32` within 2e-3 on every value (measured: 2.8e-4), 199 frames
- [x] test: the same signal pushed in pieces of 1, 7, 160, 319, 4096 samples gives exactly the frames of one push
- [x] test: 319 samples give no frame, the 320th gives one, and 160 more give the second
- [x] run the gate

### Task 4: the resampler

- [x] add `rubato` at its current release. `src/resample.rs`: `pub struct Resampler` with `new(rate: Rate)`, `push(&mut self, samples: &[f32]) -> Vec<f32>` and `finish(&mut self) -> Vec<f32>`. Output is 16 kHz. At 16 kHz input it copies
- [x] the resampler's own delay is removed: the first output sample belongs to the first input sample. After `finish`, the total output is `input * 16000 / rate` samples, rounded down, whatever sizes were pushed
- [x] test: 48000, 44100, 24000 and 16000 Hz, three seconds each, pushed in pieces of 512 and of 4096 frames: the total count is exact for each
- [x] test: an impulse at input sample 4800 of a 48 kHz stream has its largest output sample within 2 samples of 1600
- [x] run the gate

### Task 5: the greedy decoder

- [x] `src/greedy.rs`: `pub struct Hidden { pub h: Vec<f32>, pub c: Vec<f32> }` (320 values each), `pub struct Prediction { pub dec: Vec<f32>, pub hidden: Hidden }`, `pub struct Encoded { pub data: Vec<f32>, pub width: usize, pub valid: usize }`
- [x] `pub trait Scorer { fn predict(&mut self, label: i64, state: &Hidden) -> Result<Prediction, EngineError>; fn best(&mut self, frame: &[f32], prediction: &Prediction) -> Result<usize, EngineError>; }`, `pub struct Decoder`, `pub struct Token { pub id: u32, pub frame: u64 }`, `pub fn decode(&mut self, scorer: &mut impl Scorer, encoded: &Encoded) -> Result<Vec<Token>, EngineError>`, exactly as in "The greedy loop"
- [x] tests with a scripted scorer: a blank moves to the next frame and keeps the prediction (count the `predict` calls). A token stays on its frame. Ten tokens on one frame move to the next frame. The first `predict` gets the blank label and a zero state. The committed state changes only after a token. A prediction made at the end of one packet is used by the next packet without a new `predict`. Token frames continue over packets by the valid lengths
- [x] run the gate

### Task 6: words

- [x] `src/words.rs`: `pub struct Vocabulary` read from `vocab.txt`: exactly 1024 lines, one piece per line, id is the line number from 0. Any other count is an error
- [x] `pub struct Words` per lane: `push(&mut self, tokens: &[Token]) -> Option<Held>`, called once for every encoded packet and never for a record, and `finish(&mut self, tokens: &[Token]) -> Option<Held>`, `Held { first: u64, last: u64, text: String }`, as in "Words"
- [x] tests with a small vocabulary written in the test: a word at the end of a packet waits for the next piece that starts a word. A packet without tokens releases what is held, and a piece without the word mark that comes after it is released later with no space in front, so the two texts concatenated are the word. Punctuation without the word mark stays with its word. Id 0 is written as `⁇` between spaces. A text that starts a word starts with a space. More than 64 held pieces are released without a word start. `finish` releases the held pieces and its own tokens as one, and a second `finish` gives nothing
- [x] run the gate

### Task 7: a unit's place on the timeline

- [x] `src/place.rs`: `pub struct Placer` per lane with `new(rate: Rate, base: u64)`, `fed(&mut self, end: u64)` and `place(&mut self, first: u64, last: u64) -> Option<(u64, u64)>`, as in "Positions"
- [x] tests: 48000 Hz, base 0, frames 0 to 0 give 0 to 1920. A unit whose first frame is the previous unit's last frame starts at the previous end and is not empty. The same when the previous unit was placed earlier and `fed` then stopped 160 samples of 16 kHz after that frame's end, which is the least the engine can have received: the later unit is not empty. An end past what was fed is cut to it and the unit is not empty. A unit with no room left gives `None`. A base after a gap shifts everything. 44100 Hz gives 1764 per frame and never goes back. A frame number near `u64::MAX` does not overflow
- [x] run the gate

### Task 8: the model directory and the sessions

- [x] add `ort` as in "The runtime". `src/model.rs`: `pub fn session(environment: &Environment, path: &Path) -> Result<Session, ModelError>` with the options from "The runtime". Every session of the worker is opened through it
- [x] `pub fn manifest(dir: &Path) -> Result<Manifest, ModelError>`: reads `manifest.json` as in "The model directory", checks the format number, that `files` names exactly the five files, that each exists with the listed size, that the state lists have 4 and 54 shapes, and that every shape has 3 or 4 dimensions, all above 0. It hashes nothing
- [x] `pub fn check(expected: &[Port], found: &[Port]) -> Result<(), ModelError>`, pure, over `Port { name, kind, dims }`: every expected port is present by name with the same element type, the same number of dimensions and the same fixed dimensions. A dimension that is dynamic in the graph matches any expected value. An input of the graph that the table does not name is an error
- [x] `pub struct Model` with `Model::open(dir)`: the manifest, the four sessions, each checked against the table in "The graphs", and the vocabulary. `ModelError` has one variant per cause
- [x] `Model` has `pub fn fresh(&self) -> Result<LaneState, EngineError>` and `pub fn encode(&mut self, state: &mut LaneState, mel: &[f32], frames: usize) -> Result<Encoded, EngineError>` as in "The acoustic step", and implements `Scorer`. Tensors of a lane's state stay `DynValue`s taken from the outputs by name. Every output is checked before it is read: the element count against its shape, `encoded_lengths` against the width, and exactly 16 when the call had 64 real mel frames (measured on the installed model: 64 give 16 from the first call on, 40 give 10, 1 gives 1), because every position rests on a token frame being 640 samples. 1025 values from the joint, 320 from the decoder. A mismatch is an `EngineError`, never a panic
- [x] tests: `check` with a missing port, a wrong type, a wrong rank, a wrong fixed dimension, a dynamic dimension, an extra input. `manifest` on an empty directory, on a wrong format number, on a sixth file, on a file that is shorter than listed, on a shape with a zero. `Model::open` on a directory that does not exist gives the missing-directory variant
- [x] test: `echo.onnx` through `session`: run with `a` = `[1, 2, 3]`, take `next_a` out of the outputs, pass it as `a`, get `[3, 4, 5]`
- [x] run the gate
+ deviation: the environment is also built with `with_telemetry(false)`, and lives in `model::environment()` because the runtime allows one per process
+ deviation: `check` refuses an unnamed output as well as an unnamed input; none of the four installed graphs has one

### Task 9: the engine

- [x] `src/gigaam.rs`: `pub trait Acoustics: Scorer { type State; fn fresh(&self) -> Result<Self::State, EngineError>; fn encode(&mut self, state: &mut Self::State, mel: &[f32], frames: usize) -> Result<Encoded, EngineError>; }`. `Model` implements it by calling its own methods of task 8
- [x] `pub struct Stream<A: Acoustics>`: one lane. `push(&mut self, acoustics: &mut A, samples: &[f32]) -> Result<Vec<Vec<Token>>, EngineError>`: resampler, framer, then one `encode` and one `decode` for every 64 mel frames that are ready. The answer has one entry per encoded packet and is empty when nothing was encoded. `finish(...) -> Result<Vec<Token>, EngineError>` drains the resampler, encodes the whole packets, then the rest as one packet padded with zeros to 64 with its real count, and answers all tokens together. With no mel frame left it does not call `encode`
- [x] `pub struct GigaAm<A: Acoustics>` implements `Engine` with the name `gigaam-v4`: splits the interleaved samples into lanes, gives every lane's `Placer` the record's end through `fed` before anything of that record is placed, runs the lanes in turn, calls `Words::push` once per encoded packet and places every release through `Placer`. `flush` finishes every stream and gives `Words::finish` its tokens, so a lane ends with at most one unit. `reset` replaces every lane with a fresh one whose base is the given position, and answers the error of `fresh`. `pub fn unplaced(&self) -> u64` counts the units `place` refused
- [x] tests with scripted acoustics: nothing is encoded before 64 mel frames exist. 130 frames encode two packets of 64 and keep 2. `finish` encodes the rest with the real count and a padded length, and after an exact multiple of 64 it calls `encode` zero times. Two lanes keep separate states (the fake counts per state). After `reset` a lane starts from a fresh state and its units start at the new base. One lane works. A unit never ends past the frames received. A unit that the last record of a stream releases is placed against that record's end, not the end of the record before it
- [x] test: the same samples given as records of 480 frames and as records of 30 720 frames at 48 kHz give the same units, with the same texts and the same positions
- [x] test: a unit released by a packet whose last token is on that packet's last frame, then `flush` with more tokens on the same frame, then `reset`: every token's piece is in a unit, no unit is empty, every unit ends at or before the frames received, and `unplaced` is 0
- [x] test: scripted acoustics whose `fresh` fails make `reset` fail
- [x] run the gate

### Task 10: the worker takes `--model`, the recorder passes it

- [x] `crates/speech-worker/src/main.rs`: `mimi-speech --model <dir>` starts the reader thread first, then opens the model on the main thread, then takes records and runs `GigaAm`. The reader takes audio off the pipe while the model loads. Any `ModelError` goes to stderr in one line and the process exits with `EXIT_NO_MODEL`, without a line on stdout and without waiting for the reader. Without arguments the engine is the inert one. Any other argument is a usage line on stderr and exit code 64
- [x] `src/speech.rs`: the model directory is `~/Library/Application Support/mimi/models/gigaam-v4`, from the home directory `main` already resolves. `beside` gets it as a parameter and does not look at it: every worker gets `--model <dir>`, and the worker alone judges the model. A model that is installed while the daemon runs is used by the next session
- [x] `tests/process.rs`: `--model` with a directory that does not exist exits 5 and prints no line on stdout. An unknown argument exits 64
- [x] `tests/host.rs`: the real worker with `--model` on a missing directory, through the real supervisor: the transcript has `start` and `end` with `incomplete` and `no model`
- [x] test in `src/speech.rs`: the arguments of a session are `--model` and the path
- [x] run the gate

### Task 11: the parity command, and the worker in the bundle

- [x] `crates/speech-worker/examples/parity.rs` and the task `speech-parity` in `.mise.toml` (`cargo run --release -p speech-worker --example parity --`), as in "The parity command"
- [x] run `mise run speech-parity`: it passes on this machine
- [x] `scripts/bundle.sh`: the worker binary is the file `mimi-speech` next to the main binary it is given. It is copied to `Contents/MacOS/mimi-speech`. Inside the existing branch that signs, it is signed before the bundle with the same options as the bundle (`--force --timestamp --options runtime --sign "$identity"`), with `--identifier dev.pkarpovich.mimi.speech` and no entitlements. A missing worker binary is an error. The script's existing `codesign --verify --strict --deep` covers it
- [x] `.github/workflows/ci.yml` and `release.yml`: where `Swatinem/rust-cache@v2` is used, its `cache-directories` input names `~/Library/Caches/ort.pyke.io`, so the downloaded runtime is restored together with `target`
- [x] verify locally: `cargo build --release`, then `scripts/bundle.sh` into a directory made by `mktemp -d`, never `/Applications`: the script removes `<out-dir>/Mimi.app` before it writes, and the installed application must not be touched, started or stopped. Sign the worker and the bundle ad hoc with `--options runtime --timestamp=none --sign -` (by hand if the script signs only with a real identity). `codesign --verify --strict --deep` passes on the bundle, `Contents/MacOS/mimi-speech --model /nonexistent` exits 5, and `mise run speech-parity -- --worker <the bundled mimi-speech>` passes: the hardened runtime does not stop ONNX Runtime
- [x] run the gate

### Task 12: verify acceptance

- [x] run `mise run speech-parity` again on the final code: it passes
- [x] run the whole suite 3 times in a row: `mise run check` is green every time
- [x] the unsafe greps of `CLAUDE.md` pass, and `rg -n 'unsafe' crates` finds only `forbid(unsafe_code)`
- [x] `git diff <starting commit> -- mimi.entitlements build.rs src/capture src/writer.rs src/sink.rs src/sink src/finish.rs src/hook.rs` is empty: the recorder's own path is untouched
- [x] every requirement of the Overview is met: read it again line by line against the code. One exception: "at most two packets" is not a bound of the code, see below
+ parity on the final code: load 3.3 s, 9.4 times real time per lane, peak footprint 1.11 GB (`/usr/bin/time -l`), binary 28.3 MB. Not measured again: the comparison with the default device policy
+ the word hold, simulated from `parity/tokens.json`: 72, 101 and 11 pieces waited 0, 1 and 2 packets (p50 0.64 s, p95 1.28 s)
! "at most two packets" is not enforced: "Words" releases nothing while each next packet brings only continuation pieces of the last word, and the limit of 64 pieces does not act when a word start is held. The hold ends at the next word start or at a packet without tokens. For the user: reword the Overview or add a cap to "Words"
+ resolved after the run, both ways: the Overview states the hold as a measurement, and the limit of 64 pieces now counts the word in progress, with or without a word start in it

### Task 13: documentation

- [x] `README.md`: the live transcript needs a model. How to build it with `scripts/speech-model.fish`, where it lives, what it costs while a meeting runs (about 1.1 GB and under half a core at low priority), what a transcript says when the model is absent, and that the audio never leaves the machine
- [x] `CLAUDE.md`: the module layout of `speech-worker`, and one section with the rules that were measured: the mel is computed outside the graphs, the context is given as 16 frames and never read from the manifest, state tensors are bound by name, the device policy is set to the CPU on every session, no LTO while `ort` is at rc.15, only the host makes gaps. It also says how the three files in `crates/speech-worker/tests/data` are made, as one command that was run and gave the same bytes: `uv run --no-project --python 3.12 --with-requirements scripts/speech-model/requirements.txt --with "gigaam @ git+https://github.com/salute-developers/GigaAM.git@<the commit in scripts/speech-model.fish>" python -I scripts/speech-model/fixtures.py crates/speech-worker/tests/data`
- [x] run the gate
+ since task 11 `Mimi.app` ships the worker: the sentence of `CLAUDE.md` that says it does not, and the one that calls the worker inert, are out of date
+ README and `CLAUDE.md` state the word hold as measured, not as a bound
+ the cost in the README was measured again on a paced two-lane stream at 48 kHz: 0.42 of a core, peak footprint 1.10 GB. The fixtures command gave the committed bytes

## Technical Details

### The runtime

- `ort = { version = "=2.0.0-rc.15", default-features = false, features = ["std", "download-binaries", "tls-native", "api-31", "coreml"] }`. This is the set the measurement was built with. Every prebuilt runtime for `aarch64-apple-darwin` in this release carries CoreML, so the feature must be on. It links ONNX Runtime 1.31.0 statically. No `[profile]` with LTO is added: pykeio/ort#681 reports that the release link fails under LTO on macOS (not reproduced here).
- One environment for the process: `ort::init().with_name("mimi-speech").build()`.
- Every session: `Session::builder(&environment)?.with_auto_device(AutoDevicePolicy::PreferCPU)?.with_intra_threads(2)?.with_inter_threads(1)?.commit_from_file(path)?`. The builder of this release sets the policy `MaxEfficiency` by itself. Measured on the same clip without the call: the load takes 7.5 s instead of 3.2 s, the speed is 6.4 instead of 9.4 times real time, the peak is 1.26 GB instead of 1.10 GB, and no error says so.
- `Session::run` takes `&mut self` and a `Vec<(String, SessionInputValue)>`. `SessionInputValue::from(&value)` borrows a `DynValue`. `outputs.remove(name)` gives an owned `DynValue`. `value.try_extract_tensor::<f32>()` gives `(&Shape, &[f32])`. `Tensor::from_array((vec![1_i64, 64, n], data))?.into_dyn()` makes an input.

### The model directory

`~/Library/Application Support/mimi/models/gigaam-v4/`:

- `manifest.json`, written last by the script, which claims `gigaam-v4.building` with a `mkdir` that fails when it exists, builds the directory there, renames it into place, and refuses to run when the destination exists. It checks the checkpoint's SHA-256 before PyTorch reads the file, and the SHA-256 of the vocabulary it writes: `{ "format": 1, "frontend_states": [[1,1,2,64], [1,16,1,64], [1,32,1,31], [1,64,2,15]], "states": [54 shapes], "files": { "stream_frontend.onnx": { "bytes": n }, "stream_step.onnx": ..., "decoder.onnx": ..., "joint.onnx": ..., "vocab.txt": ... }, "source": { ... } }`. The worker reads `format`, the two state lists and `files`. The directory is the user's own and is trusted like the bundle: sizes catch a broken copy, not a planted file.
- `parity/clip.f32` (16 kHz, mono, float32 little endian, synthetic speech) and `parity/tokens.json` (`{ "tokens": [...], "frames": [...], "text": "..." }`) from the vendor's Python loop.

### The graphs

| file | inputs | outputs |
|---|---|---|
| `stream_frontend.onnx` | `features` f32 `[1, 64, T]`, `feature_lengths` i64 `[1]`, `front_0` .. `front_3` f32 with the manifest's shapes | `pre_encoded` f32 `[1, F, 768]`, `encoded_lengths` i64 `[1]`, `next_front_0` .. `next_front_3` |
| `stream_step.onnx` | `features` f32 `[1, F, 768]`, `feature_lengths` i64 `[1]`, `context_frames` i64 `[1]`, `position` i64 `[1]`, `cache_valid` i64 `[1]`, `cache_0` .. `cache_53` f32 with the manifest's shapes | `encoded` f32 `[1, 768, F]`, `encoded_lengths` i64 `[1]`, `next_position` i64 `[1]`, `next_cache_valid` i64 `[1]`, `next_cache_0` .. `next_cache_53` |
| `decoder.onnx` | `x` i64 `[1, 1]`, `hi` f32 `[1, 1, 320]`, `ci` f32 `[1, 1, 320]` | `dec` f32 `[1, 1, 320]`, `ho`, `co` f32 `[1, 1, 320]` |
| `joint.onnx` | `enc` f32 `[1, 768, W]`, `dec` f32 `[1, 320, 1]` | `joint` f32 `[1, W, 1, 1025]` |

`T`, `F` and `W` are dynamic. Dimensions that the graph reports as dynamic are not compared, but the number of dimensions always is.

### The log-mel

- Input is 16 kHz. Frame `i` covers samples `160 * i` to `160 * i + 320`. No padding, no centering.
- Window: `0.5 - 0.5 * cos(2 * pi * n / 320)` for `n` in 0..320.
- Power spectrum: 161 bins, `|X[k]|^2` of the windowed frame. A direct transform over precomputed cosine and sine tables in `f64` is what was measured, and it costs about 1 percent of a core per lane. No FFT dependency.
- Filterbank: 64 triangular filters, HTK scale, 0 to 8000 Hz, no normalization. `mel(f) = 2595 * log10(1 + f / 700)`. The 66 points are evenly spaced in mel from `mel(0)` to `mel(8000)` and converted back with `700 * (10^(m / 2595) - 1)`. Bin `k` has the frequency `8000 * k / 160`. The weight of filter `m` at frequency `f` is `max(0, min((f - p[m]) / (p[m+1] - p[m]), (p[m+2] - f) / (p[m+2] - p[m+1])))`.
- Value: `ln(clamp(sum, 1e-9, 1e9))`, stored as `f32`. A frame is 64 values, filter 0 first.

### The acoustic step

- A lane's state: the four frontend tensors and the 54 cache tensors, all zeros at the start with the manifest's shapes, `position` 0 and `cache_valid` 0.
- `encode(mel, frames)`: `frames` is the real count, from 1 to 64. It is never called with 0. The input `features` is `[1, 64, 64]`, laid out filter by filter (`features[m * 64 + t]`), padded with 0.0. `feature_lengths` is `[frames]`. The measurement fed exactly 64 mel frames per call, so the engine does the same and never joins two packets into one call.
- The frontend's `pre_encoded` and `encoded_lengths` go into the step as `features` and `feature_lengths`, as the tensors they are. `context_frames` is `[16]`. `position` and `cache_valid` are the lane's.
- After the step: `front_i` becomes `next_front_i`, `cache_i` becomes `next_cache_i`, `position` becomes `next_position`, `cache_valid` becomes `next_cache_valid`. Binding is by name, never by position or shape.
- `Encoded` is the step's `encoded` with its `encoded_lengths`: `valid` frames of 768 values, value `c` of frame `t` at `data[c * F + t]`. Frames past `valid` are never decoded.

### The greedy loop

- The blank id is 1024. There are 1025 classes.
- A decoder keeps, for the life of its lane: the last token (none at first), the committed hidden state `(h, c)` (zeros at first), a pending prediction with its own `(h, c)` (none at first), and the frame offset (0 at first).
- For one `Encoded`: `t = 0`, `repeats = 0`. While `t < valid`:
  - with no pending prediction, call `predict`: label is the last token, or the blank when there is none, and the state is the committed one. The result is the pending prediction.
  - `best(frame t, prediction)` is the index of the largest of the 1025 values, the first one on a tie.
  - blank: `t += 1`, `repeats = 0`. The prediction stays.
  - anything else: emit `Token { id, frame: offset + t }`. The last token is this one. The committed state is the prediction's `(h, c)`. The prediction is dropped. `repeats += 1`. When `repeats` reaches 10: `t += 1`, `repeats = 0`.
- After the loop: `offset += valid`.
- `predict` runs `decoder.onnx` with `x = [[label]]`. `best` runs `joint.onnx` with `enc` as the 768 values of the frame in `[1, 768, 1]` and `dec` as the 320 values in `[1, 320, 1]`.

### Words

- A piece that starts with `▁` (U+2581) starts a word.
- `push(tokens)` is one encoded packet. The tokens join what is held. With no new tokens, everything held is released: the speaker may have stopped, and the last word must not wait for the next one. Otherwise everything before the last word-starting piece is released, and that piece with what follows it stays held. The word in progress is what stays held, or everything held when no held piece starts a word. Once it is longer than 64 pieces, everything held is released.
- `finish(tokens)` releases the held pieces and the tokens together as one release.
- A release is `Held { first, last, text }`: the frames of its first and last token, and the text: the pieces joined, every `▁` replaced by a space, id 0 written as ` ⁇ `. Nothing is trimmed. So the texts of one lane, written one after another with nothing between them, are exactly what the vendor's decoder gives for the lane, and a word that a silent packet cut in two is whole again for the reader. A release with no pieces is not returned.

### Positions

- A token frame is 640 samples at 16 kHz. In frames of the recorder's rate: `at(frame) = base + frame * 640 * rate / 16000`, computed in `u128` and saturated into `u64`, rounded down.
- `place(first, last)`: `start = max(at(first), previous_end)`, `end = min(max(at(last + 1), start + 1), fed)`. Otherwise `previous_end = end`.
- Why a unit always has room. A packet is encoded only when its 64 mel frames exist, and the last of them needs 160 samples of 16 kHz past the end of the packet's last token frame. The resampler gives an output sample only after the input it stands for was received. So for every unit released while audio flows, `at(last + 1)` is at least `160 * rate / 16000` frames below `fed`, whatever the size of the records, and the cut at `fed` never acts. It acts only in `flush`, where the last packet is padded. `flush` gives one unit per lane, and the unit before it ended below `fed` by that margin, so its `start` is below `fed` and it is not empty. Record sizes therefore cannot change a position, and the test of task 9 with two record sizes holds that.
- `start >= end` means a defect in the engine. `place` answers `None`, the engine counts it in `unplaced`, writes one line to stderr and leaves the unit out, and the transcript goes on. The parity command fails when the count is not 0.
- `fed` is the end of the last `pcm` record the engine received. `base` is 0, or the end of the last gap.

### The parity command

`mise run speech-parity` runs `examples/parity.rs`. An absent model directory is an error and a non-zero exit.

- One `Stream` over the real model: `parity/clip.f32` at 16 kHz in pieces of 10 240 samples, then `finish`. It fails unless the token ids and the token frames equal `parity/tokens.json` and the pieces of the tokens, joined as "Words" says and with leading spaces removed, equal its `text`. It prints the first token that differs.
- One `GigaAm` with two lanes that both carry the clip, at 16 kHz, in records of 160 frames. It fails unless both lanes give the same texts, the texts of a lane concatenated equal `text` after leading spaces are removed, no unit overlaps the one before it on its lane, and `unplaced` is 0. A second run calls `flush` and `reset` in the middle of the clip and fails unless the units after it start at or after the reset position and `unplaced` is still 0.
- Speed: the load time and the speed of the two-lane run per lane are printed. They are not a pass condition: the machine that runs the command is not idle, and the tokens prove the engine whatever the scheduler does. Measured: 9.2 times real time per lane under a load average above 30.
- With `--worker <path>`: it also starts that binary with `--model`, sends `hello` for 16 kHz and one lane, the clip as `pcm` records of 160 frames and `end`, and fails unless it reads `ready` with the engine `gigaam-v4`, phrases whose texts concatenated equal `text` after leading spaces are removed, `bye`, and exit code 0. One thread writes stdin while the main thread reads stdout, because the clip is larger than a pipe. Stderr is inherited. The whole exchange has 120 s: after that the child is killed, reaped, and the command fails.

### Why the worker reads ahead

The recorder's tee holds 512 blocks, about 5 s of audio at the usual block size. The model takes about 3 s to load, and a slow load could pass what the tee and the pipe hold, so a session would start with a gap. With a reader thread the worker takes records off the pipe at once and the engine works through them in order. The backlog blocks when it holds 10 s of audio at the session's rate (at the protocol's largest rate and lane count that is 61 MB, and 3.8 MB for two lanes at 48 kHz): then the feed's write stops, the tee fills, and the host makes the gap. A write that stays blocked for the host's stall time ends the worker instead: the bound is on audio, not on the engine's time. The worker never invents one, because the monitor refuses a gap line the host did not ask for. The cost is stated: a worker that is slower than real time for a long while shows it as a transcript that runs up to 10 s late before the first gap appears.

+ found in review: a run of fewer than 32 mel frames is not encoded. Every run is padded to a whole packet, so a worker that fell behind at 24 kHz paid a packet per lane for each 21 ms block between two gaps and never caught up. Measured after the change: 0.44 ms per gap and block at 24 kHz, 0.39 ms at 48 kHz. An encoded run costs about 125 ms for two lanes, so the threshold is 32 frames and not lower: runs of 117-128 ms cost as much as they last
+ found in review: a gap record weighs 20 in the backlog instead of 1, so that the unanswered gaps stay under the host's `GAPS_MAX`

## Post-Completion

- On GitHub, after the push: CI is green on a cold cache (the first run of the branch) and again on a second run with a restored cache. A failure of the second run with "could not find native static library `onnxruntime`" means the runtime's cache directory was not restored with `target`.
- A real meeting with `live_transcript` on, at 48 kHz and with AirPods at 24 kHz: the transcript follows the speech, the positions match the recording, the worker's footprint and CPU are near the measured values.
- The release pipeline signs and notarizes the bundle with the worker inside. Gatekeeper's verdict is checked by the existing step. After the first release, `mise run speech-parity -- --worker /Applications/Mimi.app/Contents/MacOS/mimi-speech` is the check that the notarized worker runs the model.
- Follow-ups that are not in this plan: skipping packets of digital silence, an int8 model (229 MB, about half the memory, 2-3 points more word disagreement), a download of a published model.
