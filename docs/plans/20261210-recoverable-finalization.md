# Finalization that survives a crash and leaves the session loop

## Overview

When a session ends, mimi turns the file it was writing into a recording: it remuxes the ADTS file into an m4a, writes the sidecar and hands the sidecar to the completion hook. Today all of that runs inside the session loop, in an order that is not safe to interrupt, and nothing looks at what an interrupted run left behind.

Three things follow, and each was read in the code or observed on this machine:

- A daemon that dies mid-session leaves `<stem>.aac.partial` forever: no m4a, no sidecar, no hook. Observed on 2026-12-07 after a daemon restart.
- A daemon that dies mid-finalization leaves an `.aac` or an `.m4a` that no sidecar names. `remux::to_m4a` also returns `Ok` after a short packet write, so a truncated m4a can replace the complete source. The writer drops the status of the call that closes the recording.
- The session loop waits for the remux and the sidecar before it watches the microphone again. On a retirement the loop ends but the process stays until a running hook command exits, and nothing records in that time.

This plan makes finalization a sequence that can be cut at any point and completed later, completes a dead daemon's session at the next start, moves finalization off the session loop, and fixes the exit order. It also records per-session ring statistics, so writer headroom is measured before anything about the ring or the process priority is changed.

The rule behind it: nothing beside the recorder may take the recorder down or make it wait, and what a failure costs is at most the failed part's own output.

Key properties:

- A session is claimed by a start record that holds an exclusive lock for the session's life. A start record nobody holds is an interrupted session.
- The sidecar rename is the commit point. Before it the ADTS source is intact; after it the recording is complete and everything else is cleanup.
- Recovery touches only sessions that have a start record. A `*.aac.partial` without one is never touched.
- The session loop hands a finished session over and goes back to watching the microphone. It no longer waits for the remux, the sidecar or the hook. It still does the recorder's own file work - closing the file it wrote, creating the next one - so a disk that stalls still stalls the recorder.
- A sidecar of a session that ended normally and lost no blocks is byte-for-byte what it is today.

### Non-goals

- No recovery of a `*.aac.partial` that has no start record, and no age heuristic for them. Without a start record there is no proof of who owns the file and nothing to describe it with.
- No power-loss guarantee. The target failure is a killed process. No directory `fsync` and no `F_FULLFSYNC` are added.
- No change to the ring size, to `ProcessType`, to `ExitTimeOut` or to the plist. This plan only measures.
- No silence padding for dropped blocks.
- No change to how long `capture.start` may block on a permission prompt.
- No support for two recorders with hooks sharing one `output_dir` beyond what the lease gives: each skips the other's live session.

### Rejected alternatives

- **A lock on the audio file** - the writer reopens the path through `ExtAudioFile`, and whether AudioToolbox takes its own advisory lock is unknown. The lease must not depend on it, so it sits on a file mimi alone opens.
- **One lock for the whole directory** - a recorder would need a shared lock for a session and recovery an exclusive one, and a session start would then wait for a recovery.
- **Recovery as jobs of the finisher thread** - it needs priorities between interrupted sessions and live endings. A thread of its own needs none: the lease already keeps the two apart.
- **A bounded queue of endings** - an ending is a `Recording` and a lease, so the bound saves nothing, and an ending refused by a full queue would wait for the next daemon start.
- **Finishing on the session thread when the finisher thread has died** - it brings back the wait this plan removes, and a finisher that died of a panic in `accept` would take the session thread with it the same way.
- **A start record without a lease on a file system that has no `flock`** - a record nobody can prove is held looks abandoned to a recorder that can lock it. Such a directory gets today's reservation and no recovery instead.
- **Moving `Writer::finish` off the loop** - it is one drain of the ring and one file close, which is a finite amount of work and not a time bound: a stalled disk holds it. But the loop already depends on the same disk to create the next session's files in `reserve`, so moving the join would not buy an absolute guarantee. Keeping it keeps the verdict and the write error synchronous and `Recording` a plain value.
- **A second trait in the session loop for deferred finishing** - a `Sink` decorator does the same and leaves `session::run` and its ten call sites in the tests untouched.
- **Completing an `.m4a` that has neither a sidecar nor a source** - the commit order cannot produce that state, so it is reported and left alone.
- **Removing a 0-byte audio file whose start record is empty** - a recorder that does not know start records and shares the directory holds a 0-byte file under the same kind of name until its first packets are flushed.

## Skills to invoke

Load each skill below with the Skill tool and follow its conventions before implementing any task in this plan.

- `rust-style` - every file under `src/` follows it.

## Context (from discovery)

Read on `main` at `3f25df0`.

- `src/sink.rs` - `Sink::accept(&self, Recording)` (line 66), `LocalFolder::accept` (line 80: `rename(.aac.partial -> .aac)` at 99, `remux::to_m4a` into the final name at 106, `remove_file(.aac)` at 109, `write_private(<stem>.json)` in place at 132, the hook send at 142), `reserve` (line 231: claims the stem with `create_new` on the audio file, then checks completed siblings; the comment at 235 explains why the check comes after the claim), `write_private` (267), `finished` (284), `completed_path` (299), the `Sidecar` struct (161). `Recording` (line 35) derives `Clone` and `PartialEq`.
- `src/remux.rs` - `to_m4a` creates the destination before the copy loop (line 52) and leaves the loop on a short write with `Ok` (lines 77-78).
- `src/macos/audiofile.rs` - `File::open` passes the ADTS type hint, `File::create` passes the m4a type, `Drop` calls `AudioFileClose` and drops its status (line 261).
- `src/writer.rs` - `Writer::finish` drops the stop sender and joins the thread (lines 113-120). The thread returns without closing the file; `Drop for AacFile` calls `ExtAudioFileDispose` and drops its status (line 548). `AacFile` has no `close`. The thread logs dropped blocks per drain and forgets them (line 183).
- `src/session/mod.rs` - `run` (line 123), `start_session` (203), `finish_session` (267) which calls `capture.stop()`, `writer.finish()` and `sink.accept` inline. `Shutdown` has `requested()`, `retire()`, `retiring()` and a test-only `request()` (line 92). The file already has a private `recover` function for capture; it is unrelated to this plan's recovery. Tests drive `run` with `FakeCapture`, `FakeActivity` and `FakeSink` (line 513; it stores `Recording` values and clones them); these fakes are private to `session::tests`.
- `src/session/decide.rs` - an `InputTaken` that arrives while a stop is pending resumes the same session (line 90). A test that needs a second session must wait until the first one was handed to the sink.
- `src/main.rs` - `run()` (line 134) builds the hook and `LocalFolder`, spawns the poller, calls `session::run` on the main thread, then `drop(sink)` and `hook.join()`.
- `src/hook.rs` - `scan` (353) reads only `*.json`; `job_for` (271) with the private `beside` (329) binds a sidecar to `<stem>.m4a` or `<stem>.aac` and checks it is a regular file through `symlink_metadata`; `mark_done` (391) rewrites through `<sidecar>.tmp`; `enqueue` (611) drops a path already queued. `ShellRunner` (line 119) and `run` (line 548) watch `shutdown.requested()`. The tests `a_raised_shutdown_does_not_wait_for_the_child` and `a_raised_shutdown_leaves_an_undelivered_recording_pending` already cover a raised flag.
- `src/macos/mod.rs` - `try_lock` (line 263) is `flock(LOCK_EX | LOCK_NB)` behind a safe wrapper returning `Lock::{Taken, HeldByAnother, Failed(code)}`.
- `src/capture/ring.rs` - `Producer::push` (75) counts drops; `Consumer::drain` (127) reports drops since the last drain and keeps the running total in `self.dropped`.
- `README.md` - the file table ("Where the files land", line 40) and every sidecar field (lines 55-77) are documented there.
- Measured on this machine on 2026-12-10 with `afconvert`, which uses the same AudioFile API: an ADTS file named `x.aac.partial` is created and read, an m4a named `x.m4a.partial` is created, an ADTS file cut in the middle of a frame opens and reports its whole packets (52 of 82), and a 0-byte file does not open at all.
- Dependencies already present and sufficient: `serde`, `serde_json`, `chrono`, `libc`, `tracing`, `thiserror`. Nothing is added to `Cargo.toml`.

## Development Approach

- **Testing approach**: regular - implement, then tests, within the same task.
- Complete each task fully before moving to the next.
- Make small, focused changes.
- **CRITICAL: every task MUST include new/updated tests** for code changes in that task; tests are listed as separate checklist items and cover success and failure paths.
- **CRITICAL: all tests must pass before starting the next task** - `mise run check` is the gate, not `cargo test` alone.
- **CRITICAL: update this plan file when scope changes during implementation.**
- Tasks 1-4 keep finalization synchronous in the session loop. Only task 5 moves it. Recovery must work before anything makes finalization asynchronous.
- Every item a task adds has a production caller in that same task. The gate runs clippy with `-D warnings`, and an item only tests use is dead code there. An item that loses its last production caller is removed in the task that takes the caller away.
- No test sleeps to prove an order. A test that needs "A did not wait for B" blocks B on a channel the test holds and waits for A's observable effect.
- Crash states are built by hand in a temporary directory and handed to recovery. No test injects a failure into `LocalFolder::accept`.

## Code-Quality Rules (verify before marking each task complete)

**rust-style:**
- `for` loops with mutable accumulators, not iterator combinator chains.
- `let ... else` for early exits; `if let` only when the branch is short and there is no else.
- Shadow through transformations; no `raw_`, `parsed_`, `trimmed_` prefixes.
- Newtypes over meaningful strings, enums over `bool` parameters and `bool` fields of new types.
- Match every variant explicitly - no `_ =>` arms, no `matches!`. Destructure structs and tuples explicitly.
- No comments. A comment is justified only when the WHY cannot be recovered from the code; this plan and `CLAUDE.md` carry the reasoning.
- `///` only on an item another module calls, one sentence, starting with the item's name.

**This crate (`CLAUDE.md`):**
- `unsafe` stays in `src/macos/`, `src/capture/tap.rs` and `src/writer.rs` only. `OpenOptions::custom_flags(libc::O_EXLOCK)` is safe code; the close status of an audio file is read inside `src/macos/audiofile.rs` and `src/writer.rs`.
- Tests live inline in `#[cfg(test)] mod tests` at the bottom of the file they cover.
- No `#[allow(dead_code)]`. An item with no caller is unfinished work.
- Every new module file is declared with `mod <name>;` in its parent.
- No new lint suppression of any kind.

**Per-task gate:**
1. `mise run check` (fmt check, clippy `-D warnings` on all targets, tests) is green.
2. `cargo +1.100.0 clippy --all-targets -- -D warnings` is green (CI runs this toolchain).
3. `! grep -rn 'unsafe' src --include='*.rs' | grep -vE '^src/(macos/|capture/tap\.rs|writer\.rs)'` passes.
4. Only after 1-3: mark the task's checkboxes.

## Testing Strategy

- **Unit tests**: required for every task. Audio fixtures are encoded through `writer::spawn`, as the existing `sink` test does, because `remux::to_m4a` only succeeds on audio Core Audio can read.
- Lock tests use a second `File` on the same path in the same process: `flock` conflicts between two open file descriptions inside one process.
- **No e2e suite** in this project. Everything that needs a device or launchd is Post-Completion.

## Progress Tracking

- Mark completed items with `[x]` immediately when done.
- Add newly discovered tasks with a `+` prefix.
- Document issues and blockers with a `!` prefix.
- Update the plan if implementation deviates from the original scope.

## Solution Overview

Five pieces.

1. **A source and a remux that cannot report success on a truncated file** - the writer closes the recording explicitly and a failed close is a write error; in the remux a short write is an error, the copied packet count must equal the source's, and the output's close status is checked.

2. **A start record with a lease** - `sink::reserve` claims a stem by creating `<stem>.json.partial` locked, then the audio file, then checks the completed siblings, and only then writes the start record's contents. The open `File` is the lease. It lives in the session and is released after the commit.

3. **A commit order that can be cut anywhere** - remux into `<stem>.m4a.partial` and rename; write the sidecar into `<stem>.json.staged` and rename (the commit point); remove the source and the start record; notify the hook. Normal ends and recovery run the same code.

4. **Recovery at startup** - a thread of its own walks the start records in `output_dir`, takes the lease of each one nobody holds, decides from what is on disk through a pure function, and completes or cleans the session.

5. **Deferred finalization and a clean exit** - a `Sink` decorator runs `accept` on a finisher thread; the exit path raises the shutdown flag before it joins anything, so the hook no longer holds the process.

## Technical Details

### File names

| file | meaning |
|---|---|
| `<stem>.aac.partial` | the audio while recording, and the source until the commit (unchanged name) |
| `<stem>.json.partial` | the start record; its open descriptor is the lease |
| `<stem>.m4a.partial` | the remux in progress |
| `<stem>.json.staged` | the sidecar before its rename; distinct from `<stem>.json.tmp`, which belongs to `hook::mark_done` |
| `<stem>.m4a`, `<stem>.aac`, `<stem>.json` | the completed recording (unchanged) |

`hook::scan` reads only the extension `json`, so none of the in-progress names reaches it.

### Start record

JSON, mode 0600: `started_at` (RFC 3339), `bundle_id`, `label`, `sample_rate`, `channels`, `hook` (`"configured"` or `"absent"`: whether a completion hook was configured when the session started). In code `hook` is a two-variant enum, and `Settings` carries the same enum.

An empty start record is the preparatory state: the stem is claimed but the session is not yet eligible for recovery.

### `sink::reserve`

Returns the partial path and a `Lease`. For each candidate stem:

1. Open `<candidate>.json.partial` with `create_new`, write access, mode `RECORDING_MODE`, `O_EXLOCK | O_NOFOLLOW`. `AlreadyExists` moves to the next suffix. If the error's raw code is `ENOTSUP` or `EOPNOTSUPP`, the file system has no `flock`: the reservation falls back to today's, described below.
2. `create_new` the `<candidate>.aac.partial`. `AlreadyExists` (a recorder that does not know start records took it) removes the own start record and moves to the next suffix. Any other error removes the start record and is returned.
3. Check `finished` - now `<candidate>.json`, `<candidate>.aac` and `<candidate>.m4a` - after both claims exist, for the reason the existing comment gives. If something is there, remove both files and move to the next suffix.
4. Write the start record through the lease's descriptor and `sync_all`. On failure remove both files and return the error.

`start_session` removes both files when `capture.start` fails.

**The fallback for a file system without `flock`.** A session must still start there, as it does today. The reservation is then today's: `create_new` on the audio file, the sibling check after it, and no start record. The lease is absent, the session is not eligible for recovery, and the log says so once per session. Nothing is unlinked after the failed open: an error from `open` is no proof of owning whatever the path names by then. A valid start record is never written without a held lease. `reserve` takes the opening of the start record as a parameter, so a test can make it answer "unsupported".

`std` opens with `O_CLOEXEC`, so the hook's child never inherits a lease. Any later open of a start record must keep that property: a leaked lease makes a dead daemon's session look live forever.

### The `Sink` signature

`Recording` stays the plain `Clone + PartialEq` value it is. The lease is not a plain value, so it travels beside it:

```rust
pub trait Sink {
    fn accept(&self, recording: Recording, lease: Lease) -> Result<(), SinkError>;
}
```

`FakeSink` drops the lease and keeps storing `Recording` values.

`Recording` gains two fields later, each in the task that first reads it: where it came from (a session or a recovery, an enum) with recovery, and `dropped_blocks` with the flow statistics.

### Commit order

One function in `src/sink.rs`, called by `accept` and by recovery, with the lease held throughout:

1. `remux::to_m4a(<stem>.aac.partial, <stem>.m4a.partial)`.
   - `Ok`: `rename(<stem>.m4a.partial, <stem>.m4a)`. The audio is the m4a.
   - `Err`: remove `<stem>.m4a.partial`. Remove a `<stem>.m4a` that an earlier attempt promoted, when it is a regular file: no sidecar names it, the lease proves the stem is this session's, and the source still exists. Then `rename(<stem>.aac.partial, <stem>.aac)`, warn as today. The audio is the ADTS file. A completed recording therefore has one audio file, never both.
2. Describe the sidecar naming the audio, `write_private(<stem>.json.staged)`, `rename` to `<stem>.json`. **Commit point.**
3. Remove `<stem>.aac.partial` when the audio is the m4a, and the staging files if any are left. Only when each of those removals succeeded or answered `NotFound`, remove `<stem>.json.partial`. A removal that fails is a warn and leaves the start record in place, so the committed row of recovery finishes the cleanup at the next start. Removing the start record first would turn the source into an audio file without a start record, which recovery never touches. With an absent lease there is no start record to remove.
4. Release the lease. Send the sidecar to the hook when `on_complete` is pending.

An error before the commit point returns a `SinkError` and leaves every file where it is, so recovery completes the session later.

A session that ended normally with zero packets keeps today's outcome: the remux reports `Empty`, the ADTS file is kept and a sidecar names it.

### Recovery

`LocalFolder::recover(&self, dir, stop)` where `stop` is a predicate checked before each start record. `main` runs it on its own thread with `stop = shutdown.requested() || shutdown.retiring()`. It uses the same `output_dir` the session uses (the canonical one when a hook is configured), and a directory that does not exist is an empty one.

For every `<stem>.json.partial`, in name order:

- Open it without `O_EXLOCK`, with `O_NOFOLLOW | O_NONBLOCK`. `NotFound` is a silent skip: the owner finished meanwhile. Anything that is not a regular file is a warn and a skip.
- `macos::try_lock`. `HeldByAnother` is a silent skip: a live session owns it, in this process or in another recorder sharing the directory. `Failed(code)` is a warn and a skip: no lock, no proof. Recovery never waits for a lock.
- With the lock taken, compare the device and inode of the descriptor with those of the path. A mismatch or `NotFound` is a silent skip: the lock is on a file that no longer has this name.
- Collect what is on disk for the stem and call the pure `decide`:

| start record | `<stem>.json` | `<stem>.aac.partial` | `<stem>.aac` | `<stem>.m4a` | action |
|---|---|---|---|---|---|
| empty | any | any | any | any | Remove the start record only. The session never became eligible. |
| unparsable | any | any | any | any | Leave everything, warn. |
| valid | valid: names `<stem>.m4a` or `<stem>.aac`, and that is a regular file | any | any | any | Committed. Remove `<stem>.m4a.partial` and `<stem>.json.staged`. Remove `<stem>.aac.partial` only when the sidecar names the m4a. Remove the start record last, and only when the other removals succeeded or answered `NotFound`. Never rewrite the sidecar and never send it to the hook. |
| valid | present but not valid | any | any | any | Leave everything, warn. |
| valid | absent | present, size > 0 | absent | any | Remove the staging files. Run the commit order from step 1; the rename replaces an `.m4a` left without a sidecar when it is a regular file. |
| valid | absent | present, size 0 | absent | absent | Nothing was recorded. Remove `<stem>.aac.partial`, the staging files, the start record. `info!`. |
| valid | absent | absent | present | absent | The ADTS fallback was renamed and the commit did not happen. Remove the staging files. Run the commit order from step 2, naming `<stem>.aac`. |
| valid | absent | absent | absent | absent | Remove the staging files and the start record. |
| valid | absent | any other combination | | | Leave everything, warn. The commit order does not produce it. |

- "Valid" for a sidecar is the same test `hook::job_for` applies to `file`: one normal path component, this sidecar's own stem, extension `m4a` or `aac`, a regular file through `symlink_metadata`. The two parts of that test are extracted so both callers share them.
- A file that cannot be opened or read as audio is never deleted for that reason. Only size 0 means "nothing was recorded".
- A recovered `Recording`: `started_at`, `bundle_id`, `label`, `sample_rate`, `channels` from the start record; `ended_at` is the modification time of the audio source; `device_changes` and `failed_device_changes` are 0; the verdict is `Undecided`; `written` is `Failed`; origin is the recovery.
- A recovered sidecar carries `"recovered": true` and `"write_failed": true`. `recovered` is absent from every other sidecar.
- `on_complete` is `pending` on a recovered sidecar only when both hold: the start record's `hook` is `configured`, and a hook is configured now. Otherwise the field is absent, so recovery publishes nothing the hook was not meant to see.
- After the walk, every `*.aac.partial` in the directory that has no `<stem>.json.partial` is named in one `warn!`. They are not touched.

### `src/finish.rs`: the deferred sink

`Deferred` owns a sender and the thread; `Deferred::spawn` takes any `Sink + Send + 'static` and moves it into the thread, so the type itself needs no parameter. `LocalFolder` becomes `Clone`, so the recovery thread works through a copy that shares the hook's sender. `Deferred::accept` sends the recording and its lease and returns `Ok(())`. The thread calls `inner.accept` for each and logs a failure the way the session loop does today. If the send fails because the thread has ended, `accept` logs an error, drops the recording and its lease, and returns: the audio is closed, the start record is released, and recovery completes the session at the next start. It never finishes on the caller's thread. `join(self)` drops the sender and joins the thread, so every queued ending is finalized before it returns. The queue is unbounded on purpose.

`session::run` is not changed by this: it still takes `&impl Sink`.

### Exit order

What follows the poller's spawn in `main` becomes a generic function, so a test can prove the order without real threads. It takes the sink by value as `S`, `run: impl FnOnce(&S)`, `join_sink: impl FnOnce(S)`, `join_recovery: impl FnOnce()`, `join_hook: impl FnOnce()` and `&Shutdown`. The sink is lent to the run and then moved into its join, so no shared ownership is needed. The function raises the flag itself, so a test proves "raised before the joins" by reading `shutdown.requested()` inside `join_sink`. The order:

1. `session::run` returns.
2. `shutdown.request()` - now a method outside `#[cfg(test)]`. `ShellRunner` kills a running command within one 200 ms tick, `hook::run` leaves its loop, recovery stops before its next start record. Whatever the hook did not deliver is still `pending` on disk.
3. Join the deferred sink. Every session that ended is finalized.
4. Join the recovery thread. It waits for at most the one session it is in.
5. Drop the last `LocalFolder` and join the hook.

Steps 3 and 4 have no time bound of their own: they wait for the endings already queued and for the one remux recovery may be in. What this order bounds is the hook, which no longer holds the process.

### Flow statistics

- `Producer::push` keeps two more atomics with `fetch_max`: the highest number of occupied slots it saw and the largest block in frames. One block is one IOProc callback, so the second is the callback size, measured without touching `src/capture/tap.rs`. Both are lock-free and allocation-free.
- The consumer already keeps a running total of drops; it exposes that total and a total of blocks. The writer thread reads both, with the two maxima, when it stops and returns them in `Finished`.
- `finish_session` logs one line per session: blocks, dropped blocks, the high-water mark out of the slot count, the largest block out of the slot size.
- The sidecar gains `dropped_blocks`, present only when it is greater than 0.

## Implementation Steps

### Task 1: A source and a remux that fail instead of truncating

- [x] in `src/writer.rs` add `AacFile::close(self) -> Result<(), WriterError>` that returns the status of `ExtAudioFileDispose` without disposing twice, make the writer thread close the recording through it when it stops, and put a failed close into the shared error slot, as a new `WriterError` variant, so the session reports `Written::Failed`
- [x] in `src/macos/audiofile.rs` add `File::close(self) -> Result<(), i32>` that returns the status of `AudioFileClose`, and keep `Drop` for the paths that do not call it, without closing twice
- [x] in `src/remux.rs` make a short write an error, compare the packets written with the source's packet count before returning, and close the output through `File::close`; add the `RemuxError` variants this needs
- [x] keep `Empty` for a source that opens and holds no packet
- [x] write a test that a fixture encoded through `writer::spawn` under the name `<stem>.aac.partial` remuxes into `<stem>.m4a.partial`, and that the result reopens with the same packet count
- [x] write a test that the same fixture with its last few hundred bytes cut off remuxes to the whole packets it still holds, and that the packet count of the result equals the count the cut source reports
- [x] write a test that a 0-byte source is an error
- [x] write a test for the comparison of expected and written packets as a pure function (equal, fewer)
- [x] verify the existing writer tests still report no error for a recording that closed cleanly
- [x] run `mise run check` and the per-task gate - must pass before task 2

### Task 2: The start record and the lease

- [x] in `src/sink.rs` add the start record type (serde), the two-variant enum for its `hook` field, `Lease` (held with its open file, or absent), and the path helper for `<stem>.json.partial`
- [x] rewrite `reserve` in the four steps of Technical Details, with the opening of the start record as a parameter, the fallback for a file system without `flock`, and `m4a` in `finished`
- [x] carry the lease in `Session`; make `start_session` pass the start record's fields to `reserve` and remove both files when capture does not start; `main` tells the session whether a hook is configured (extend `Settings` with the same enum)
- [x] until task 3, `finish_session` removes the start record after `sink.accept` returns `Ok`, so no test directory keeps one
- [x] write a test that a second `File` on a reserved start record gets `HeldByAnother` from `macos::try_lock`, and `Taken` after the lease is dropped
- [x] write a test that a start record that already exists moves the reservation to the next suffix
- [x] write a test that an audio file that already exists removes the own start record and moves to the next suffix
- [x] write a test that a completed sibling (`.json`, `.aac`, `.m4a`) found after both claims removes both files and moves on
- [x] write a test that the start record on disk parses back to the fields it was given, and that its mode is 0600
- [x] write a test that a capture that fails to start leaves neither file
- [x] write a test for the mapping of the open error to the fallback as a pure function (`ENOTSUP`, `EOPNOTSUPP`, another code)
- [x] write a test that two reservations of the same stem, with the opening injected to answer "unsupported", get two different audio files, write no start record and unlink nothing
- [x] run `mise run check` and the per-task gate - must pass before task 3

### Task 3: The lease in `Sink::accept` and the commit order

- [x] change `Sink::accept` to take the lease; update `FakeSink`, the `hook` test that calls `accept`, and the `sink` tests
- [x] add the path helpers for `<stem>.m4a.partial` and `<stem>.json.staged`, and replace the body of `LocalFolder::accept` with the commit order, with the cleanup of step 3 as a function of its own
- [x] remove `remux::destination_for` and its tests: the commit order names the remux destination itself and nothing else calls it
- [x] remove the temporary start-record cleanup task 2 put into `finish_session`
- [x] write a test that a normal session leaves exactly `<stem>.m4a` and `<stem>.json`, and no `.partial` or `.staged` file
- [x] write a test that the sidecar bytes of a normal session equal a fixture written from today's format
- [x] write a test that a source the remux refuses ends as `<stem>.aac` with a sidecar naming it and no `<stem>.m4a.partial`
- [x] write a test that a session with zero packets keeps today's outcome
- [x] write a test that calls the cleanup function on a committed fixture whose source path is a non-empty directory: the sidecar and the start record stay, and the function reports the cleanup as unfinished
- [x] write a test that a source the remux refuses, with a `<stem>.m4a` left by an earlier attempt, ends with `<stem>.aac` alone and a sidecar naming it
- [x] write a test that a session with an absent lease completes to `<stem>.m4a` and `<stem>.json`
- [x] write a test that a failure before the commit point (the staged name taken by a directory) returns an error and leaves the source and the start record in place
- [x] verify the existing end-to-end test of the sink and the hook is still green
- [x] run `mise run check` and the per-task gate - must pass before task 4

### Task 4: Recovery

- [x] in `src/sink.rs` (or `src/sink/recover.rs` if the file is split - declare the module) add the types for what was found on disk and for the action, and the pure `decide`
- [x] extract the sidecar validity test from `hook::job_for` and `hook::beside` so recovery and the hook share it, without changing what the hook accepts
- [x] add the origin field to `Recording` and `recovered` to the sidecar, serialized only when the origin is a recovery
- [x] add `LocalFolder::recover(&self, dir, stop)`: the walk, the open, `try_lock`, the identity check after the lock, `decide`, the execution of each action, the one warning for audio files without a start record
- [x] build the recovered `Recording` and run it through the commit function of task 3
- [x] make `LocalFolder` `Clone`; in `src/main.rs` start the recovery thread after the hook is spawned and before `session::run`, with the session's `output_dir`; join it after `session::run` returns (task 6 fixes the final order)
- [x] write one test of `decide` per row of the table in Technical Details
- [x] write tests for the hook eligibility of a recovered recording: every combination of hook then and hook now
- [x] write tests that an unparsable start record and an unknown combination both decide to leave everything
- [x] write a test per action that builds the state by hand, with a real ADTS fixture where a remux runs, and asserts the files and the sidecar afterwards
- [x] write a test that a recovered sidecar says `recovered` and `write_failed`, takes `ended_at` from the source's modification time, and is found by `hook::scan` when it is pending
- [x] write a test that a session whose first attempt promoted `<stem>.m4a` and then failed before the commit is completed by recovery with one audio file: the m4a when the remux succeeds again, and `<stem>.aac` alone when the source is replaced by one the remux refuses
- [x] write a test that a start record whose lease is held is skipped and nothing of its stem changes
- [x] write a test that an audio file without a start record is untouched
- [x] write a test that `stop` returning true ends the walk before the next start record
- [x] write a test that a missing directory is not an error
- [x] write a test that recovery run twice over the same directory changes nothing the second time
- [x] write a test that a committed session whose cleanup failed earlier is cleaned by recovery without rewriting the sidecar and without sending it to the hook again
- [x] verify the existing `hook` tests for `job_for` are still green
- [x] run `mise run check` and the per-task gate - must pass before task 5
- [x] + `sink::reserve` moves to the next suffix when its start record has no name left once the lock is its own (`nlink` 0): recovery runs beside the first session and can take an empty record between its creation and its lock, which would leave that session unrecoverable

### Task 5: The deferred sink

- [x] add `src/finish.rs` with `Deferred`, declare it in `src/main.rs`
- [x] in `main` wrap `LocalFolder` in `Deferred` and pass it to `session::run`
- [x] in `src/session/mod.rs`, where the fakes live, write a test that a deferred sink whose inner sink is blocked does not keep the loop from starting the next session: the inner sink signals on a channel when `accept` is entered and then blocks on a channel the test holds; the test waits for the signal (an `InputTaken` sent earlier would resume the first session inside the grace period instead of starting a second one), sends the second `InputTaken`, waits until `FakeCapture`'s start count reaches 2, then releases the sink
- [x] write a test that endings are finalized in the order they were handed over
- [x] write a test that `join` returns only after every queued ending was accepted
- [x] write a test in `src/finish.rs` that builds a `Deferred` whose receiver is already dropped: `accept` returns without calling the inner sink, the start record and the audio stay on disk, and a second `File` on the start record gets `Taken` from `macos::try_lock`
- [x] run `mise run check` and the per-task gate - must pass before task 6

### Task 6: The exit order

- [ ] make `Shutdown::request` a method outside `#[cfg(test)]`
- [ ] extract what follows the poller's spawn in `src/main.rs` into the generic function of Technical Details (the sink by value, `run` borrowing it, `join_sink` consuming it, two more closures, `&Shutdown`) and call it with the real parts
- [ ] write a test that passes closures writing into a shared log and asserts the order: run, sink joined with `shutdown.requested()` already true, recovery joined, hook joined
- [ ] verify the existing tests `a_raised_shutdown_does_not_wait_for_the_child` and `a_raised_shutdown_leaves_an_undelivered_recording_pending` in `src/hook.rs` still pass with the non-test `request`; add no duplicate
- [ ] run `mise run check` and the per-task gate - must pass before task 7

### Task 7: Flow statistics

- [ ] in `src/capture/ring.rs` add the two maxima to the shared state, update them in `push`, and expose them and the running totals of blocks and dropped blocks to the consumer side
- [ ] in `src/writer.rs` read the totals and the maxima from the consumer when the thread stops and return them in `Finished`
- [ ] in `src/session/mod.rs` log the one line per session; add `dropped_blocks` to `Recording` and fill it
- [ ] in `src/sink.rs` serialize `dropped_blocks` only when it is greater than 0; a recovered recording reports 0
- [ ] write ring tests: the high-water mark after pushes and drains, the largest block, both unchanged by a drain
- [ ] write a ring test, with direct `push` and `drain` calls, that the total of dropped blocks adds up over several drains
- [ ] write a writer test that `Finished` carries the consumer's totals for a session with no drops
- [ ] write sink tests: a sidecar with drops carries the field, one without is unchanged
- [ ] run `mise run check` and the per-task gate - must pass before task 8

### Task 8: Verify acceptance criteria

- [ ] verify every property in the Overview against the code and the tests
- [ ] verify no test added by this plan sleeps to prove an order
- [ ] run `mise run check`
- [ ] run `cargo +1.100.0 clippy --all-targets -- -D warnings`
- [ ] run the unsafe containment grep
- [ ] verify every new module file is declared with `mod`

### Task 9: Update documentation

- [ ] `README.md`: the file table (the start record, the staging names, that `.aac` is now only the fallback), the sidecar fields `recovered` and `dropped_blocks`, what recovery does and what it does not restore (the counters, the exact end time), that an audio file without a start record is left alone
- [ ] `CLAUDE.md`: the module layout (`src/finish.rs`), a section on the start record, the lease, the commit order and recovery with the reasons from Rejected alternatives, the exit order, the sentence in the hook section about how the sidecar is written, and the rule that a start record is only ever opened close-on-exec

## Post-Completion

*Items requiring manual intervention or external systems - no checkboxes, informational only.*

**Manual verification:**
- Run the daemon built from this branch, start a meeting, `kill -9` the daemon mid-session. After it starts again: the recording exists as m4a, its sidecar says `recovered`, and the hook command ran once.
- `launchctl bootout` during a long finalization: the next start completes what the kill cut.
- An `output_dir` on a volume without `flock` (an SMB share): a session starts and completes, the log names the missing lease once, and no `<stem>.json.partial` is left behind by the failed open. If one is left, that is a finding to bring back.
- Two meetings back to back, the first one long: the second starts while the first is still being finalized.
- An upgrade (`brew upgrade`) while a hook command runs and nothing is being finalized: the command is killed within a second of the session loop ending and the daemon exits. With a finalization or a recovery in flight the exit waits for it; note how long.

**Measurement this plan enables:**
- Read the per-session flow line after a week of real meetings: the high-water mark against 64 slots and the largest block against 4096 frames, with and without load on the machine. `ProcessType`, the ring size and a guard on the writer are decided from those numbers, in a later plan.

**Audio files without a start record:**
- `*.aac.partial` files without a start record stay where they are and are named in the log at every start. They come from older versions, from a volume without `flock`, or from a crash in the instant between the two claims of `reserve`, which leaves a 0-byte file. Removing them is a manual decision.
