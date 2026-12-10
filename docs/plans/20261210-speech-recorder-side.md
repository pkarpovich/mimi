# The recorder side of the live transcript

## Overview

The wire format and an inert worker exist (`crates/speech-protocol`, `crates/speech-worker`). This plan builds the recorder's half: a copy of the audio the writer has just written goes to a worker process, the worker's phrases come back, and the recorder writes them to `<stem>.live.jsonl`, a file that grows while the meeting runs.

It is proven against the inert worker. No speech engine is involved and none is needed: the engine is the next step, inside the worker.

The rule from the finalization work holds here without exception: nothing beside the recorder may take the recorder down or make it wait. A worker that crashes, hangs, floods its output or never starts costs the transcript of one meeting. It never costs a block of the recording, never delays the next session and never delays the exit by more than a fixed bound.

Key properties:

- The writer thread never waits for speech. It offers each block it wrote with `try_send`; a full queue drops the block and counts it.
- The transcript's clock is the recording's: a position is the count of frames the writer wrote to the file before a block, at the writer's client rate.
- Lost audio is explicit. The feed derives every hole from positions and sends a gap record for it: at the head, in the middle and at the tail.
- Three threads per session, none of them the session loop: one writes the worker's stdin, one reads its stdout and writes the transcript, one owns the child and every deadline. A blocked write or a blocked disk cannot stop the thread that decides to kill.
- The session loop never joins anything of speech and never does its I/O: beginning a transcript only starts a thread. The exit path waits for speech for a fixed time and then leaves.
- The worker's output is not trusted. Every record is entered in a ledger before it is written to the worker, every line of the worker is checked against that ledger before it reaches the transcript, and the first violation ends the feed.
- A transcript says how it ended. A file whose last line is not `end` was cut short: by a recorder that died, or by a disk that refused the line.
- With the switch off, and with the switch on and no worker beside the executable, the recorder behaves as it does today, byte for byte in every file it writes.

### Non-goals

- No speech engine, no model, no resampling to 16 kHz. The worker stays inert.
- No worker in `Mimi.app`, no change to `scripts/bundle.sh`, `scripts/build-signed.sh`, the entitlements or the release workflow. The bundle gains the worker together with the engine, when what has to be signed is known. Until then the switch does something only for a development build, where `mimi-speech` sits beside `mimi` in `target/`.
- No restart of a worker inside a session. A dead worker ends that session's transcript.
- No memory cap. Only a real engine grows; the cap comes with it.
- No change to the sidecar, to the start record, to recovery or to the completion hook. The transcript is not part of the commit sequence, recovery does not touch it, and the hook command is not handed it.
- No promise that `<stem>.live.jsonl` is durable. A line is flushed so a reader sees it; nothing is fsynced.

### Rejected alternatives

- **The supervisor inside the `mimi` package** - its parts would have to appear in one task together with their only caller, or fail the dead-code lint between tasks. A library crate lets them be built and tested bottom-up, and keeps the recorder's diff to the tee and the wiring.
- **`capture::ring` for the tee** - it is the real-time ring: two separate tracks in fixed slots. The tee carries interleaved stereo of variable length from a thread that is not real-time. A bounded channel with `try_send` is enough.
- **A drop counter for the tee** - blocks vary in length after resampling, so a count gives neither end of a gap. Each item carries its position.
- **The worker in a process group of its own** - it has no descendants, and launchd removes the job's own group when the daemon dies. A group of its own would outlive a killed daemon until it noticed the closed pipe.
- **One supervisor thread that also writes stdin** - a worker that stops reading fills the pipe, and a thread blocked in `write` sees no deadline, no end and no shutdown.
- **Joining the supervisor in `finish_session`** - the next session would wait for the worker's goodbye. That is the wait the finalization work removed.
- **Refusing a transcript to a session that starts while the previous worker is still closing** - a whole meeting would lose its transcript to save the last phrases of the one before. The new session cancels the old worker instead. Only a third worker is refused: one running and one being killed is the bound.
- **A supervisor that watches the shutdown flag** - the flag goes up right after the last writer closes, so the last transcript of every clean exit would end as `shutdown`. The exit path gives running supervisors a fixed time to finish on their own and cancels what is left.
- **One number, the highest position sent, as what the worker may acknowledge** - it cannot tell an end record from pcm at the same position, cannot check a gap exactly, and published after the write it loses a race with a fast worker.
- **Using the worker's phrases as a progress signal** - a real engine prints nothing during silence. Progress is the pipe: a write that does not return.

## Skills to invoke

Load each skill below with the Skill tool and follow its conventions before implementing any task in this plan.

- `rust-style` - every Rust file follows it.

## Context (from discovery)

Read on the finalization branch at `1c49b73` (pull request 15) and on this branch at `50c7abe`. **This plan starts only after pull request 15 is on `main` and this branch is rebased onto it.** Task 1 verifies that.

- `src/writer.rs` - `WriterSettings { path, sample_rate, bit_rate }` (line 58); `spawn(settings, consumer, formats)` (140); `run` drains the capture ring every `DRAIN_INTERVAL` of 20 ms and calls `write_block` per block (158); `write_block` folds to interleaved stereo, settles the client rate with `conversion`, returns early on `Conversion::Unknown`, and ends with `file.write(samples, frames)` (240-286). `samples` is the scratch `stereo` or `resampled`, reused by the next block. The client rate is an `f64`, fixed by the first block for the life of the file. `Finished { error, verdict, flow }` (102).
- `src/session/mod.rs` - `Settings` (34); `start_session` reserves the file and the lease, starts capture, then spawns the writer (210-285); a failed `capture.start` removes the file and discards the lease; `finish_session` stops capture, calls `writer.finish()`, logs the flow line and hands `Recording` and the lease to the sink (287-363). `session::run` is generic over `Capture` and `Sink` and is driven in tests with fakes.
- `src/main.rs` - `run_until_exit(sink, shutdown, run, join_sink, join_recovery, join_hook)` runs the loop, raises the flag, then joins in that order (288-301), and has an order test.
- `src/sink.rs` - `reserve` and `finished` know `<stem>.aac`, `<stem>.json`, `<stem>.m4a`; `RECORDING_MODE`; `file_stem`.
- `src/config.rs` - `Config` with `deny_unknown_fields`.
- `src/hook.rs` - the pattern this plan follows for a child process: the clock is an `impl Fn() -> Instant`, the child inherits stderr, tests run real `/bin/sh` fakes and bound every wait with `try_wait` against a deadline.
- `crates/speech-protocol` - `Header`, `Kind`, `Hello { protocol, rate, lanes }`, `Rate::new(u32)` (8000 to 192000), `Lanes::new(u8)`, `Records`, `Line` (`Ready`, `Phrase`, `Gap`, `Bye`), `Lines`, `millis`, `FRAMES_MAX` of 65536, `PROTOCOL`.
- `crates/speech-worker` - prints `ready` only after hello; on end prints the pending phrases and `bye`, exits 0 and reads nothing more; exits 3 when its input ends without an end record, 2 on a broken stream, 4 when it cannot write.
- Measured in a throwaway workspace: `CARGO_BIN_EXE_<name>` exists only for integration tests of the package that owns the binary.
- A pipe holds 64 KiB. Stereo `f32` at 24 kHz is 192 KB per second.
- From the engine measurement, for sizing only: the slowest single step of a real engine took 1.2 s on this machine under load, and a model loads in 1 to 3 s from a warm disk.

## Development Approach

- **Testing approach**: regular - implement, then tests, within the same task.
- Complete each task fully before moving to the next.
- Make small, focused changes.
- **CRITICAL: every task MUST include new/updated tests** for code changes in that task; tests are listed as separate checklist items and cover success and failure paths.
- **CRITICAL: all tests must pass before starting the next task** - `mise run check` is the gate, not `cargo test` alone.
- **CRITICAL: update this plan file when scope changes during implementation.**
- Every item a task adds is either `pub` in a library crate or has a production caller in that same task. The gate runs clippy with `-D warnings`.
- No test sleeps to prove an order. Order is proven with channels and gates. A test that waits for a process polls `try_wait` against a deadline and kills and reaps on every path. Time-dependent logic takes its clock as an argument, and a test advances that clock.
- A fake worker is a `/bin/sh` command, as the hook's tests do. No fault-injection switch is added to `mimi-speech`.

## Code-Quality Rules (verify before marking each task complete)

**rust-style:**
- `for` loops with mutable accumulators, not iterator combinator chains.
- `let ... else` for early exits; `if let` only when the branch is short and there is no else.
- Shadow through transformations; no `raw_`, `parsed_`, `trimmed_` prefixes.
- Newtypes over meaningful strings, enums over `bool` parameters and `bool` fields.
- Match every variant explicitly - no `_ =>` arms, no `matches!`. Destructure structs and tuples explicitly.
- No comments. A comment is justified only when the WHY cannot be recovered from the code; this plan and `CLAUDE.md` carry the reasoning.
- `///` only on an item another module or crate calls, one sentence, starting with the item's name.
- A library returns its own error enum built with `thiserror`.

**This repository:**
- The new crate starts with `#![forbid(unsafe_code)]`. No `unsafe` is added anywhere.
- Unit tests live inline in `#[cfg(test)] mod tests` at the bottom of the file they cover. The one integration test file of this plan is `crates/speech-worker/tests/host.rs`, for the reason `tests/process.rs` exists.
- No `#[allow(dead_code)]` and no new lint suppression of any kind.
- No arithmetic on a position or a length without a checked operation.

**Per-task gate:**
1. `mise run check` is green.
2. `cargo +1.100.0 clippy --all-targets -- -D warnings` is green.
3. `! grep -rn 'unsafe' src --include='*.rs' | grep -vE '^src/(macos/|capture/tap\.rs|writer\.rs)'` passes, and `grep -rn 'unsafe' crates --include='*.rs'` prints only the `forbid` lines.
4. Only after 1-3: mark the task's checkboxes.

## Testing Strategy

- **Unit tests**: required for every task. The feed and the monitor are pure and tested on values. The supervisor is tested against `/bin/sh` fakes with an injected clock.
- **What the supervisor sends** is checked by decoding a fake's captured stdin with `speech_protocol::Records`, not by comparing bytes with the encoder's own output.
- **One end-to-end test file** drives the real `mimi-speech` through the real supervisor, so the two halves cannot drift.
- **The recorder's tests** keep using a fake for speech; no session test starts a process.
- **No e2e suite** in this project.

## Progress Tracking

- Mark completed items with `[x]` immediately when done.
- Add newly discovered tasks with a `+` prefix.
- Document issues and blockers with a `!` prefix.
- Update the plan if implementation deviates from the original scope.

## Solution Overview

A third workspace member, **`crates/speech-host`** (library), holds everything the recorder does about speech: the feed, the monitor, the transcript file, the supervisor and the registry of supervisors. Dependencies: `speech-protocol`, `serde`, `serde_json`, `thiserror`, `tracing`, at the versions the lock file already holds. The recorder logs through `tracing`, so the crate's warnings land in the recorder's log.

The `mimi` package gains a dependency on `speech-host`, a tee in the writer, one configuration key, and the wiring in `session` and `main`.

```
writer thread --try_send--> [bounded queue] --> feed thread --stdin--> mimi-speech
                                                                          |
session loop: starts, never joins                    reader thread <--stdout
                                                          |
control thread: owns the child,                           v
every deadline, the outcome            <stem>.live.jsonl (monitor checks each line first)
```

## Technical Details

### The tee

`speech_host::tee(slots) -> (Tee, Tap)`. `Tee` is the writer's end, `Tap` the feed's.

- An item is `Block { rate: Rate, position: u64, frames: u32, samples: Vec<f32> }`: interleaved stereo, `samples.len() == frames * 2`. `position` is the count of frames written to the file before this block.
- `Tee::offer(block)` is `try_send`. A full queue returns the block's range to the caller as dropped; a disconnected queue says the feed is gone, and the writer stops offering for the rest of the session.
- `Tee::close(ending)` publishes an `Ending` in a slot both ends share, then drops the sender. The ending is not an item of the queue, so a full queue cannot lose it. `Ending` is `Whole { position: u64 }` for a file that was written and closed without an error, `Failed { position: u64 }` for one that was not, or `Unsupported` for a client rate the wire cannot carry. `position` is the count of frames written. A `Tap` whose sender is gone with no ending published belongs to a writer thread that died.
- `TEE_SLOTS` is 512, one slot per written block, and a block is one IOProc callback of 512 frames: 5.5 s at 48 kHz, 10.9 s at 24 kHz, about 2 MB.

The writer offers a block only after `file.write` returned `Ok` for it, never for `Conversion::Unknown` and never for zero frames. It copies `samples` into a new `Vec`, because the scratch is reused. The rate is the client rate turned into a `Rate` by a pure function, `rate_of(f64) -> Option<Rate>`: an `f64` that is not finite, not a whole number or outside `Rate`'s range closes the tee at once as `Unsupported`, logs one warning, and the recording goes on untouched.

Blocks the capture ring lost never reach the file, so they are not gaps of the transcript: the file has no hole there either.

### The feed and the ledger

`Feed` is a pure value: the rate it started with and the next expected position. It turns blocks into records one at a time, each with what the ledger has to know about it.

- `Feed::block(&mut self, block: &Block) -> Result<Vec<Outgoing>, FeedError>`. `Outgoing { entry: Entry, bytes: Vec<u8> }` is one record. The answer is: a hello record if this is the first block (`protocol`, the block's rate, 2 lanes); gap records if `block.position` is past the expected position; then the block as pcm records of at most `FRAMES_MAX` frames each.
- A gap record carries a `u32` of frames, so a hole longer than that is several consecutive gap records with exact ends.
- `Feed::finish(&mut self, ending: Ending) -> Result<Vec<Outgoing>, FeedError>`: with no hello sent it answers nothing. Otherwise it answers the gap records for a tail the queue lost and the end record at the ending's position.
- `FeedError`: a block before the expected position, a rate that differs from the first block's, `samples.len()` that is not `frames * 2`, an ending before the expected position, a position that overflows. Each is a bug of the writer; the feed stops and the transcript ends as incomplete.

`Entry` is `Hello`, `Pcm { end: u64 }`, `Gap { start: u64, end: u64 }` or `End { position: u64 }`. `Ledger` is what has been sent: whether hello went, the highest pcm end, the gaps sent and not yet acknowledged (in order), and the end position if end went. It sits behind a mutex the feed thread and the reader thread share.

**The feed thread enters a record in the ledger before it writes that record, one record at a time.** Entered after the write, a fast worker's answer reaches the reader first and is refused. Entered for several records at once, a worker could acknowledge audio it was never sent.

More than `GAPS_MAX` = 1024 gaps waiting for their acknowledgment end the feed: a worker that reads and never answers must not grow the ledger without bound.

### The monitor

`Monitor` is a pure state machine over the worker's lines. `Monitor::line(&mut self, line: Line, ledger: &mut Ledger) -> Result<Event, Violation>`.

- The first line must be `ready`, only after the ledger has hello, with `protocol == PROTOCOL`. A second `ready` is a violation.
- A `phrase`: `lane` below 2, `start < end`, `end` not past the ledger's highest pcm end, `id` greater than every earlier id, `start` not before the end of the previous phrase of the same lane, `start` not before the end of the last acknowledged gap, and `end` not past the start of the first gap still waiting. So no phrase spans a hole.
- A `gap` must equal the first gap still waiting in the ledger, exactly. It is then acknowledged.
- `bye`: only after the ledger has end, with the same position, and with no gap still waiting. Any line after `bye` is a violation.
- `Event` is `Ready { engine }`, `Phrase { lane, id, start, end, text }`, `Gap { start, end }` or `Bye`.

### The transcript

`<stem>.live.jsonl` beside the recording, created with `create_new` at mode 0600. `<stem>` is the recording's stem: the partial's file name without `.aac.partial`. A name that is taken means no transcript for this session and one warning; the recording goes on.

One JSON object per line, UTF-8, `\n` at the end, flushed after every line:

| line | fields |
|---|---|
| `start` | `started_at` (RFC 3339, the session's), `lanes` (`["microphone", "system"]`) |
| `ready` | `engine`, `rate` |
| `phrase` | `lane` (`"microphone"` or `"system"`), `id`, `start_ms`, `end_ms`, `text` |
| `gap` | `start_ms`, `end_ms` |
| `end` | `outcome` (`"complete"` or `"incomplete"`), `reason` (absent when complete) |

Milliseconds come from `speech_protocol::millis(frames, rate)` and count from the first frame of the recording. The object is tagged by a `kind` field. The `start` line is written when the file is created, before the worker exists, so a follower finds the file at once. `TRANSCRIPT_MAX` is 64 MiB for everything but the `end` line: past it the transcript ends as incomplete, and the `end` line is still written.

### The supervisor

`Supervisor::start(settings, tap, clock) -> Supervisor` starts one thread, the control thread, and returns. It does no I/O on the caller's thread: the caller is the session loop, with capture already running.

- **The control thread** first creates the transcript and spawns the worker. If either fails it logs one warning and drops the tap, so the writer's next offer finds the feed gone; a transcript that was created gets its `end` line. Otherwise it starts the feed thread and the reader thread and owns the `Child` from then on.
- **The worker** is a program and its arguments in the settings, so a test can name `/bin/sh -c ...`. It is spawned as `/usr/bin/nice -n 10 <program> <arguments>` with piped stdin and stdout and inherited stderr, in the recorder's own process group. `nice` execs in place, so the child's pid is the worker's.
- **The feed thread** owns stdin and the `Tap`. It waits for the next block with a timeout of `TICK` and leaves when the control thread has set a shared `abandoned` flag: most of its life it waits for a block, not for a write, and killing the child does not end that wait. For each record `Feed` gives it: it enters the record in the ledger, stores the clock's reading in an atomic the control thread can see, writes the record, clears the atomic. When the tap ends it does the same with what `Feed::finish` gives, drops stdin and reports what happened. A write error or a `FeedError` ends it; it drops the tap.
- **The reader thread** owns stdout and the transcript. It decodes with `Lines`, checks with `Monitor` against the ledger, and writes the transcript line for each event. A decoding error, a violation, a transcript write error or `TRANSCRIPT_MAX` ends its reading with a reason, which it reports. It then waits for the outcome from the control thread, writes the `end` line and returns.
- **The control thread's loop** waits on one channel for what the other two report, with a timeout of `TICK` = 20 ms, and on every pass calls `try_wait` and reads the clock. It kills the child when: `READY_TIMEOUT` (30 s) passed since hello was entered with no `ready`; `END_TIMEOUT` (10 s) passed since end was entered and the child has not exited - a `bye` does not stop this clock, a clean exit does; a write has been in flight for `STALL_TIMEOUT` (10 s); the reader reported a reason; or it was cancelled. It sets `abandoned` before it kills. The kill closes both pipes, which ends a blocked write and the reader's read; the flag ends the feed's wait for a block.
- **After the child is reaped** the control thread decides the outcome, tells the registry the worker is gone, sends the outcome to the reader, and only then joins the two threads. A reader stuck on a disk that does not answer holds that join and nothing else.
- **Complete** means all of: the ending is `Whole`, every record was written, `bye` arrived, no gap is still waiting, the child exited 0, nothing was violated. Everything else is incomplete with a reason: `"no audio"` when no block ever came and the ending's position is 0 (the worker's exit code 3 is expected then and is not a failure), `"audio lost"` when no block came and the position is past 0, `"unsupported rate"`, `"recording failed"`, `"worker not started"`, `"worker exited"`, `"worker stalled"`, `"worker broke the protocol"`, `"not ready in time"`, `"not finished in time"`, `"shutdown"`, `"superseded"`, `"transcript too large"`, `"transcript not writable"`.

Tests of the timeouts use a clock that advances by one second on every reading. The control thread reads it once per pass, so a timeout of 30 s expires after 30 passes, with no real wait of that length and no coordination with the test.

### The registry

`Supervisors` holds at most one supervisor that runs and one that is being killed. A place is occupied until the control thread says the worker is reaped; a transcript still being written does not occupy one.

- `Supervisors::start(...) -> Option<Tee>`. With nothing running it starts a supervisor. With one running - it is still closing from the session before - it cancels that one (`"superseded"`) and starts the new one. With one already being killed and not yet reaped it starts nothing, logs one warning and answers `None`: that session has no transcript.
- `Supervisors::close(self, drain: Duration, reap: Duration)` is for the exit path. It waits up to `drain` for the supervisors to finish on their own, so the last transcript of a clean exit can end as `complete`. It then cancels what is left (`"shutdown"`) and waits up to `reap` for the workers to be reaped. `SPEECH_EXIT_DRAIN` is 2 s and `SPEECH_EXIT_REAP` is 1 s. The exit never waits for a transcript's disk.

### The recorder

- Configuration: `live_transcript = false` by default. In code it is an enum, not a `bool`.
- The worker's path is `mimi-speech` beside the running executable, which `main` already resolves. With the switch on and no such file, `main` logs one warning and runs as if the switch were off. In a development tree the worker is there after `cargo build`, which builds every default member; `cargo run` of the recorder alone does not promise it.
- `session` gets a trait, `Transcripts`, with one method that begins a transcript for a session and answers the `Tee` for the writer, or nothing. The method must not block: the production implementation only starts a thread. `session::run` is generic over it, as it is over `Capture` and `Sink`. The production implementation wraps `Supervisors`; the tests use a fake.
- `start_session` begins the transcript after `capture.start` succeeded, so a failed start leaves no worker and no file. `WriterSettings` gains `tee: Option<Tee>`.
- The writer closes the tee on every way out of its thread's function, and after `file.close()`: as `Whole` with the frames it wrote when no write and not the close failed, as `Failed` otherwise, a file that could not be created included. Closed before `file.close()`, a file whose close failed would give a transcript that calls itself complete. `finish_session` does nothing about speech.
- `WriterSettings` loses its `Clone`, `PartialEq` and `Eq` derives. Nothing clones or compares it, and a `Tee` must be neither: a second sender would keep the feed waiting after the first was closed.
- The flow line of a session gains the frames the tee dropped.
- `run_until_exit` gains one closure, called after `shutdown.request()` and before the join of the sink: the close of the registry, bounded by its two waits.

## Implementation Steps

### Task 1: The crate, the tee and the feed

- [x] verify `git merge-base --is-ancestor origin/main HEAD` and that `src/finish.rs` exists; if either fails, stop and write a `!` line: this plan needs the finalization work on `main` and this branch rebased onto it
- [x] note the commit this task starts from in a `+` line of this plan: task 9 compares against it
- [x] create `crates/speech-host` (`Cargo.toml`, `src/lib.rs`) with `#![forbid(unsafe_code)]`, add it to `members` and `default-members`
- [x] add `Block`, `Ending`, `rate_of`, `tee`, `Tee::offer`, `Tee::close` and `Tap` with the rules of Technical Details
- [x] add `Entry`, `Outgoing`, `FeedError` and `Feed` with `block` and `finish`
- [x] write tests of the tee: an offer into a full queue returns the block's range and loses nothing else; an offer after the tap is dropped says the feed is gone; a closed tee gives its ending after the queued blocks; a tee dropped without `close` gives no ending
- [x] write tests of `rate_of`: 24000.0, 44100.0 and 48000.0 are accepted; 44100.5, NaN, infinity, 0.0, 7999.0 and 192001.0 are refused
- [x] write tests of the feed, each decoding the bytes with `speech_protocol::Records` and checking the entries beside them: the first block gives hello then pcm; contiguous blocks give no gap; a hole at the head, in the middle and at the tail each give one gap record with exact ends; a hole longer than `u32::MAX` frames gives consecutive gap records that add up exactly; a block longer than `FRAMES_MAX` is split into contiguous pcm records; `finish` with nothing sent answers nothing
- [x] write one test for each `FeedError`
- [x] run `mise run check` and the per-task gate - must pass before task 2
+ task 1 started from commit 2053f06277625ee6c39e42feb8f7b65dbded053c: task 9 compares against it

### Task 2: The ledger and the monitor

- [x] add `Ledger` with the entering of an `Entry` and the `GAPS_MAX` bound, and `Monitor`, `Event` and `Violation` with the rules of Technical Details
- [x] write a test of a whole valid session: entries and lines interleaved as a worker would answer them - ready, phrases on both lanes, a gap, more phrases, bye
- [x] write one rejection test each: `ready` before hello was entered, a line before `ready`, a wrong protocol, a second `ready`, a lane of 2, `start` not below `end`, an `end` past the highest pcm end entered, an id that repeats, an id that goes down, a phrase that starts before the previous one of its lane ended, a phrase that ends past the start of a gap still waiting, a phrase that starts before the end of the last acknowledged gap, a gap line with no gap waiting, a gap line that differs from the waiting one by one frame, `bye` before end was entered, `bye` at another position, `bye` with a gap still waiting, a line after `bye`
- [x] write a test that a phrase is refused while its pcm is not entered and accepted once it is, with nothing else changed: this is the order the feed thread must keep
- [x] write a test that entering gap number `GAPS_MAX + 1` is refused
- [x] run `mise run check` and the per-task gate - must pass before task 3

### Task 3: The transcript

- [x] add the transcript line type (serde, tagged by `kind`) and `Transcript`: `create` with `create_new` at 0600 that writes the `start` line, `write` of one line with a flush, the `TRANSCRIPT_MAX` limit that the `end` line is exempt from, and the stem rule (the partial's name without `.aac.partial`)
- [x] write golden-string tests of every line, with milliseconds from `millis` at 24000 and 44100 Hz
- [x] write tests: the file has mode 0600 and starts with the `start` line; a name that is taken is refused and the existing file is untouched; a write that would pass the limit is refused and the file keeps its earlier lines; the `end` line is written after that refusal
- [x] run `mise run check` and the per-task gate - must pass before task 4
+ the reasons of the `end` line are the enum `Reason` inside `Outcome`, and `TranscriptLine::heard(event, rate)` turns an event of the monitor into its line: task 4 uses both

### Task 4: The supervisor

- [x] add `Supervisor::start` with the control thread, the worker spawn, the feed and reader threads and the outcome of Technical Details; the clock is an `impl Fn() -> Instant + Send`, the timeouts and `TICK` are fields of the settings; add `Supervisor::cancel`
- [x] add the way a supervisor reports "reaped" and "finished with this outcome", which tests and the registry share
- [x] follow these rules in every fake of this task: a fake that blocks does it in a process that replaced the shell with `exec`, so killing the pid leaves nothing holding a pipe; a fake prints a line only after it read the input that allows the line
- [x] write a test with a fake that copies its stdin to a file: after blocks with a hole and an ending, the file decodes to hello, pcm, the gap and end at the final position
- [x] write a test with a fake that reads its stdin to the end and then prints `ready`, `phrase`, `gap` and `bye` lines that match what was sent: the transcript holds the matching lines and ends `complete`
- [x] write tests of each incomplete outcome with its fake: exits at once; reads hello and prints a line that is not JSON; reads hello and prints 20 KB without a newline; reads everything and prints a phrase past what was sent; never reads, with more input than a pipe holds, fewer blocks than the tee holds and the stepping clock; reads everything and never prints, with the stepping clock (`"not ready in time"`); reads everything, prints `ready` and `bye` and then never exits, with the stepping clock (`"not finished in time"`)
- [x] write a test that a violation while the test still holds an open tee gives an outcome, and the test's next offer finds the feed gone
- [x] write tests: an ending of `Failed` gives `"recording failed"` even when `bye` arrived; `Unsupported` gives `"unsupported rate"`; a tap that ends with no block and position 0 gives `"no audio"`; with no block and a position past 0 gives `"audio lost"`; `cancel` gives `"superseded"`
- [x] write a test that a worker path that does not exist gives `"worker not started"`, the tap is dropped, and the transcript has its `start` and `end` lines
- [x] write a test that a transcript name that is taken spawns no process and drops the tap
- [x] write a test that "reaped" is reported while the reader is held by a gate before its `end` line
- [x] verify in every test above that the child was reaped, and that no test waits without a deadline
- [x] run `mise run check` and the per-task gate - must pass before task 5
+ the clock is `Send + Sync`: the feed thread reads it too, to stamp a write in flight
+ `END_TIMEOUT` also runs once the feed is over without an end record (unsupported rate, dead writer, failed write), so a worker that ignores its closed stdin cannot hang the supervisor; the reason is then the feed's
+ `nice` reports a program it cannot run as exit 126 or 127, so those two codes give `"worker not started"`
+ `Reaped` is announced as soon as the child is waited for, before the outcome is decided: deciding needs the reader's last report, and a reader stuck on a disk must not hold the place
+ `Supervisor::start_gated` is the private seam through which a test holds the reader before its `end` line

### Task 5: The registry

- [x] add `Supervisors` with `start` and `close`
- [x] write a test that a second `start` while the first supervisor waits for its worker ends the first as `"superseded"` and reaps its child
- [x] write a test with three starts and the first worker's reap held by a gate: the third `start` answers `None` without waiting, and after the gate opens a fourth succeeds
- [x] write a test that `close` lets a supervisor that is finishing end as `complete` inside the drain wait
- [x] write a test that `close` cancels a running and a retiring supervisor after the drain wait, both end as `"shutdown"` or `"superseded"`, both children are reaped, and `close` returns within its two waits
- [x] write a test that `close` returns at once when nothing is running
- [x] run `mise run check` and the per-task gate - must pass before task 6
+ `close` waits for `Finished` only inside the drain wait; after a cancel it waits for `Reaped` alone, so a cancelled transcript's `end` line can still be on its way when `close` returns
+ the registry's tests hold a reap through `Gates` of `Supervisor::start_gated`, and share the fakes of the supervisor's tests

### Task 6: The real worker through the real supervisor

- [x] add `speech-host` to the dev-dependencies of `crates/speech-worker` and add `tests/host.rs`
- [x] write a test that starts a supervisor on `env!("CARGO_BIN_EXE_mimi-speech")`, offers 2.5 s of blocks at 24000 Hz with one hole and closes the tee: the transcript has `start`, `ready` with engine `inert`, the phrases of both lanes with the expected milliseconds, the `gap`, and `end` with outcome `complete`
- [x] write a test that closes the tee with no block: the transcript ends with `"no audio"` and the worker was reaped
- [x] run `mise run check` and the per-task gate - must pass before task 7

### Task 7: The tee in the writer

- [x] add `speech-host` to the dependencies of `mimi`, remove `Clone`, `PartialEq` and `Eq` from the derives of `WriterSettings` (`Tee` is neither `Clone` nor comparable), add `tee: Option<Tee>` to it, and pass `None` at every existing construction, the test fixtures in `src/writer.rs`, `src/sink.rs` and `src/remux.rs` included; those fixtures change in that one field and in the destructuring of `Finished`, and every assertion they make stays as it is
- [x] in `write_block`, after a successful `file.write`, offer the block with its position and rate; count frames written and frames the tee dropped; stop offering when the feed is gone
- [x] close the tee after `file.close()` as `Whole` or `Failed` with the frames written, and as `Failed` with position 0 when the file could not be created; close it early, once, as `Unsupported`, when `rate_of` refuses the client rate
- [x] carry the dropped frame count to `Finished` and add it to the session's flow line
- [x] write a writer test with a tee: the blocks taken from the tap carry contiguous positions, the client rate, and the samples the file was given; the ending carries the total
- [x] write a writer test that a file that cannot be created closes the tee as `Failed` with position 0
- [x] write a writer test that a full tee does not delay the file: with the tap never read, the recording is complete and the dropped count is the frames past the queue
- [x] write a writer test that the assertions of `a_clean_run_leaves_the_error_slot_empty_and_the_file_written` hold unchanged with a tee that is read and with a tee nobody reads
- [x] run `mise run check` and the per-task gate - must pass before task 8

### Task 8: The switch and the wiring

- [x] add `live_transcript` to `Config` (default off, an enum in code) and to `--check-config`'s output if it lists keys
- [x] add the `Transcripts` trait to `session`, make `session::run` generic over it, begin a transcript in `start_session` after `capture.start` succeeded, and pass the `Tee` to the writer
- [x] in `main`, resolve `mimi-speech` beside the executable, build the registry when the switch is on and the worker exists, log one warning when the switch is on and the worker is missing, and add the bounded close to `run_until_exit` after `shutdown.request()`
- [x] write config tests: the key absent, `true`, `false`, and a wrong type
- [x] write a session test with a fake `Transcripts`: a session begins one transcript with the session's partial and start time; a failed `capture.start` begins none
- [x] write a session test that the next session starts while a fake transcript of the previous one is still held open by a gate
- [x] write a test that the production `Transcripts` returns while the creation of the transcript is held by a gate
- [x] extend the exit order test: the speech close runs after the flag is raised and before the join of the sink
- [x] run `mise run check` and the per-task gate - must pass before task 9
+ the production `Transcripts` is `LiveTranscripts` in the new module `src/speech.rs`: task 10 adds it to the module layout of `CLAUDE.md`
+ the supervisor reads its clock before it creates the transcript, so the test of `begin` holds the creation through the clock

### Task 9: Verify acceptance criteria

- [x] verify every property in the Overview against the code and the tests
- [x] run `mise run check` and `cargo +1.100.0 clippy --all-targets -- -D warnings`
- [x] run the whole test suite 20 times in a row and verify no run fails
- [x] verify `git diff --stat <the commit noted in task 1> -- scripts mimi.entitlements .github build.rs` is empty
- [x] verify that the tests of `sink`, `hook`, `remux` and `finish` changed only where task 7 says a fixture changes, and that none of their assertions changed

### Task 10: Update documentation

- [x] `README.md`: document `live_transcript`, the file it produces, each line and each outcome, that the worker is not in the released app yet, and that the file is not handed to `on_complete`
- [x] `CLAUDE.md`: add `crates/speech-host` to the module layout; add a section on the recorder side with the reasons from this plan (why a crate, why three threads, why the control thread never writes and never waits for a disk before it reports a reap, why the tee carries positions and why its ending is not a queue item, why a record is entered in the ledger before it is written and one at a time, why the worker shares the recorder's process group, why the session loop never joins speech and beginning a transcript only starts a thread, why the exit drains for a fixed time before it cancels, why a new session cancels the old worker and a third is refused)
! the worker shares the recorder's process group, so a Ctrl-C in a terminal signals it too: the open transcript of a foreground run ends as `worker exited`, not `complete`. README and CLAUDE.md say so; the code is as the plan has it

## Post-Completion

*Items requiring manual intervention or external systems - no checkboxes, informational only.*

**Manual verification:**
- A real meeting recorded by a development build with the switch on: the transcript grows during the meeting, the flow line shows no blocks lost by the ring and no frames dropped by the tee, and the recording is identical in length to one made with the switch off.
- `kill -9` of the worker during a meeting: the recording is whole, the transcript ends as incomplete.
- `kill -9` of the daemon during a meeting: no `mimi-speech` is left.

**The next step, the engine inside the worker:**
- A streaming recognizer in `mimi-speech`, with the model outside the bundle.
- The worker in the bundle and its signature.
- The memory cap.
- The rule that cuts phrases. Measured on three recordings at 640 ms: a cut at 1 s without new text gives a wait of 2.9 s at the median and 8.0 s at the 95th percentile; a cap of 4 s brings the 95th percentile to 4.5 s.
