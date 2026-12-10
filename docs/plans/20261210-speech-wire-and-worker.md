# The speech wire format and an inert worker

## Overview

mimi is going to transcribe a meeting while it runs, so that a program can follow the meeting from a file that grows. The engine that turns audio into text will run in a process of its own: a second executable shipped in the same bundle, started by the recorder once per session, fed PCM on its stdin, answering with phrases on its stdout. A crash, a hang or a memory leak in that process then costs the transcript of one meeting and never the recording.

This plan builds the part of that design that needs nothing from the recorder: the wire format between the two processes, as a library with no I/O in it, and a worker executable that speaks the format and recognizes nothing. The recorder side - the tee from the writer thread, the supervisor, the transcript file, the bundle and its signature - is the next plan on the same branch, and the two are one topic and one pull request.

Why the worker comes first and inert: the recorder side can only be proven against a real child process, and every rule of the format (where a record ends, what a gap is, when the stream is over) has to be settled before either side is written against it. The engine is chosen later from a measurement; nothing here depends on it.

Key properties:

- The format is defined by bytes, not by Rust types: little-endian integers of stated width, JSON where a record carries fields. A worker in another language can speak it.
- One clock in both directions: frames of the PCM the recorder sends, counted from the first frame of the stream, in half-open ranges.
- Every length is checked against a hard limit before anything is allocated.
- Lost audio is a record of its own. Nothing is ever concatenated across a gap.
- Only an explicit end record lets the worker say the session was complete. An input that just stops means the recorder is gone.
- The recorder's package gains no dependency and no code. `Mimi.app` holds the files it holds today, and the dependency tree of `mimi` is unchanged.

### Non-goals

- No change to any file under `src/`. The recorder does not use the library yet.
- No speech recognition, no model, no resampling, no voice activity detection.
- No change to `scripts/bundle.sh`, `scripts/build-signed.sh`, the entitlements or the release artifacts. The worker is built and not shipped.
- No partial phrases and no word timings. A phrase is final when it is printed.
- No fault-injection switches in the worker. The recorder-side tests will use shell fakes, as the hook's tests do.
- No promise that the format is stable. It is version 1 of something that has had one side written against it.

### Rejected alternatives

- **A second `[[bin]]` or `src/bin/` in the `mimi` package** - `build.rs` embeds the daemon's `Info.plist` into every executable of its package, so the worker would carry the daemon's bundle identifier and its microphone usage strings. Cargo dependencies also belong to a package, not to a target: the engine's runtime would enter the recorder's dependency graph.
- **One member crate with a library and a binary** - the recorder will depend on the library. The day the engine becomes a dependency of that package, it becomes a dependency of the recorder.
- **`--workspace` in `.mise.toml`** - `default-members` does the same for `mise run check`, for CI and for a plain `cargo test`, and changes one file instead of two.
- **A version in `[workspace.package]`** - `scripts/bundle.sh` reads the first `^version` line of the root `Cargo.toml` and cuts it at the quotes.
- **Milliseconds on the wire** - two clocks, and a rounding rule both sides would have to share. Frames are exact; the recorder derives milliseconds for the transcript with one function.
- **End of input as the end of the session** - the worker could not tell a finished meeting from a recorder that was killed.
- **Reading lines with `read_line` and checking the length afterwards** - the line is already in memory by then. The limit has to be inside the reader.
- **`bincode` or any Rust-layout encoding** - the engine may turn out to be reachable only from Swift.

## Skills to invoke

Load each skill below with the Skill tool and follow its conventions before implementing any task in this plan.

- `rust-style` - every Rust file follows it.

## Context (from discovery)

Read on `main` at `3f25df0`.

- `Cargo.toml` - one `[package]` named `mimi`, edition 2024, no `[workspace]`. It locks `serde 1.0.229`, `serde_json 1.0.151`, `thiserror 2.0.20`.
- `build.rs` - emits `cargo::rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,...` (line 18), which applies to every executable of the `mimi` package and to no other package.
- `.mise.toml` - `check` runs `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, all without `--workspace`. It has no `[tools]`, so CI's clippy is the runner's stable and is newer than the local one.
- `.github/workflows/ci.yml` - runs `mise run check` and nothing else.
- `.github/workflows/release.yml` - the step "Tag matches the crate version" reads `["packages"][0]["version"]` from `cargo metadata --no-deps` (lines 32-40).
- `scripts/bundle.sh` - takes `<binary> <out-dir> [identity]`, copies one executable to `Contents/MacOS/mimi`, reads the version with `grep -m1 '^version' Cargo.toml | cut -d'"' -f2` (line 23).
- `CLAUDE.md` - the unsafe containment grep scans `src` only; "Tests live inline in a `#[cfg(test)] mod tests` block at the bottom of the file they cover"; "What has no pure core is tested against the real thing".
- Measured in a throwaway workspace on 2026-12-10: with `[workspace] members` and no `default-members`, `cargo test` and `cargo clippy --all-targets -- -D warnings` check the root package only, and a member with dead code and a test that does not compile passes both. With `default-members` naming all three packages both commands cover them. `cargo metadata --no-deps` then lists the members before `mimi`. `CARGO_BIN_EXE_<name>` is defined for integration tests of the package that owns the binary and for nothing else: not for unit tests, not for another package.
- The PCM the recorder will send, for orientation only: `writer::write_block` folds the microphone and the system mixdown into interleaved stereo and settles it at one client rate for the life of the file; a block is at most 4096 frames before resampling and can be longer after it. The rate is known only when the first block arrives.

## Development Approach

- **Testing approach**: regular - implement, then tests, within the same task.
- Complete each task fully before moving to the next.
- Make small, focused changes.
- **CRITICAL: every task MUST include new/updated tests** for code changes in that task; tests are listed as separate checklist items and cover success and failure paths.
- **CRITICAL: all tests must pass before starting the next task** - `mise run check` is the gate, not `cargo test` alone.
- **CRITICAL: update this plan file when scope changes during implementation.**
- Every item a task adds is either `pub` in the library or has a caller in that same task. The gate runs clippy with `-D warnings`, and an unused private item is dead code there.
- The library has no I/O: no `Read`, no `Write`, no `Child`, no thread. It takes byte slices and returns values. Whoever owns a pipe feeds it.
- No test sleeps to prove an order. A test that waits for a process polls `try_wait` against a deadline, does its pipe I/O on other threads, and kills and reaps the child on every path, including a failed assertion.

## Code-Quality Rules (verify before marking each task complete)

**rust-style:**
- `for` loops with mutable accumulators, not iterator combinator chains.
- `let ... else` for early exits; `if let` only when the branch is short and there is no else.
- Shadow through transformations; no `raw_`, `parsed_`, `trimmed_` prefixes.
- Newtypes over meaningful strings, enums over `bool` parameters and `bool` fields.
- Match every variant explicitly - no `_ =>` arms, no `matches!`. Destructure structs and tuples explicitly.
- No comments. A comment is justified only when the WHY cannot be recovered from the code; this plan and `CLAUDE.md` carry the reasoning.
- `///` only on an item another module or crate calls, one sentence, starting with the item's name.
- A library returns its own error enum built with `thiserror`. The worker's `main` maps errors to exit codes; it does not panic.

**This repository:**
- Both new crates start with `#![forbid(unsafe_code)]`.
- Unit tests live inline in `#[cfg(test)] mod tests` at the bottom of the file they cover. The one exception is `crates/speech-worker/tests/process.rs`: Cargo gives the path of a built executable only to an integration test of its own package.
- No `#[allow(dead_code)]` and no new lint suppression of any kind.
- No arithmetic on a length or a position read from the wire without a checked operation.

**Per-task gate:**
1. `mise run check` is green.
2. `cargo +1.100.0 clippy --all-targets -- -D warnings` is green (CI runs a newer toolchain than the local default).
3. `! grep -rn 'unsafe' src --include='*.rs' | grep -vE '^src/(macos/|capture/tap\.rs|writer\.rs)'` passes, and `grep -rn 'unsafe' crates --include='*.rs'` prints only the `forbid` lines.
4. `git diff --stat origin/main -- src build.rs scripts mimi.entitlements` is empty.
5. Only after 1-4: mark the task's checkboxes.

## Testing Strategy

- **Unit tests**: required for every task. The library is tested on byte slices; the worker's loop is tested with `std::io::Cursor` as input and a `Vec<u8>` as output.
- **Golden bytes**: the encodings are asserted against byte arrays written out in the tests, not against the decoder. A round trip alone cannot catch an encoder and a decoder that are wrong in the same way.
- **One process-level test file** runs the built worker, because exit codes and a closed stdout cannot be reached through the loop alone. Fragmented input is proven in the decoder's and the loop's unit tests: a pipe does not promise to deliver the pieces it was written in.
- **No e2e suite** in this project.

## Progress Tracking

- Mark completed items with `[x]` immediately when done.
- Add newly discovered tasks with a `+` prefix.
- Document issues and blockers with a `!` prefix.
- Update the plan if implementation deviates from the original scope.

## Solution Overview

Two workspace members beside the recorder's package.

1. **`crates/speech-protocol`** (library, package `speech-protocol`) - the records the recorder sends, the lines the worker answers with, an incremental decoder for each direction, and the conversion from frames to milliseconds. Dependencies: `serde`, `serde_json`, `thiserror`, at the versions the lock file already holds.

2. **`crates/speech-worker`** (binary `mimi-speech`, package `speech-worker`) - a loop over any reader and any writer that validates the stream and prints one deterministic phrase per second of audio per lane, and a `main` that runs it on stdin and stdout. Dependencies: `speech-protocol`, `thiserror`.

The root `Cargo.toml` becomes a workspace with `default-members` naming all three packages, so the existing check and CI cover the new crates without a change. The release workflow's version check selects the package by name.

## Technical Details

### Records: recorder to worker

Every record starts with a header of 24 bytes, integers little-endian:

| offset | width | field | meaning |
|---|---|---|---|
| 0 | 4 | magic | the bytes `m` `i` `m` `i` |
| 4 | 1 | kind | 1 hello, 2 pcm, 3 gap, 4 end |
| 5 | 3 | reserved | zero |
| 8 | 4 | frames | u32 |
| 12 | 8 | position | u64, the index of the record's first frame |
| 20 | 4 | payload length | u32, bytes that follow the header |

| kind | frames | position | payload |
|---|---|---|---|
| hello | 0 | 0 | JSON, at most `HELLO_MAX` = 4096 bytes |
| pcm | 1 to `FRAMES_MAX` = 65536 | first frame | `frames * lanes * 4` bytes: interleaved `f32` little-endian |
| gap | 1 or more | first lost frame | none |
| end | 0 | one past the last frame of the stream | none |

A wrong magic, an unknown kind, a non-zero reserved byte, a length over its limit, and a payload length that disagrees with the kind are errors of the header, found before the payload is read. Limits are checked first, so within them `frames * lanes * 4` is at most 2 MiB and cannot overflow; the arithmetic is checked all the same, and so is `position + frames`. The lane count comes from hello, so decoding a pcm header takes it as an argument, and `Records` refuses a pcm record that arrives before hello: there is nothing to check its length against.

The hello payload: `{"protocol": 1, "rate": 24000, "lanes": 2}`. `protocol` is the format's version; `rate` is the PCM rate in Hz, a `u32` from `RATE_MIN` = 8000 to `RATE_MAX` = 192000; `lanes` is the number of interleaved channels, 1 to 8. How the recorder turns its own rate into that integer is the recorder side's decision. Fields the reader does not know are ignored, so a field can be added without a new version.

The recorder sends hello when it knows the rate, which is when the first block of audio exists. A worker therefore waits for hello without a deadline of its own.

### The frame clock

A position is a count of frames from the first frame of the stream, at the rate hello gave. A record covers the half-open range `[position, position + frames)`. The ranges of consecutive pcm and gap records are contiguous: each starts where the one before ended, and the first starts at 0. The end record's position equals where the last range ended. A range whose end does not fit a `u64` is an error.

`millis(frames, rate) -> Option<u64>` converts a position for a reader of the transcript: `frames * 1000 / rate` computed in `u128`, rounding down. It answers `None` for a rate of 0 and for a result that does not fit a `u64`; it never wraps. It is the only place where the two units meet.

### Lines: worker to recorder

One JSON object per line, UTF-8, ended by `\n`, at most `LINE_MAX` = 16384 bytes with the newline. stdout carries nothing else.

| line | fields |
|---|---|
| `ready` | `protocol` (the version the worker speaks), `engine` (a name; `"inert"` here) |
| `phrase` | `lane` (0-based), `id` (u64, increasing over the session), `start`, `end` (frames, half-open), `text` |
| `gap` | `start`, `end` (frames, half-open) |
| `bye` | `position` (frames; equals the end record's) |

The object is tagged by a `kind` field: `{"kind":"ready","protocol":1,"engine":"inert"}`. Fields the reader does not know are ignored. An unknown `kind` is an error.

`ready` means the worker accepted hello, and nothing more. What a worker that needs time to load an engine does with the audio that arrives meanwhile is decided with the recorder side. One rule is fixed now: a worker that discards audio says so with a `gap` line, never silently.

`id` is strictly increasing over everything a worker prints in a session, across lanes. Whether a `lane` exists, whether a range is in order and whether an `id` repeats are checks of whoever holds the session's state - the worker when it prints, the recorder when it reads - and not of the line decoder, which only knows one line.

### Decoders

Both are values fed with whatever bytes a read returned, in pieces of any size, and both hand back one item at a time: a call takes a slice and answers how many bytes of it were consumed and at most one record or one line. The caller calls again with the rest. Neither keeps the caller's slice, and neither holds more than the one record or line it is assembling.

- `Records` yields records. After the input ends, `finish` says whether it ended between two records or inside one. The first is a clean boundary; the second is a truncated stream. It remembers the lane count from hello and refuses a second hello.
- `Lines` yields lines. It refuses a line longer than `LINE_MAX` as soon as the limit is passed, without waiting for a newline; a line of exactly `LINE_MAX` bytes with its newline is valid. It refuses a line that is not UTF-8 or not a known object. After the input ends, `finish` reports bytes without a newline as a truncated line.

Neither reads a length from the wire into an allocation before checking it against its limit.

### The worker's rules

- The first record must be hello, with a `protocol` the worker speaks. It answers `ready`.
- A pcm or gap record must start where the previous range ended, and the end record's position must equal where the last range ended. Anything else - an overlap, a hole without a gap record, a second hello, an end at another position - is an error.
- The inert engine: for each lane it prints one phrase for every `rate` frames of contiguous audio, `[n * rate, (n + 1) * rate)` counted from the start of the contiguous run, with the text `"<frames> frames"`.
- On a gap record it first prints, per lane, a phrase for the audio it holds that has not been printed yet, then the `gap` line, and starts a new run at the gap's end. No phrase spans a gap.
- The end record is the last thing the worker reads. On it the worker prints the pending phrases the same way, then `bye`, and exits 0. Bytes that follow the end record are never looked at, so the outcome is the same however the pipe cuts the bytes into reads, and `bye` does not wait for the recorder to close the pipe. The recorder sends end, closes the worker's stdin, and reads until `bye`.
- Output is flushed after every line.

Exit codes of `mimi-speech`:

| code | meaning |
|---|---|
| 0 | end record received, `bye` printed |
| 2 | the stream broke a rule or could not be decoded; one line on stderr says which |
| 3 | the input ended without an end record, or could not be read: the recorder is gone |
| 4 | a line could not be written: the reader is gone |

Rust ignores `SIGPIPE`, so a closed stdout arrives as a write error and is code 4, not a signal and not a panic.

### Workspace

```toml
[workspace]
members = ["crates/speech-protocol", "crates/speech-worker"]
default-members = [".", "crates/speech-protocol", "crates/speech-worker"]
```

Both members: `version = "0.0.0"`, `publish = false`, `edition = "2024"`. The root package keeps its own `version` line, first in the file, as `scripts/bundle.sh` expects.

The worker's place at run time, for the next plan and for nothing in this one: beside the recorder's own executable - `target/debug/` in development, `Contents/MacOS/` in the bundle.

## Implementation Steps

### Task 1: The workspace and the record header

- [x] add `[workspace]` to the root `Cargo.toml` with `members = ["crates/speech-protocol"]` and `default-members = [".", "crates/speech-protocol"]`; the worker joins in task 3, when it has code
- [x] create `crates/speech-protocol` (`Cargo.toml`, `src/lib.rs`) with `#![forbid(unsafe_code)]`, the header type, the record kinds, the limits as `pub const`, the error enum, `encode` of a header to its 24 bytes and `decode` from them, given the lane count, with every check of Technical Details
- [x] in `.github/workflows/release.yml`, make "Tag matches the crate version" select the package whose `name` is `mimi` instead of the first one
- [x] verify with `cargo metadata --no-deps --format-version 1` that `workspace_default_members` names both packages, and that the release step's expression, run locally, prints the version of `mimi`
- [x] write a test of each kind's header against golden bytes written out in the test
- [x] write a round-trip test per kind
- [x] write one rejection test each: wrong magic, unknown kind, non-zero reserved byte, hello payload over `HELLO_MAX`, pcm frames of 0 and over `FRAMES_MAX`, pcm payload that disagrees with `frames * lanes * 4`, a header whose frames and payload length are both `u32::MAX`, gap or end with a payload, gap with 0 frames, end with frames, a range whose end does not fit a `u64`
- [x] write a test that the largest valid pcm header (`FRAMES_MAX` frames, 8 lanes) is accepted
- [x] run `mise run check` and the per-task gate - must pass before task 2

### Task 2: Hello, the record decoder and the lines

- [x] add the hello type (serde), its limits on `rate` and `lanes`, and its encoding to and from the payload of a hello record, ignoring unknown fields
- [x] add `Records` with the one-item contract of Technical Details: a call answers the bytes consumed and at most one of hello, pcm (position, frames, samples), gap and end; `finish` tells a clean boundary from a truncated stream
- [x] add the line type (serde, tagged by `kind`), its encoding to bytes with the newline, and `Lines` with the same one-item contract, which refuses an over-long line as soon as `LINE_MAX` is passed and whose `finish` reports an unterminated line
- [x] add `millis(frames, rate) -> Option<u64>`
- [x] write golden-byte tests of a hello record and of each line
- [x] write a test that `Records` yields the same records whether the stream is fed whole, one byte at a time, or split inside a header and inside a payload
- [x] write a test that `Records` refuses a pcm record before hello and a second hello with a different lane count
- [x] write tests that `finish` reports a clean boundary after whole records, and a truncated stream after a cut inside a header and after a cut inside a payload
- [x] write tests of hello: an unknown field is accepted; `rate` below `RATE_MIN` and above `RATE_MAX`, `lanes` of 0 and of 9, invalid JSON and a payload that is not UTF-8 are refused
- [x] write tests of `Lines`: several lines in one slice handed back one per call, one line across several slices, a line of exactly `LINE_MAX` bytes accepted, one byte more refused before its newline arrives, bytes without a newline reported by `finish`, a line that is not UTF-8, an unknown `kind`, an unknown field accepted
- [x] write tests of `millis` at 24000, 44100 and 48000 Hz and at 0 frames, that `u64::MAX` frames at 8000 Hz answer `u64::MAX / 8`, and that a rate of 0 and `u64::MAX` frames at a rate of 1 both answer `None`
- [x] run `mise run check` and the per-task gate - must pass before task 3

### Task 3: The inert worker

- [x] create `crates/speech-worker` (`Cargo.toml` with `[[bin]] name = "mimi-speech"` and `path = "src/main.rs"`, `src/main.rs`) with `#![forbid(unsafe_code)]`, and add it to `members` and `default-members`
- [x] add the loop `run(input: impl Read, output: impl Write) -> Result<(), WorkerError>` with the rules of Technical Details: hello and `ready`, the contiguity check, one phrase per `rate` frames per lane with strictly increasing ids, gap, end and `bye`, nothing decoded after end, a flush after every line
- [x] make `main` run the loop on locked stdin and stdout, print one line on stderr for an error, and map each outcome to its exit code
- [x] write a test that hello at 24000 Hz with 2 lanes and 2.5 seconds of pcm in blocks of uneven length, then end, gives `ready`, two phrases per lane with the expected ranges, one shorter phrase per lane for the rest, and `bye` with the final position
- [x] write a test that a gap in the middle gives the pending phrases, then the `gap` line, then phrases that start at the gap's end, and that no phrase spans the gap
- [x] write tests that each of these is an error and prints no `bye`: pcm before hello (refused by the decoder), a second hello, a `protocol` the worker does not speak, a pcm record that overlaps the previous range, a pcm record that leaves a hole, an end record at another position, an end record at a position other than 0 right after hello
- [x] write a test that an input that ends between records without end is the "recorder is gone" outcome, and one that ends inside a record is a decoding error
- [x] write a test that the same stream gives the same output and outcome when the reader hands it over whole and one byte per read
- [x] write a test that bytes after the end record change neither the output nor the outcome
- [x] write a test that a writer answering `BrokenPipe` makes the loop return the "reader is gone" outcome without a panic
- [x] run `mise run check` and the per-task gate - must pass before task 4

### Task 4: The worker as a process

- [x] add `crates/speech-worker/tests/process.rs` with a harness that spawns `env!("CARGO_BIN_EXE_mimi-speech")` with piped stdin, stdout and stderr, writes the input on one thread and reads stdout and stderr on others, treats `BrokenPipe` on that write as the child having stopped reading and not as a failure, waits for the exit by polling `try_wait` against a deadline, and kills and reaps the child when it is dropped, so a failed assertion or a missed deadline leaves no process behind
- [x] write a test that sends hello, pcm at 44100 Hz, a gap, more pcm and end, closes stdin, and asserts the lines on stdout in order and exit code 0
- [x] write a test that closes stdin after half a record and asserts exit code 2 and one line on stderr
- [x] write a test that closes stdin after whole records without end and asserts exit code 3 and no `bye`
- [x] write a test that drops the reader of stdout and then sends only hello: the flush of `ready` fails, and the test asserts exit code 4, the one diagnostic line on stderr and no panic message
- [x] verify no test in this file reads or writes a pipe on the thread that enforces the deadline
- [x] run `mise run check` and the per-task gate - must pass before task 5

### Task 5: Verify acceptance criteria

- [x] verify every property in the Overview against the code and the tests
- [x] run `mise run check` and `cargo +1.100.0 clippy --all-targets -- -D warnings`
- [x] run `cargo build --release` and verify `target/release/mimi-speech` exists
- [x] run `scripts/bundle.sh target/release/mimi <a temporary directory>` with no identity and verify `Contents/MacOS` holds `mimi` and nothing else
- [x] verify `cargo tree -p mimi` names neither new crate
- [x] verify `git diff --stat origin/main -- src build.rs scripts mimi.entitlements` is empty

### Task 6: Update documentation

- [ ] `CLAUDE.md`: add the two crates to the module layout; add a section on the speech wire format with the reasons from this plan (why a process of its own, why its own package and not a second binary, why two members, frames as the only clock, hello when the rate is known, `ready` is not "loaded", a gap as a boundary, end against end of input and why nothing is read after end, limits inside the decoders); state that the unsafe rule for the crates is `forbid`, that `default-members` is what makes the check cover them, and why the worker crate has one integration test
- [ ] no `README.md` change: nothing is visible to a user until the recorder side exists

## Post-Completion

*Items requiring manual intervention or external systems - no checkboxes, informational only.*

**The next plan on this branch (the recorder side), after the finalization branch is merged:**
- The tee from the writer thread into a second bounded ring, with drops counted.
- The supervisor: it sends hello with the first settled block, infers gaps from positions, reads stdout on a thread of its own, stops the feed on garbage or an over-long line, and reaps the child on every path.
- `<stem>.live.jsonl`, written by the recorder alone, with milliseconds derived by `millis`.
- The worker in the bundle: signed separately, hardened runtime, its own identifier, no audio entitlement; the release job builds and verifies it.

**Before that plan is written:**
- The engine measurement on real recordings: model load time, speed at two streams, quality on mixed speech. It decides the size of the tee ring, the overflow rule and whether a local engine is used at all.
- The per-session flow line of the finalization plan, read before and after the tee is added.
