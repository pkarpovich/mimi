# CLAUDE.md

Conventions this crate is built under. Everything here was established by measurement on this machine during planning, or is a rule that keeps the measured behaviour from being undone.

## Module layout

```
src/main.rs             CLI entry: run | install | uninstall | --check-config
src/identity.rs         the name and bundle identifier of the build channel: release or preview
src/plist.rs            Info.plist template rendering (reached by build.rs through include!)
src/config.rs           TOML config, defaults, validation
src/activity/mod.rs     ActivitySource and DeviceSource traits, AudioProcess, ActivityEvent
src/activity/poller.rs  the polling loop, device-change sampling
src/activity/diff.rs    pure snapshot diffing
src/session/mod.rs      session lifecycle, orchestration, the run loop
src/session/decide.rs   pure allow-list matching, label, state machine
src/capture/mod.rs      Capture trait, TrackKind, CaptureConfig, ring producer handle, Formats
src/capture/tap.rs      tap + aggregate lifecycle, IOProc, rebuild                   (unsafe)
src/capture/layout.rs   pure AudioBufferList -> tracks interpretation
src/capture/ring.rs     lock-free hand-off from the IOProc to the writer thread
src/capture/silence.rs  pure all-zero detection over a window
src/capture/devices.rs  pure rebuild decision over devices and rate
src/writer.rs           ExtAudioFile ADTS AAC writer, stereo fold, resampling        (unsafe)
src/remux.rs            ADTS -> m4a packet copy at completion
src/sink.rs             Sink trait, local folder, start record and lease, commit order, sidecar JSON
src/sink/recover.rs     completion of the sessions a dead daemon left, pure recovery decision
src/finish.rs           the deferred sink: the finisher thread
src/speech.rs           the live transcript switch: the worker beside the executable, its model directory, the registry
src/hook.rs             completion-hook thread: sidecar ledger, shell run, retry
src/window.rs           the meeting window: event loop, link handling, the page's message channel
src/provider/mod.rs     Provider trait, the list of providers, which one claims a link
src/provider/meet.rs    Google Meet: the links it claims, its user agent
src/provider/meet.js    the script injected into Meet pages, one audio track per remote participant
src/tracks/mod.rs       participant tracks: the thread that owns one mono file per page track
src/tracks/message.rs   pure parsing of what the meeting page posts, base64, refusal throttle
src/tracks/place.rs     pure placement of a block on its track, the session timeline, file names
src/executable.rs       the running binary's identity, and the watch that retires the daemon when it is swapped
src/service.rs          launchd agent install/uninstall
src/instance.rs         the advisory single-instance lock
src/macos/mod.rs        raw Core Audio property helpers                              (unsafe)
src/macos/audiofile.rs  AudioFile open/create/packet copy for the remux              (unsafe)
src/macos/menu.rs       the application menu the meeting window needs                (unsafe)
src/macos/page.rs       ending a meeting page when its window goes                   (unsafe)

crates/speech-protocol/src/lib.rs      record header, limits, lanes, millis
crates/speech-protocol/src/hello.rs    the hello payload
crates/speech-protocol/src/records.rs  incremental decoder of the recorder's records
crates/speech-protocol/src/lines.rs    the worker's lines and their incremental decoder
crates/speech-worker/src/main.rs       mimi-speech: arguments, the reader thread, exit codes
crates/speech-worker/src/lib.rs        what the binary and the parity command share
crates/speech-worker/src/engine.rs     Engine trait and Unit
crates/speech-worker/src/inert.rs      the engine without a model
crates/speech-worker/src/worker.rs     records -> engine -> lines, and the reader
crates/speech-worker/src/backlog.rs    the queue of records, bounded by the audio it holds
crates/speech-worker/src/mel.rs        pure log-mel
crates/speech-worker/src/resample.rs   to 16 kHz, with the resampler's delay removed
crates/speech-worker/src/greedy.rs     pure RNN-T greedy decoder over a Scorer
crates/speech-worker/src/words.rs      pure pieces -> word releases
crates/speech-worker/src/place.rs      pure token frames -> positions of the recording
crates/speech-worker/src/model.rs      model directory, ONNX sessions, the acoustic step
crates/speech-worker/src/gigaam.rs     the engine: one stream per lane over Acoustics
crates/speech-worker/examples/parity.rs  the engine on the real model against the vendor's loop
crates/speech-worker/tests/process.rs  the built worker run as a process
crates/speech-worker/tests/host.rs     the built worker run through the supervisor
crates/speech-host/src/tee.rs          the writer's hand-off of written blocks, its ending
crates/speech-host/src/feed.rs         pure blocks -> records, every hole a gap record
crates/speech-host/src/ledger.rs       what has been sent to the worker
crates/speech-host/src/monitor.rs      pure check of the worker's lines against the ledger
crates/speech-host/src/transcript.rs   <stem>.live.jsonl: lines, outcome, size limit
crates/speech-host/src/supervisor.rs   one worker: the control, feed and reader threads
crates/speech-host/src/registry.rs     one running and one retiring supervisor, the bounded close
```

## Unsafe containment

`unsafe` lives in exactly three places: `src/macos/`, `src/capture/tap.rs` and `src/writer.rs` - the code that touches Core Audio, AudioToolbox, AppKit and WebKit directly. Nothing above them sees a raw pointer. The check is a grep, and it is part of the definition of done:

```sh
! grep -rn 'unsafe' src --include='*.rs' | grep -vE '^src/(macos/|capture/tap\.rs|writer\.rs)'
```

Consequences worth knowing before reaching for a fourth location: `libc::getuid` is wrapped as `macos::user_id()` so `src/service.rs` stays safe, and `src/capture/ring.rs` is a lock-free SPSC ring written in *safe* Rust over atomic indices with samples held as `AtomicU32` bit patterns, rather than the obvious unsafe implementation.

The crates under `crates/` have no exception at all: each crate root, the integration test included, starts with `#![forbid(unsafe_code)]`, so the compiler is the check there and the grep stays on `src`.

## The speech wire format

Transcription runs in a process of its own, `mimi-speech`, fed PCM on stdin and answering with lines on stdout. A crash, a hang or a memory leak in an engine then costs the transcript of one meeting and never the recording. The recorder starts it only with `live_transcript` on and always with `--model <dir>`, and `Mimi.app` ships it. Without arguments its engine is the inert one, which recognizes nothing and keeps the protocol and supervisor tests independent of any model. The format is version 1 with no promise of stability, and it is defined by bytes and JSON rather than by Rust types, so that an engine written in another language can speak it. Any other argument of `mimi-speech` is a usage line on stderr and exit 64.

**The worker is its own package, not a second binary of `mimi`.** `build.rs` embeds the daemon's `Info.plist` into every executable of its package, so a `[[bin]]` there would carry the daemon's bundle identifier and microphone usage strings. Cargo dependencies also belong to a package, so the engine's runtime would enter the recorder's graph.

**`speech-protocol` and the worker are two members, not one with both targets.** The recorder depends on `speech-protocol` through `speech-host`, and the engine's runtime, a dependency of the worker's package, must not become a dependency of the recorder.

**`default-members` is what makes the check cover the crates.** With `members` alone, `cargo test` and `cargo clippy --all-targets` check the root package only, and a member with dead code and a test that does not compile passes both. `mise run check` and CI name no `--workspace`, so a new crate goes into both lists.

**Frames are the only clock.** Both directions count frames of the PCM the recorder sends, from the first frame of the stream, in half-open ranges. Milliseconds on the wire would be a second clock and a rounding rule both sides had to share; `millis` is the one place the two units meet.

**Hello is sent when the rate is known,** which is when the first block of audio exists, so a worker waits for it without a deadline of its own.

**`ready` means hello was accepted.** With `--model` the model opens before the first record is taken, so the load counts against the host's ready timeout, and the reader thread takes audio off the pipe meanwhile. The ready timeout is not the only bound on a load: once the backlog (10 s of audio) and the pipe are full, the feed's write stops and the stall timeout runs, so a load of more than about 20 s ends as `worker stalled`. A `gap` line only answers a gap record the recorder sent and has to match it exactly; the recorder refuses any other as a protocol violation. A worker that loads slowly therefore holds the audio that arrives meanwhile rather than discarding it, and letting version 1 drop audio means changing the monitor's gap rule first.

**A gap is a boundary.** Lost audio is a record of its own, ranges are contiguous, and nothing is concatenated across the hole: the pending phrases are printed, then the `gap`, and a new run starts at its end.

**Only an end record completes a session.** End of input alone cannot tell a finished meeting from a killed recorder, so only the first is exit 0 with `bye`. A killed recorder is exit 3 when the input stops between records, and exit 2, a truncated stream, when it stops inside one - the likelier cut, since a pcm record is far larger than a pipe takes at once - so exit 2 alone does not prove a protocol bug. Nothing after the end record is looked at: the outcome must not depend on how the pipe cut the bytes into reads, and `bye` must not wait for the recorder to close the pipe.

**Limits live inside the decoders.** A length from the wire is checked before anything is allocated for it, and `Lines` refuses an over-long line as soon as the limit is passed rather than after a newline - a `read_line` followed by a length check has the line in memory by then. The library has no I/O: it takes byte slices and returns at most one record or line per call, and whoever owns a pipe feeds it.

## The speech engine

GigaAM-v4 RNN-T in streaming mode, on the CPU through ONNX Runtime. The model is a directory that `scripts/speech-model.fish` builds on the user's machine: the worker checks it, mimi never downloads it, and every `ModelError` is exit 5, which the transcript reports as `no model`. An `EngineError` after `ready` (a failed run, an output of another shape) is exit 2, the same code as a truncated stream, and the transcript reports it as `worker exited`.

**The mel is computed outside the graphs.** The graphs take log-mel features, so `mel.rs` has to be the featurizer the model was trained with: a golden file made by torchaudio holds it to 2e-3. It is a direct transform over precomputed tables, with no FFT dependency.

**The context is 16 frames, a constant, never read from the manifest.** It is the `context_frames` input of the step graph, not a property of the files: `scripts/speech-model/build.py` exports the graphs with 160 ms of future context and runs the reference loop with 640 ms. 16 frames of 40 ms are the 640 ms, and the worker's manifest has no field for it.

**One call is one packet of 64 mel frames.** Two packets are never joined into one call, and a full packet has to give exactly 16 encoded frames, because every position rests on a token frame being 640 samples at 16 kHz. The parity command compares tokens and their frames with the vendor's loop.

**State tensors are bound by name.** The 4 frontend and 54 cache tensors go back in as `next_*` of the same index, never by their order or their shape.

**The device policy is set to the CPU on every session.** The builder of `ort` sets `MaxEfficiency` by itself and no error says so. Measured before the engine was written, without the call: 7.5 s to load instead of 3.2 s, 6.4 times real time per lane instead of 9.4, a peak of 1.26 GB instead of 1.10 GB. Every session goes through `model::session`.

**The telemetry of ONNX Runtime is off, and the README promises it.** The one environment of the process is `model::environment()`, built with `with_telemetry(false)`, so no code builds another.

**No LTO while `ort` is at `=2.0.0-rc.15`.** pykeio/ort#681 reports that the release link fails under LTO on macOS. It was not reproduced here.

**Every `rust-cache` step names `~/Library/Caches/ort.pyke.io`.** `download-binaries` keeps the runtime there, not in `target`, and a restored `target` without it fails the link with `could not find native static library onnxruntime`.

**Resampling is `rubato`, with its delay removed,** so the first sample at 16 kHz belongs to the first sample received.

**A unit is never empty and never overlaps the one before it on its lane.** While audio flows a unit ends at least 160 samples at 16 kHz before the frames received, so the cut at the frames received acts only in `flush`. A unit with no room left is a defect of the engine: it is counted in `unplaced`, named on stderr and left out, and `speech-parity` fails when the count is not 0.

**A run shorter than 32 mel frames, about 330 ms, is not encoded.** Every run is padded to a whole packet, so on the real model it costs about 125 ms for two lanes however short it is. A worker that fell behind gets a gap before almost every block, 21 ms at 24 kHz, and encoding those would keep it behind for the rest of the meeting. Runs of about 120 ms cost as much as they last, which is why the threshold stands well above that. A skipped run costs 0.4 ms.

**A word waits for the next one.** `words.rs` releases what stands before the last piece that starts a word, and everything when a packet brings no token. Measured as a replay of the parity clip's tokens: a piece was held 0.64 s in the median and 1.28 s at the 95th percentile. That is not a bound: while each packet brings only continuation pieces the hold goes on. The one bound is on the word in progress, with or without a piece that starts it: once it is longer than 64 pieces everything held is released.

**Only the host makes gaps.** The monitor refuses a `gap` line the host did not ask for, so a worker that falls behind never drops audio: the backlog blocks at 10 s of audio, the feed's write stops, the tee fills and the host writes the gap record. The 10 s are the host's `Timeouts::end`: a longer backlog would drain after the end record in time only with an engine that much faster than real time, so the two change together. A gap record weighs 20 ms in the backlog (`GAP_COST`), so that a full backlog holds about 500 unanswered gaps at most, half of the host's `GAPS_MAX`.

**A test never needs the model directory.** The real runtime is tested on `echo.onnx`, the loops on scripted scorers and acoustics. What only the real model can prove is `mise run speech-parity`, which is not part of `mise run check` and fails when the model is absent. Run it after any change to the engine. `mise run speech-parity -- --worker <path>` also runs that `mimi-speech` on the clip through the wire format, which is how a bundled and signed worker is checked.

The three files in `crates/speech-worker/tests/data` come from one command, which gave the committed bytes when it was run:

```sh
uv run --no-project --python 3.12 --with-requirements scripts/speech-model/requirements.txt --with "gigaam @ git+https://github.com/salute-developers/GigaAM.git@323ca6982c2238f9a7dd728e769dce09e1bcb908" python -I scripts/speech-model/fixtures.py crates/speech-worker/tests/data
```

## The recorder side of the live transcript

The rule of the finalization work holds without exception: nothing beside the recorder may take the recorder down or make it wait. A worker that crashes, hangs, floods its output or never starts costs the transcript of one meeting, never a block of the recording, never the start of the next session, and never more than a fixed bound of the exit.

**Everything the recorder does about speech is a library crate, `speech-host`.** Inside `mimi` the parts would have had to appear together with their only caller or fail the dead-code lint. As a library they are built and tested bottom-up, and the recorder's part is the tee in the writer and the wiring in `session`, `speech` and `main`.

**The tee is a bounded channel with `try_send`, and each block carries its position.** The writer offers a block only after `file.write` accepted it, so a position is a count of the frames the file was given, at the client rate of its first block, and the transcript's clock is the recording's. Blocks vary in length after resampling, so a drop counter would give neither end of a hole: `Feed` derives every hole from positions, at the head, in the middle and at the tail. Blocks the capture ring lost never reach the file and are not gaps. `capture::ring` was not reused: it is the real-time ring, two separate tracks in fixed slots. `TEE_SLOTS` counts blocks, and a block is one IOProc callback, measured at 512 frames, not the ring slot's 4096-frame capacity: 512 slots are about 5 s of a meeting.

**The ending is not an item of the queue.** `Tee::close` publishes it in a slot both ends share and then drops the sender, so a full queue cannot lose it, and a sender gone with no ending is a writer thread that died. The writer closes the tee after `file.close()`: closed before it, a file whose close failed would get a transcript that calls itself complete. `WriterSettings` is neither `Clone` nor comparable for the same family of reasons - a second sender would keep the feed waiting after the first was closed.

**Three threads per session: feed, reader and control.** The feed writes the worker's stdin, the reader reads its stdout and writes the transcript, and the control thread owns the child and every deadline. A worker that stops reading fills the pipe, and a thread blocked in `write` sees no deadline, no end and no cancel. A blocked disk holds a thread the same way. So the thread that decides to kill does neither: it never writes to the worker, and between the spawn and the report of the reap it does not touch the disk. The registry frees a place on that report, so a transcript stuck on a dead disk does not take a worker's place. The kill closes both pipes, which ends a blocked write and a blocked read; the `abandoned` flag ends the feed's wait for a block, which a kill does not.

**Progress is the pipe, not the phrases.** A real engine prints nothing during silence, so the stall deadline is a write that does not return. `Timeouts::end` also runs once the feed is over without an end record, or a worker that ignores its closed stdin would hang the supervisor.

**A record is entered in the ledger before it is written to the worker, one record at a time.** Entered after the write, a fast worker's answer reaches the reader first and is refused. Entered for several records at once, a worker could acknowledge audio it was never sent. The worker's output is not trusted: `Monitor` checks every line against the ledger before it reaches the transcript, the first violation ends the feed, and `GAPS_MAX` keeps a worker that reads and never answers from growing the ledger without bound.

**The worker stays in the recorder's process group.** It has no descendants, and launchd removes the job's own group when the daemon dies; a group of its own would outlive a killed daemon until it noticed the closed pipe. The price is that a terminal's Ctrl-C signals the worker too, so the open transcript of a foreground run ends as `worker exited`. It is started through `nice`, which execs in place, so the child's pid is the worker's; `nice` reports a program it cannot run as 126 or 127, which is why those two codes read as `worker not started`.

**Workers are spawned one at a time.** On macOS `std` creates a pipe and marks it close-on-exec in a second step, so two spawns at once can hand one child a worker's pipes: that worker never sees end of input, or the transcript gets no `end` line until the child exits. The hook's `sh` goes through the same `spawn_alone`, and so must any other process the daemon starts.

**The session loop never joins anything of speech and never does its I/O.** `Transcripts::begin` is called with capture already running, so it only starts a thread: the transcript is created and the worker spawned on the control thread. `finish_session` does nothing about speech - the writer's close of the tee is the whole signal. Joining the supervisor there would make the next session wait for the worker's goodbye, which is the wait the finalization work removed.

**A new session cancels the old worker, and a third is refused.** Refusing the new session instead would cost a whole meeting its transcript to save the last phrases of the one before. One worker running and one being killed is the bound, so while the retiring one is not reaped the new session gets no transcript.

**The exit drains for a fixed time before it cancels.** Supervisors do not watch the shutdown flag: it goes up right after the last writer closes, so the last transcript of every clean exit would end as `shutdown`. `Supervisors::close` runs after the flag and before the join of the sink, waits `SPEECH_EXIT_DRAIN` for the supervisors to finish on their own, cancels what is left and waits `SPEECH_EXIT_REAP` for the reaps. It never waits for a transcript's disk, so a cancelled transcript can be left without its `end` line.

## Each buffer is a track; channels live inside it

The IOProc's `AudioBufferList` is interpreted by `capture::layout::interpret`, and the rule is measured, not assumed:

- Two buffers means buffer 0 is the microphone (1 channel) and buffer 1 is the tap (2 channels),
with the same frame count.
- One buffer means no input device is in the composition: system audio only, no microphone.
- A buffer with more channels than the track needs is mixed down by averaging.
- Frame counts that disagree between buffers are truncated to the shorter one.
- A track is identified by its **position** in the list, never by which entries happen to carry
samples. A buffer that arrives with no channels or no data leaves its own track empty; it does not promote the other buffer into its place. Ranking the non-empty entries instead puts the microphone on the system track whenever the tap delivers an empty buffer, and `writer::fold` then swaps the channels for those blocks.

Reading channels *within* a buffer as if they were the two tracks produces a file where the sources are concatenated rather than separated. That mistake was made once during the spike; there is a test named for it. Do not "simplify" the layout code back into channel indexing.

## The delivered sample rate comes from the aggregate, never from the tap

Read `kAudioDevicePropertyNominalSampleRate` **on the aggregate device**. `kAudioTapPropertyFormat` reports 48000 Hz regardless of the truth - on AirPods Pro, where the stream is really 24000 Hz, it still says 48000, and a file written from that plays at double speed.

The rate is not a constant and must not be read once. It changes when the default device changes, and it changes when a device switches mode without changing identity: opening the microphone forces AirPods into headset mode, same UID, different rate.

Two rates exist and they are not interchangeable. The rate the **writer** works from is the aggregate's, read after every build and published per generation through `Formats`. The rate the **rebuild decision** works from is the default *input* device's, sampled by `activity::poller` - there is no aggregate at poll time, and it is the input device that changes rate when AirPods enter headset mode. `rebuild_needed` therefore compares a poller sample against a poller sample: `Tap`'s baseline is the `Devices` its last successful build was handed, never `Tap::sample_rate()`. Seeding one side of that comparison from the aggregate makes it meaningless.

Every device sample the run loop holds comes from the poller, including the first one. The poller announces its own baseline as a `DevicesChanged` before its first pass, and `main` starts the loop from an unset `Devices` rather than sampling Core Audio itself. A sample taken on another thread before the poller existed can already be stale by the time the poller sets its baseline, and nothing would ever correct it: the poller emits a change, not a state, so a change inside that window is one the loop never hears about, and the first session would be built on devices that are gone.

The rate can also move under a running capture with no event from the poller. Measured in the first meeting recorded through the window, with AirPods as both default devices: the session started before anything held the microphone, the aggregate reported 48000 Hz on two readings 25 ms apart, and mimi's own `AudioDeviceStart` then put the AirPods into headset mode. The poller emitted no `DevicesChanged`, capture was never rebuilt, and a session of 483 s became a file of 239 s that plays at double speed. A meeting application never produces this order, because it holds the microphone before mimi builds anything. So the run loop calls `Capture::refresh` on every pass while a session is open. `drift` compares a fresh reading of the aggregate with the published rate, and once two consecutive readings agree on another rate the tap publishes it under a new generation, which the IOProc reads from an atomic and stamps on its blocks. Capture is not rebuilt for this: the same recording shows both tracks stayed valid across the switch, and a rebuild releases the microphone, which lets the AirPods fall back and run the same race again.

## `tapautostart` is 0

`kAudioAggregateDeviceTapAutoStartKey` is a start gate, not a convenience. Measured twice: with the key set to 1 and an aggregate whose only source is the tap, no buffer ever arrives while nothing is playing - `AudioDeviceStart` returns 0 and the IOProc never fires. With the key set to 0 and the same composition, the first buffer arrives after 55 ms. Setting it to 1 makes capture depend on somebody else producing audio first, which is exactly the wrong dependency for a recorder.

The rest of the aggregate description matters too: sub-device and tap entries are **dictionaries** (`{"uid": ...}`, plus `{"drift": 1}` on the microphone), not bare UID strings. An array of bare UUID strings is accepted by the API and yields a tap that contributes nothing.

The teardown sequence is `AudioDeviceStop`, `AudioDeviceDestroyIOProcID`, `AudioHardwareDestroyAggregateDevice`, `AudioHardwareDestroyProcessTap`, in that order, in one helper that the stop path, the rebuild path and `Drop` all call.

## A device change rebuilds capture without closing the file

Measured: when the default device changes mid-recording, the IOProc keeps firing - its rate even doubles - but the data becomes first duplicated across both tracks and then entirely zero. Callbacks alive, counters healthy, file silent. So a device change is not something to tolerate; it must rebuild the tap and the aggregate.

The file and the writer thread stay open across that rebuild. The recording is one artifact, and the gap is the settle delay. The captured-device baseline is updated only after a successful start, so a failed attempt is retried (three attempts, 250 ms apart) rather than suppressed. On exhaustion the session keeps its file and the sidecar records the failure.

`devices::rebuild_needed` takes the rate as an input alongside the two device UIDs, because AirPods change rate without changing UID. It also takes an `Io`, because a rebuild that exhausted its attempts leaves the baseline pointing at devices no capture is running on any more: without that input, devices that returned to what the session started on would be judged unchanged and the recording would stay silent for the rest of the meeting.

That `Io` input is only reachable if somebody asks again, and the poller emits `DevicesChanged` on a change, not on a state. So the run loop owns a `Recovery`: capture it wanted but does not have, retried every `RECOVERY` seconds regardless of which event woke the loop. It covers both directions the same way - a rebuild that exhausted its attempts, and a session start that failed while the meeting app keeps holding the microphone and therefore produces no second `InputTaken` to trigger another attempt. Recovery is throttled rather than run on every tick because a permanently failing rebuild sleeps 750 ms per round, and a permanently failing start would otherwise log five times a second.

## Format generations, and why the writer resamples

The ring's blocks carry a **format generation**, a counter incremented on every capture build and on every rate `refresh` finds changed. The writer decides what to do from the generation of the block it is about to write, so blocks captured at the old rate are handled at the old rate. Without that, blocks queued at 24000 Hz would be converted as if they were 48000 Hz at the exact moment the default device changes.

`ExtAudioFile` refuses a *different* client format once writing has started - probed directly: the first `kExtAudioFileProperty_ClientDataFormat` succeeds, re-applying the same rate succeeds, but a different rate returns `-66565` (`kExtAudioFileError_InvalidOperationOrder`) and every later write fails too. So the client format is established by the first block and stands for the life of the file; a later generation captured at another rate is **resampled onto it** instead. The silence detector and the resampler both reset on a generation change, which is the rebuild boundary the writer can see.

Two formats, not one. The **file** format is AAC at `config.sample_rate`, set once at creation - that is the rate the sidecar reports and the rate the file plays at. The **client** format is float PCM at the rate the aggregate delivered for the first block written, and `ExtAudioFile` converts between the two. Only the client format is bound to a generation.

The `ExtAudioFileRef` is created, used and closed only on the writer thread. The rebuild path reaches the writer solely by pushing blocks with a new generation.

## The AAC bit rate is a three-step sequence

Order matters: set the client format first (that is what instantiates the codec), read the converter out with `kExtAudioFileProperty_AudioConverter` and set `kAudioConverterEncodeBitRate` on it, then commit by setting `kExtAudioFileProperty_ConverterConfig` to a **pointer-sized NULL**. Skipping the commit makes the setting silently do nothing; passing a `UInt32` zero instead of a null pointer crashes the writer thread.

## Real-time discipline

The IOProc runs on a real-time thread and must not allocate, lock, block or touch the filesystem. It interprets the buffer list into a scratch the block owns, copies both tracks into the preallocated ring, and returns. The writer thread drains the ring and does the fold, the encode and the write. Writer errors go into a shared slot, read after the thread joins - never a panic on that thread.

## The two-track seam

Microphone and system audio stay separate concepts from the IOProc all the way to the writer. The ring carries them apart. They are folded into interleaved stereo in exactly one place, `writer::fold`: left is the microphone, right is the system mixdown, and when the microphone track is absent its channel is silence rather than a copy of the system track.

## A session is claimed by a start record that holds a lock

`sink::reserve` claims a stem by creating `<stem>.json.partial` with an exclusive `flock`, then the `.aac.partial`, then checks the completed siblings, and only then writes the record. The open descriptor is the lease: it travels with the session and is released after the commit. A start record nobody holds is an interrupted session, and an empty one never became eligible. The lease unlocks explicitly when dropped, not by closing alone: a child being spawned for the hook holds a copy of every descriptor until it execs. Recovery can take an empty record between its creation and its lock, so a reservation whose record has no name left (`nlink` 0) moves to the next suffix.

**A start record is only ever opened close-on-exec.** `std` does this by default, and any other way of opening one must keep it: a lease the hook's child inherits makes a dead daemon's session look live for as long as that child runs.

The lock is on a file mimi alone opens, not on the audio: the writer reopens the audio path through `ExtAudioFile`, and whether AudioToolbox takes a lock of its own is unknown. It is one lock per session, not one per directory, because a directory lock would make a session start wait for a recovery.

On a file system without `flock` (`ENOTSUP`, `EOPNOTSUPP`) the session still records, with no lease and no recovery. The failed open leaves an empty `.json.partial` behind: recovery passes over it in silence, and a filled source beside it is reported as unclaimed. The first such failure is remembered in `Locks` for the life of the process and no start record is opened again, because capture retries every `RECOVERY` seconds and each retry would add another file. A record written without a held lock would look abandoned to a recorder that can lock it. Nothing is unlinked after the failed open: an error from `open` is no proof of owning what the path names by then.

## The sidecar rename is the commit point

One function commits, for a normal end and for recovery alike: remux into `<stem>.m4a.partial` and rename; write the sidecar into `<stem>.json.staged` and rename; remove the source and the staging files; remove the start record; notify the hook. Before the sidecar rename the ADTS source is intact, so an error returns and leaves every file for recovery. After it the recording is complete and everything else is cleanup. The start record goes last, and only when the other removals succeeded: without it a leftover source is an audio file recovery never touches. A completed recording has one audio file, so a failed remux also removes an `.m4a` that an earlier attempt promoted.

That order only holds because nothing reports success on a truncated file: the writer closes the recording explicitly and a failed close is `Written::Failed`, and in the remux a short write, a packet count that differs from the source's and a failed close of the output are all errors.

A sidecar field added later is serialized only when it differs from its default (`dropped_blocks` above 0, `recovered` true), so the sidecar of a normal session stays byte for byte what it was. A fixture test holds that.

The target failure is a killed process, not power loss, so there is no directory `fsync` and no `F_FULLFSYNC`.

## Recovery completes what a dead daemon left

This is unrelated to the run loop's `Recovery`, which retries capture inside a live session.

`LocalFolder::recover` runs at startup on a thread of its own. It walks the start records, takes the lock of each one nobody holds without ever waiting for it, checks that the locked descriptor is still the file the name points at, and passes what is on disk to the pure `decide`. A sidecar counts as committed by the same test the hook's `job_for` applies, through `sink::beside` and `sink::regular_file`, so the two cannot disagree about what a sidecar names. A combination the commit order cannot produce - an `.m4a` with neither a sidecar nor a source is one - is reported and left alone. A file that cannot be read as audio is never deleted for that reason: only size 0 means nothing was recorded.

It touches only sessions that have a start record. A `*.aac.partial` without one is named in the log and left, with no age heuristic: nothing proves who owns it and there is nothing to describe it with. A 0-byte audio file beside an empty start record also stays, because a recorder that does not know start records and shares the directory holds exactly such a file until its first packets are flushed.

Recovery is a thread apart from the finisher: on one thread it would need priorities between interrupted sessions and live endings, and the lease already keeps the two apart. A recovered sidecar is `pending` only when a hook was configured both when the session started and now, so recovery publishes nothing the hook was not meant to see.

## Finalization runs off the session loop

`finish::Deferred` is a `Sink` that hands each ending to a finisher thread, so the loop goes back to watching the microphone without waiting for the remux or the sidecar. It decorates the sink instead of adding a second trait to the session loop. The queue is unbounded: an ending is a `Recording` and a lease, so a bound saves nothing, and a refused ending would wait for the next start. If the finisher has died, the ending is dropped with its lease and recovery completes it at the next start - finishing on the caller's thread would bring the wait back, and a panic in `accept` would take the session thread with it.

`Writer::finish` stays on the loop. It is one drain and one close on the same disk the loop already needs to create the next session's files, and keeping it there keeps the verdict and the write error synchronous and `Recording` a plain value.

**The exit order** is `run_until_exit` in `main`: the session loop returns, the shutdown flag is raised, the live transcripts are closed within their two bounds, then the deferred sink, the recovery thread and the hook are joined in that order. Raising the flag first is what stops a running hook command from holding the process, and stops recovery before its next start record. The first two joins have no time bound: they wait for the endings already queued and for the one session recovery is in.

## The completion hook delivers from the sidecar, not from memory

`on_complete` is one shell command run for every recording that completes while it is configured, until a run exits 0. The command is opaque; what mimi owes it is delivery, and the reasoning behind how that delivery is arranged is here rather than in comments.

**The sidecar is the only state.** There is no queue file, no marker file, no in-memory list that has to survive anything. The commit writes `"on_complete": {"state": "pending"}` into the staged sidecar that is then renamed into place - not in a second write afterwards - so no completed recording ever exists on disk without its pending mark, and there is no window between two writes for a `kill -9` to land in. The hook thread rewrites the field to `done` with an `at` after the run that succeeded, through a `<sidecar>.tmp` at mode 0600 and a rename, so a crash mid-rewrite leaves the sidecar as it was: still pending, delivered again later. `write_private` fsyncs before it returns, so the rename cannot publish a name whose contents never reached the disk. That is why the command has to be idempotent - a hook that exited 0 and then lost the rewrite is run again at the next start. It is also why a rewrite that fails because the sidecar is *gone* ends the job rather than retrying it: the sidecar is the state, so a command that moved or deleted its own `MIMI_SIDECAR` after exiting 0 has left nothing pending, and the next start's scan would not find it either. Retrying that one on a timer is the one way this design can run a command forever - every 30 minutes at the cap, over a recording no ledger entry names any more.

**The startup scan looks at `pending` only.** A sidecar with no `on_complete` field is not the hook's business: it was written before the hook was configured, and enabling a hook must not publish the archive retroactively. `Ledger.file` is `Option<String>` for the same reason - a sidecar from before this feature carries no `file` either, and it has to be passed over silently rather than warned about as unparsable. The cases that do warn are a sidecar that cannot be read or parsed at all, and a pending one that names no recording or whose audio is gone. An `output_dir` that does not exist yet is not one of them: `session::start_session` creates it on the first meeting, and the hook thread is spawned before that, so `scan` treats `NotFound` as an empty directory rather than warning on every start until the first recording exists.

**A sidecar names its own recording, and nothing else.** `file` is read back off the disk, so `job_for` accepts it only when it is exactly one normal path component and joins it beside the sidecar itself; `../`, an absolute path and an empty name are a warn and no job. It also has to be the recording *this* sidecar was written for - `<stem>.m4a` or `<stem>.aac` for the sidecar's own `<stem>.json`, which is the only pair the commit ever writes, for a normal end and for recovery alike. Without that binding a sidecar is a pointer at any regular file beside it, and a planted `evil.json` naming a recording whose own sidecar carries no `on_complete` hands the command a recording the hook was never meant to see - the retroactive publishing the pending-only scan exists to prevent. Bound to the stem, the name is unforgeable where it matters: mimi's sidecar already occupies the one name a planted one would need. The recording also has to *be* a recording where it stands, which is why the check is `symlink_metadata` and a regular file rather than `exists`: `exists` follows the link, so a symlink planted beside the sidecar is a path component that passes the first test and still hands the command a file outside `output_dir`. That check is shape, not a lock - mimi never opens the recording, the command does, so nothing mimi stats can bind what the command later resolves. `write_private` guards the same seam from the other side: `mode` and `truncate` describe a file the call *creates*, so a name that is already taken - a stale `<sidecar>.tmp` left by a crash - is opened `O_NOFOLLOW` and has its mode set on the descriptor rather than inherited. Neither is reachable while `output_dir` is the 0700 directory mimi creates; both are what keeps an `output_dir` that already existed, with a mode mimi never chose, from turning the hook into somebody else's errand boy.

**And none of that can make a shared directory safe, so `on_complete` refuses one.** Every check above is about the *shape* of what a sidecar names, and shape is exactly what somebody who can write into `output_dir` gets right for free: a planted `<stem>.json` marked pending beside a planted `<stem>.m4a` is a well-formed pair, and the file the command opens is resolved after mimi stopped looking at it. So `hook::claim_private` is called in `main` before the thread is spawned - `output_dir` must be owned by the daemon user, carry no group or other write bit, and hand nothing out through an extended ACL, or `on_complete` is a startup failure rather than a hook. It **creates** the directory at `RECORDINGS_DIR_MODE` first, and that is what makes the rest of it mean anything: a directory that is merely absent is one another local user can create in the window before the first meeting, and `session::start_session`'s recursive create accepts a directory that already exists rather than making its own. Creating it here leaves two cases and no third - either mimi made it, or it was already there and is judged. The ACL is checked because the mode bits do not show one: `chmod +a "everyone allow write"` leaves `mode() & 0o022 == 0` and still lets anybody plant a pair, so `macos::acl_grants_write` walks the extended ACL and refuses any *allow* entry carrying `add_file`, `add_subdirectory`, `delete_child`, `writesecurity` or `chown`. Deny entries pass, which is what keeps the `group:everyone deny delete` that every macOS home directory carries from being read as an exposure. It is a gate on the hook alone, not on recording: mimi's own files are 0600 either way, and the hook is the one thing that hands whatever is in that directory to a command. What it accepts it **answers with**, canonicalized, and `main` runs both the hook thread and the session off that answer rather than off the configured path: every check here follows the links on the way to the directory, so judging through a link and then following it a second time judges one directory and delivers from another. A configured `output_dir` under a directory somebody else can write is a link they can repoint between the two, and pointing it at a private directory of the daemon's own long enough to pass is free. Resolving once removes the second lookup, and with it that window.

The resolved path is then walked to the root, because judging the leaf alone judges a name somebody else can move out from under it. Replacing `output_dir` with a directory of one's own takes no access to `output_dir` at all - it takes write access to whatever holds it, and a rename. So `stable` requires every ancestor to be owned by the daemon user or by root and closed to everyone else, and `private` stays the stricter check for the leaf: the leaf is where a pair is planted, so a mode others can write is fatal there even under a sticky bit, while an ancestor that is sticky is safe however open it is - sticky is exactly the rule that only the owner of an entry may rename it, and every entry on this chain is one this walk already proved is the daemon's or root's. Root is trusted because a root that plants recordings has no need of this hook. The ACL check applies to the ancestors too and for the same reason it applies to the leaf: `chmod +a "everyone allow delete_child"` leaves `mode() & 0o022 == 0` and still hands out the rename. The gate is a startup judgement, not a lock held over the run - a directory whose mode changes afterwards is beyond what any check in this process can promise.

**The child inherits stdout and stderr; it is never piped.** A pipe would have to be drained by the same thread that is enforcing the timeout, and a child that fills the pipe buffer while that thread is sleeping between `try_wait` polls is a deadlock. Inheriting the daemon's streams keeps the thread free of reading, and under launchd the command's stderr lands in the same log as mimi's own events while its stdout goes to `mimi.log`, which is otherwise empty.

**The child is its own process group and is killed as one.** `Command::process_group(0)` makes it the group leader, and on the timeout - or on shutdown - `macos::kill_process_group` sends `SIGKILL` to the group, then the child is reaped. Killing the `sh` alone would leave whatever it spawned running, so the test that covers the timeout runs `sleep 31337 & sleep 31337` and asserts through `pgrep` that neither process is left behind. The wrapper lives in `src/macos/mod.rs` next to `user_id()` so `src/hook.rs` stays free of `unsafe`.

**Shutdown drops the queue, not the work.** `ShellRunner` watches the same `Shutdown` flag inside its poll loop, so the join in `main` is bounded by one 200 ms tick rather than by `on_complete_timeout_seconds`. Nothing is flushed on the way out: every job that was not marked done is still `pending` on disk, and the next start's scan finds it.

## The meeting window is a second microphone holder

mimi is also a browser for meetings. The bundle declares the `http` and `https` schemes, so a link router can send meeting links to it, and macOS hands such a link to the daemon that is already running. Measured with the launchd-started preview: `open -a "Mimi Preview" <link>` reaches the running process as tao's `Event::Opened`, and no second copy starts. The link opens in a `wry` window on WebKit, and the page's script takes one audio track per remote participant.

The window does not replace the recording, it starts it. `window` sends `WindowOpened` and `WindowClosed` into the same channel the poller writes to, and `Decider` counts the open window as one more holder: it starts a session, keeps it while a native meeting application comes and goes, and closing it ends the session through the same grace period. The allow-list cannot do this job. Measured in a live Meet call: the process that holds the microphone for a WebKit window is `com.apple.WebKit.GPU`, which is the name Safari's own meetings carry too, so no prefix tells mimi's window from Safari.

The session runs while the window is open, not while the page says a call is on. The stereo recording is the safety net for the participant tracks, and a safety net that waits for a signal from the injected script fails together with it.

Closing the window does not end the page, so `Meeting` ends it. Measured on the first day of use: a window closed at 10:02 left its page process running, and 4 h 40 min later that page still held the camera. Reproduced apart from mimi, with a `wry` web view on a page that captures through WebKit's mock devices: after the view and its window were dropped the page went on answering with both tracks live for as long as the process ran, and the view object was still on the heap. wry's drop removes the message handler and takes the view out of its superview, and the page ends only when WebKit deallocates the view, which a drop cannot promise. What held the view was not established. So `Drop for Meeting` calls `macos::page::end`, which sends the view `_close`: in the same reproduction the page's last request is the one before the drop and its process is gone 12 s later, while the view object is still held. It sits in `Drop` because a second link replaces the meeting without passing through `close`. `_close` is not public API, so `end` asks the class first and answers `Unsupported` rather than raising, and the window logs that the page can outlive it. A navigation to `about:blank` issued right before the drop was tried first and never lands.

`session::run` has its own thread and the main thread runs the event loop, because AppKit accepts nothing else. That split is also what keeps the window alive on a first run. Measured: with the microphone prompt unanswered the session thread sits inside `AudioDeviceCreateIOProcIDWithBlock` for as long as the prompt is on screen. On the main thread that wait would freeze the window the user needs to answer the page's own prompts. The session thread owns a `Remote`, and dropping it - at the end of the run loop or in a panic - ends the event loop, so the process never outlives its session loop as a window with nothing behind it.

A provider is a trait, `provider::Provider`: the links it claims, the user agent it needs, the script for its pages. Adding a service is one implementation and one entry in `providers()`. A link no provider claims is logged and dropped. It is not passed on to the default browser, because the user's link router may be what sent it here, and passing it on is a loop.

The rest of the window's shape is measured or forced, not chosen:

- The user agent is Safari's, with the version of the installed Safari. Google's sign-in works in the window with it (measured), and Meet serves the client whose audio the script was written against.
- The site store has a fixed identifier, so a sign-in survives restarts. WebKit keeps the store per bundle, so the preview has its own sign-in.
- The script goes into every frame, and so does the message handler. `window::from_provider` therefore accepts a message only from a frame whose address the provider claims: an advertising frame inside the page can post, and its posts are dropped.
- tao installs no menu, and without an Edit menu Cmd-C and Cmd-V never reach a sign-in form. `macos::menu` installs one. It has no Quit item: terminating the application would end the daemon in the middle of a session.
- The application is an accessory while no window is open and a regular application while one is, so the meeting has a Dock icon and the idle daemon does not.

## The preview channel

`cargo build --features preview` builds the same daemon as another application. `identity::NAME` and `identity::IDENTIFIER` change, and everything that has to be unique on a machine follows from those two: the instance lock, `~/.config/mimi-preview/config.toml`, the log files, the aggregate device's name and UID, the launchd label and the bundle identifier. `scripts/preview.fish --install` assembles `Mimi Preview.app` through `scripts/bundle.sh --preview`, signs it ad hoc, copies it to `/Applications` and loads its agent. The released `Mimi.app` is not touched and keeps running.

Two things follow from running both. The preview needs a configuration of its own: with the defaults its `meeting_bundle_prefixes` are the release daemon's, and one native meeting is recorded twice. And the ad hoc signature changes with every build, so macOS asks for the microphone, the audio capture and the camera again after each install.

## Participant tracks are laid on the session's timeline, not the page's

A meeting page posts each remote participant's audio as `pcm` blocks whose `pos` counts frames at 48 kHz from the page's own `epoch`. `tracks` turns that into frames from the session's `started_at` by one shift, `(epoch - started_at) * 48`, recomputed whenever either changes. A page that reloads mid-meeting announces a new epoch and its new positions land on the same session scale instead of restarting at zero, which would otherwise be dropped as overlap.

The page sends no silence. A gap between blocks of one track is filled with zeros up to twelve hours; a block further out than that is refused rather than honoured, because a bogus `pos` would otherwise encode silence without bound. The limit is the length of the longest session, not of a pause: a refused block leaves the end of its track where it was, so every later block of that participant is refused too, and with a limit of one hour somebody who spoke at the start of a long meeting and again at its end lost the end. A block that reaches back over what a track has already written keeps only its new frames.

`begin` runs for every session, the ones a native application started included, so the `<stem>.tracks` folder is created on the first accepted block and never in `begin`: a session that received no participant audio leaves no folder and lists nobody. Each track is claimed with `create_new` at `RECORDING_MODE` before `ExtAudioFile` opens it with `EraseFile`, which keeps that mode. Tracks are written as ADTS for the same reason the recording is - a crash leaves a file that plays - and remuxed to m4a in `finish`; a track whose file did not close is left out, and one whose remux failed is listed as the `.aac` it stayed.

A track's file is mono at 48 kHz in both the client and the file format, set once at creation, so none of the generation and resampling machinery of the recording applies. The sidecar lists participants beside the recording, never in place of it: `file` and every rule of the completion hook are untouched, and the hook command is not handed the tracks.

## The agent runs the executable inside the bundle

`service::install` writes the plist with the running executable's path **after `fs::canonicalize`**. The cask links `/opt/homebrew/bin/mimi` to the binary inside `Mimi.app`, and `mimi install` typed at a shell arrives through that link; without the resolution the plist ran the link, and macOS derives what a process is from the path it was executed by - `NSRunningApplication` for the daemon was nil, Control Center and Privacy & Security showed a generic icon beside "mimi", and the microphone grant was keyed to the link's path rather than to the bundle that the whole app-bundle design exists to make durable. Measured on 26.6.2 before the fix; the same daemon started from the bundle path is the app.

`install` over a loaded agent used to race launchd: `bootout` returns before the service is gone, and a `bootstrap` issued right behind it is refused with `Bootstrap failed: 5: Input/output error`, leaving nothing loaded. `wait_unloaded` polls `launchctl print` on the service until launchd no longer knows it (capped at 5 s) before the bootstrap.

## Upgrades are mimi's own business

The cask never loads or unloads the agent. `mimi install` writes the plist once, with `KeepAlive` as `PathState` on the bundle's own binary rather than `true`: launchd keeps the daemon alive only while `/Applications/Mimi.app/Contents/MacOS/mimi` exists, which is what makes `brew uninstall` end in silence instead of a respawn loop over a missing file. `executable::watch` (a thread started in `main`, polling every 2 s) compares the device and inode of that path with what it found at startup; a swap or a removal - what Homebrew does on upgrade and uninstall - raises `Shutdown::retire`, and the run loop ends as soon as no session is open, so a recording in progress is finished rather than cut. launchd then starts whatever binary is at the path, which after an upgrade is the new version.

Why not the cask: an `uninstall launchctl:` stanza runs on every upgrade too, which is how 0.1.1 lost its daemon on each `brew upgrade` (#6 answered that with a `postflight` calling `mimi install`, now deprecated by Homebrew 6). `postflight_steps`, the replacement, runs in a sandbox that substitutes `HOME` and refuses launchd: measured on brew 6.0.22 twice - once with the fake home, once with the real home declared writable and `HOME` restored through `env:` - `launchctl bootstrap` answers `Bootstrap failed: 5` and the failed step rolls the whole install back. No cask in Homebrew/homebrew-cask loads a launch agent from steps; the ones that ship daemons let a `.pkg` or the app itself do it.

## Code style

- No comments. A comment is justified only when the *why* cannot be recovered from the code - a
hidden invariant, a workaround, surprising platform behaviour. This file carries the reasoning.
- `///` on an item another module calls, and only when the name does not already say it. It starts
with the item's name and is one sentence. No `# Examples` sections.
- `for` loops with mutable accumulators over iterator combinator chains.
- `let ... else` to exit early, keeping the happy path unindented. `if let` only when the branch is
short and there is no else.
- Shadow variables through transformations; no `raw_`, `parsed_`, `trimmed_` prefixes.
- Newtypes over meaningful strings (`BundleId`, `BundlePrefix`, device UIDs), enums over `bool`
parameters.
- Match all variants explicitly - no `_ =>` arms, no `matches!` - and destructure structs and tuples
explicitly, so adding a variant or a field is a compiler error.
- Tests live inline in a `#[cfg(test)] mod tests` block at the bottom of the file they cover.
- No `#[allow(dead_code)]`, blanket or otherwise. Dead code means a module was written and never
wired up; if an item has no caller yet, the work that created it is not finished.

## Testing

The unsafe Core Audio surface cannot be unit tested. The answer is not "no tests" but pushing the decisions out of the unsafe code into pure functions that can be: buffer-layout interpretation, event diffing, allow-list matching, silence detection, rebuild decisions, recovery decisions, file naming, plist rendering. The unsafe blocks stay thin and are covered by running the daemon against a real meeting.

`session::run` is driven in tests with a fake `ActivitySource`, a fake `Capture` and a fake `Sink`. No test creates a real tap.

`hook::run` is driven the same way, with one addition: it takes its clock as an `impl Fn() -> Instant` and its work as a `Runner`, so a test advances a fake clock instead of sleeping a real backoff. What has no pure core is tested against the real thing - `ShellRunner` runs actual sub-second `/bin/sh` commands and proves the group kill through `pgrep`, and the `sink`, `recover` and `remux` tests encode their fixtures through `writer::spawn` because `remux::to_m4a` only succeeds on audio Core Audio can read. The seam between the sink that writes a sidecar and the hook that reads it is covered end to end rather than from both sides separately, so the two cannot drift.

Crash states are built by hand in a temporary directory and handed to `recover`. No test sleeps to prove an order: a test that needs "A did not wait for B" blocks B on a channel the test holds.

The speech library is tested on byte slices, with encodings asserted against golden bytes because a round trip cannot catch an encoder and a decoder that are wrong the same way. The worker's loop is tested over any reader and writer, with a scripted engine for the order of its calls. The integration tests are two, both in `crates/speech-worker/tests`, because Cargo gives the path of a built executable only to an integration test of its own package. `process.rs` covers what the loop cannot reach, exit codes and a closed stdout; it does no pipe I/O on the thread that enforces the deadline and kills and reaps the child on every path. `host.rs` drives the real worker through the real supervisor, so the two halves cannot drift. The rest of `speech-host` is tested on values and against `/bin/sh` fakes with an injected clock, and what the supervisor sends is checked by decoding a fake's stdin with `Records`. The recorder's session tests use a fake `Transcripts` and start no process.

Before calling anything done: `mise run check` (fmt, clippy `-D warnings`, tests) is green, the unsafe grep above passes, and every module file is declared with `mod <name>;` in its parent - an undeclared module is not compiled, and neither are its tests.
