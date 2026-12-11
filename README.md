<img src="assets/icon.svg" width="96" align="right" alt="">

# mimi

A macOS daemon that records meetings without being asked.

mimi watches which processes hold the microphone. When one of the configured meeting applications takes it, mimi records two tracks - your microphone and the audio the other participants produce (captured with a Core Audio process tap) - and writes them into a local folder as one stereo file: **left channel is you, right channel is everyone else**. When the meeting application releases the microphone, mimi closes the file.

It never opens the microphone speculatively. Nothing is recorded until a process whose bundle id matches the allow-list is already holding the input.

## The name

**mimi** is 耳, Japanese for "ears".

It is the companion of [nikki](https://github.com/pkarpovich/nikki) - 日記, "diary" - the daemon that records what was on screen and what was being done. nikki watches, mimi listens.

## What it records

- One ADTS AAC file per session, stereo, at a fixed sample rate (24000 Hz by default).
- Left channel: your microphone. Right channel: the system audio mixdown of the other participants.
- One JSON sidecar per session, carrying what the recording was.
- For a meeting opened in mimi's own window: one mono file per remote participant, in a
`<recording>.tracks` folder beside the recording, listed in the sidecar as `participants`.

The container is deliberate. ADTS frames are self-synchronising and carry no index, so a file left behind by a crash or a `kill -9` is still playable up to the point it stopped. That guarantee only holds because recording writes directly into `output_dir` - never into a temporary directory that a later move would depend on.

## When it triggers

A session **starts** when a process whose bundle id starts with one of `meeting_bundle_prefixes` takes the microphone, and **ends** when no such process holds it any more, after `stop_grace_seconds` have passed. The grace period is what keeps a meeting application that briefly drops and re-takes the input from splitting one meeting into two files.

Matching is by prefix because meeting applications hold the microphone from a helper process, not from the main one: Google Meet in Dia holds it as `company.thebrowser.browser.helper`, Teams appears as five processes and Slack as three. mimi excludes its own process, so it never reacts to its own microphone use.

Two other behaviours follow from how the daemon is meant to be run:

- Started **mid-meeting**, mimi sees a process already holding the input and starts recording. It
does not wait for the next take.
- If a meeting application **crashes**, its process disappears while holding the input and the
session ends normally instead of hanging.

A device change - AirPods dying and AirPods Max taking over, or AirPods switching into headset mode and changing sample rate - rebuilds the capture **without closing the file**. The recording continues into the same artifact; the gap is the hardware settling time.

## The meeting window

A system mixdown cannot tell the remote participants apart. A meeting page can: it receives each of them as a separate stream. So mimi is also a small browser for meetings. Its bundle declares the `http` and `https` schemes, and a link that macOS hands to it opens in a window of its own when a provider claims the link. Google Meet is the only provider so far.

```sh
open -a Mimi https://meet.google.com/abc-defg-hij
```

To make this the normal path, point a link router at mimi for the meeting addresses you use. A link no provider claims is logged and dropped.

The open window starts a session the same way a meeting application does, and closing it ends the session after `stop_grace_seconds`. The stereo recording is written as always. While the call runs, the page's script also sends the audio of every remote participant to mimi, and each one becomes a mono AAC file in `<recording>.tracks/`. The sidecar lists them with the name the meeting showed, the file, and `offset_ms` from the start of the recording. A session that received no participant audio leaves no folder.

The window keeps its own site data, so you sign in to your account once, inside the window. The session lasts as long as the window is open: close the window when the meeting is over.

## Where the files land

Everything goes into `output_dir` (default `~/Recordings/mimi`). For a session that started at 2026-08-30 14:32:05 local time in Dia:

| file | when |
|---|---|
| `2026-08-30T14-32-05-thebrowser.json.partial` | the start record: written when the session starts, removed once the recording is complete |
| `2026-08-30T14-32-05-thebrowser.aac.partial` | the audio while recording; it stays until the sidecar is written |
| `2026-08-30T14-32-05-thebrowser.m4a.partial` | the remux in progress |
| `2026-08-30T14-32-05-thebrowser.m4a` | the completed recording |
| `2026-08-30T14-32-05-thebrowser.aac` | only when the remux fails: the ADTS file is kept as the recording instead of the `.m4a` |
| `2026-08-30T14-32-05-thebrowser.json.staged` | the sidecar before it gets its name |
| `2026-08-30T14-32-05-thebrowser.json` | the sidecar; its appearance is what makes the recording complete |
| `2026-08-30T14-32-05-thebrowser.live.jsonl` | only with `live_transcript`: the transcript, growing while the meeting runs; it stays beside the recording |

The label comes from the allow-list prefix that matched: lowercased, trailing dot removed, reduced to its last dotted component. `company.thebrowser.` becomes `thebrowser`, `us.zoom.` becomes `zoom`, `com.google.Chrome` becomes `chrome`. A name that is already taken gets a numeric suffix rather than overwriting anything: the start record and the in-progress file are created at the moment the name is chosen, so a second recorder walking the same names in the same second is handed the next suffix rather than the file this one is about to write.

`output_dir` is created `0700` when it does not exist, and recordings and sidecars are created `0600` - a meeting stays readable by the user who recorded it and nobody else. A directory that already exists keeps the mode it was given.

The sidecar:

```json
{
  "file": "2026-08-30T14-32-05-thebrowser.m4a",
  "started_at": "2026-08-30T14:32:05+02:00",
  "ended_at": "2026-08-30T15:04:11+02:00",
  "duration_seconds": 1926,
  "bundle_id": "company.thebrowser.browser.helper",
  "label": "thebrowser",
  "sample_rate": 24000,
  "channels": 2,
  "device_changes": 1,
  "failed_device_changes": 0,
  "silent": false,
  "write_failed": false,
  "on_complete": {"state": "pending"}
}
```

`file` names the audio the sidecar describes, `label` is the allow-list label the name was built from, and `on_complete` is the completion hook's delivery state - present only when a hook was configured while the recording completed.

`device_changes` counts the rebuilds that succeeded, `failed_device_changes` the ones that exhausted their retries - a recording whose capture never came back says so, once per outage rather than once per retry. `silent` is the verdict of the silence check, and it means the recording holds no audio at all: every sample of every capture it was built from was an exact zero. The check watches each capture whole rather than only its opening, because devices routinely take seconds to start delivering - a meeting joined a moment after the microphone was grabbed opens on zeros and is a perfectly good recording - and one capture that heard audio is what the session reports, whatever a rebuild before or after it found. Three seconds is the minimum a capture has to have been seen before all-zero counts as silence; below that the verdict is undecided and `silent` is false. The check exists because a capture that turns into digital silence is otherwise invisible: callbacks keep firing, counters stay healthy, and the file is empty. `write_failed` says the writer gave up before the session ended - the file holds everything up to that point and nothing after it.

Two fields appear only when they have something to say. `dropped_blocks` counts the blocks of audio lost because the writer fell behind the capture; a session that lost none has no such field. `recovered` is `true` on a recording that a later start completed for a daemon that died.

## Recovery

A daemon that dies in the middle of a session, or in the middle of completing one, leaves a start record behind. At the next start mimi finds every start record no running recorder holds and completes its session from what is on disk: the audio is remuxed, the sidecar is written, and what is left over is removed. A session that recorded nothing is only cleaned up. A combination of files mimi does not produce is left as it is and named in the log.

Recovery cannot restore what only the dead process knew:

- `ended_at` is the last time the audio file was modified, not the exact end of the meeting.
- `device_changes` and `failed_device_changes` are 0, `silent` is false and `dropped_blocks` is absent, whatever really happened.
- `write_failed` is `true`, because nobody saw the file close.

A recovered recording is handed to the completion hook only when a hook was configured both when the session started and when it is recovered.

An `*.aac.partial` without a start record is left alone, and the log names it at every start: nothing proves that no recorder is writing it. Such a file comes from an older version, from a volume without file locks, or from a crash in the instant the name was being claimed. Removing it is your decision. On a volume without file locks (some network shares) sessions are recorded as usual, but they cannot be recovered after a crash, and the log says so. The first session after a daemon start leaves an empty `.json.partial` behind. mimi never removes it: removing it is your decision.

A stopping daemon completes the sessions that have already ended, and the one interrupted session recovery is working on, before it exits. Recovery starts no further session after the stop. Whatever a kill cuts short is completed at the next start.

## Configuration

`~/.config/mimi/config.toml`, read once at startup. A missing file is not an error - the defaults apply. A malformed file, an unknown key or an out-of-range value is a startup error, and the daemon exits rather than recording with a silently wrong allow-list.

| key | type | default | meaning |
|---|---|---|---|
| `output_dir` | string | `~/Recordings/mimi` | where recordings are written, including while in progress. `~`, `~/x` and relative values resolve against `$HOME` |
| `meeting_bundle_prefixes` | array of strings | `company.thebrowser.`, `us.zoom.`, `com.microsoft.teams2`, `com.tinyspeck.slackmacgap`, `com.google.Chrome` | a process matches when its bundle id starts with any entry |
| `sample_rate` | integer | `24000` | the fixed rate of the written file; one of the twelve rates AAC carries - 8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000 |
| `bit_rate` | integer | `96000` | AAC bit rate in bits per second, between 8000 and 320000 |
| `stop_grace_seconds` | integer | `15` | how long the microphone must stay released before a session closes |
| `poll_interval_ms` | integer | `1000` | how often the microphone holders are sampled |
| `on_complete` | string | unset | a shell command run once for every recording that completes while it is configured; absent means no hook, blank is a startup error |
| `on_complete_timeout_seconds` | integer | `120` | how long one run of that command may take before its process group is killed |
| `live_transcript` | boolean | `false` | write `<stem>.live.jsonl` while recording; needs the speech model, which mimi does not download (see Live transcript) |

Print the effective configuration and exit:

```sh
mimi --check-config
```

It exits non-zero and names the reason when the file cannot be used.

## Completion hook

With `on_complete` set, every recording that completes is handed to that command until one run of it exits 0. mimi knows nothing about what the command does - uploading, transcribing, enqueuing - it only guarantees the hand-over.

```toml
on_complete = "/usr/local/bin/publish-recording"
on_complete_timeout_seconds = 120
```

The contract:

- The command runs as `/bin/sh -c <on_complete>`, with `output_dir` as the working directory and in its own process group. stdin is `/dev/null`; stdout and stderr are the daemon's own, so under the LaunchAgent the command's stderr lands in `~/Library/Logs/mimi.err.log` next to mimi's own events, and its stdout in `~/Library/Logs/mimi.log`.
- It gets the daemon's environment plus `MIMI_RECORDING`, the absolute path of the completed audio (the `.m4a`, or the `.aac` when the remux failed and the ADTS file was kept), and `MIMI_SIDECAR`, the absolute path of its sidecar. Everything else about the recording is in that sidecar.
- **Exit 0 means delivered.** The sidecar is marked done and the command is never run again for that recording. Any other exit, a signal, a failure to start, or outliving `on_complete_timeout_seconds` means the recording is still owed and is retried; on the timeout the whole process group is killed, so a command that spawned children does not leave them behind.
- Retries back off: 60 seconds after the first failure, doubling, capped at 30 minutes. One run at a time, in order of completion. A hook that keeps failing never delays a recording - completion hands the sidecar over and the run loop goes straight back to watching the microphone, and a recording waiting out its backoff does not hold up the ones behind it.
- **`output_dir` has to be yours alone.** With a hook configured, mimi creates it at 0700 at startup rather than at the first meeting, and then checks it: if it was already there and is owned by another user, is writable by group or other, or hands write access to anybody through an extended ACL, `on_complete` is refused at startup and mimi exits non-zero. Every directory on the way to it is checked too, and has to be owned by you or by root and closed to everyone else - a directory somebody else can rename away is one they can put their own in place of, which needs no write access to the directory mimi judged. A shared parent that is sticky (`/tmp`, `/Users/Shared`) passes: sticky is what stops anybody but the owner from renaming what is inside it. The directory it accepts is the one it then records into and delivers from, symlinks resolved once at startup, so a link on the way to it cannot be repointed after the check. The hook hands over whatever pending sidecars name, and in a directory somebody else can write that is no longer only what mimi recorded.
- **A stopping daemon does not wait for the command.** Ctrl-C, `launchctl` stop or an upgrade kills the in-flight run's process group the same way the timeout does, and nothing is flushed on the way out: the recording stays `pending` and the next start hands it over again.

Delivery state lives in the sidecar and nowhere else. A recording that recovery completes is handed over only when a hook was configured both when its session started and when it was recovered, otherwise its sidecar carries no `on_complete` field (see Recovery). A recording that completes under a configured hook carries `"on_complete": {"state": "pending"}` from the moment its sidecar is written, and `{"state": "done", "at": "2026-08-30T15:04:19+02:00"}` after the run that exited 0. At every start mimi scans `output_dir` for sidecars still `pending` and queues them oldest first, so a recording survives a hook that never succeeded, a daemon that was stopped, and a reboot.

Two consequences worth knowing:

- **The command must be idempotent.** A run that exited 0 in the window between the child's exit and the sidecar rewrite - a `kill -9` landing exactly there - is run again at the next start.
- **Nothing is published retroactively.** Sidecars written before the hook was configured carry no `on_complete` field and are never touched, so turning the hook on does not replay the archive. With `on_complete` unset no `on_complete` field is written at all - though every sidecar carries `file` and `label` either way.

Under launchd the environment is minimal - `PATH` is `/usr/bin:/bin:/usr/sbin:/sbin` - so a command that needs anything else has to name it by absolute path or set it up itself.

## Live transcript

With `live_transcript = true`, mimi hands a copy of the audio it has just written to a worker process, `mimi-speech`, and writes the phrases that come back to `<stem>.live.jsonl`, a file that grows while the meeting runs. The worker recognizes speech with the GigaAM-v4 model, run through ONNX Runtime on the CPU. On the synthetic test clip it writes both the Russian and the English speech. Each channel is recognized on its own.

`Mimi.app` carries the worker. In a development build `cargo build` puts it beside `mimi` in `target/` (`cargo run` alone does not promise it). mimi looks for the worker once at startup. With the switch on and no worker there, it logs one warning and records as if the switch were off.

### The model

The model is not in the app and mimi never downloads it. Without it the recording is made as usual, and the transcript file holds only its `start` line and an `end` line that says `incomplete` with `no model`. Build the model once, from a checkout of this repository.

```sh
./scripts/speech-model.fish
```

The script needs `fish`, `uv`, `git`, `say`, `afconvert` and the system voices Milena and Samantha, which speak its test clip. It downloads the GigaAM sources at a pinned commit, the Python packages that export them (PyTorch among them) and the model checkpoint, whose SHA-256 it checks. The result, a little under 1 GB, goes to `~/Library/Application Support/mimi/models/gigaam-v4`. Every build of mimi uses that one place. The script refuses to run when the directory exists, so remove it to build the model again. A model that is installed while the daemon runs is used by the next session.

### What it costs

While a meeting runs, the worker takes about 1.1 GB of memory and under half of one CPU core, at low priority (`nice` 10). Measured on an M1 Max with two channels in real time: 0.42 of a core and a peak footprint of 1.10 GB. The model loads in about 3 s at the start of a session, and the audio of those seconds is not lost.

Words reach the file in pieces. The model takes the audio 640 ms at a time, and the worker holds the last word until it knows the word is over. On the test clip a word was held 0.64 s in the median and 1.28 s at the 95th percentile after the model produced it. This is a measurement, not a limit, and it is not the delay from the microphone to the file, which has not been measured.

The audio never leaves the machine. The model runs locally and the telemetry of ONNX Runtime is turned off. Only the build script uses the network.

### The file

The transcript never costs the recording anything: a worker that crashes, hangs or falls behind costs that meeting's transcript, or a stretch of it, and the audio is written as usual. A dead worker is not restarted within a session.

The file is mode `0600`, one JSON object per line, each line flushed as it is written so a reader can follow it. `kind` says what a line is:

```json
{"kind":"start","started_at":"2026-08-30T14:32:05+02:00","lanes":["microphone","system"]}
{"kind":"ready","engine":"gigaam-v4","rate":24000}
{"kind":"phrase","lane":"microphone","id":0,"start_ms":240,"end_ms":560,"text":" Добрый"}
{"kind":"phrase","lane":"system","id":1,"start_ms":400,"end_ms":720,"text":" Привет,"}
{"kind":"phrase","lane":"microphone","id":2,"start_ms":720,"end_ms":1320,"text":" день,"}
{"kind":"gap","start_ms":61000,"end_ms":61480}
{"kind":"end","outcome":"complete"}
```

| `kind` | fields | meaning |
|---|---|---|
| `start` | `started_at`, `lanes` | the first line, written when the file is created, before the worker exists; `started_at` is the session's |
| `ready` | `engine`, `rate` | the worker answered; `rate` is the rate of the audio it is given, which is what capture delivered first and can differ from the file's `sample_rate`; the times agree with the recording either way |
| `phrase` | `lane`, `id`, `start_ms`, `end_ms`, `text` | a piece of the text heard on `microphone` (you) or `system` (everyone else), one word or several; `id` only ever grows |
| `gap` | `start_ms`, `end_ms` | a stretch of the recording the worker was never given because it fell behind; the audio file holds it, the transcript does not. Audio between two gaps that lasts less than about 330 ms is not transcribed either |
| `end` | `outcome`, `reason` | the last line: `complete`, or `incomplete` with a reason |

Times are milliseconds from the first frame of the recording. A `text` that starts a word starts with a space, and one that continues the word before it does not. Write the texts of one lane one after another, with nothing between them, to get its transcript.

The worker holds up to 10 s of audio that it has not recognized yet. A worker that is slower than the meeting shows it as a transcript that runs that late, and then as `gap` lines.

`complete` means the worker answered for everything it was sent, up to the end of a file that was written and closed without an error, and then exited cleanly. `gap` lines can precede it. Anything else is `incomplete`:

| `reason` | what happened |
|---|---|
| `no audio` | the recording holds no audio |
| `audio lost` | the recording holds audio, but none of it reached the worker |
| `unsupported rate` | the capture delivered a rate the worker cannot be given: not a whole number, or outside 8000 to 192000 Hz |
| `recording failed` | the recording itself could not be written or closed |
| `worker not started` | `mimi-speech` could not be run |
| `no model` | the model directory is missing or incomplete, or the model does not load; the log of mimi names the cause |
| `worker exited` | the worker ended, or stopped taking audio, before the transcript was complete |
| `worker stalled` | one write of audio to the worker did not finish within 10 seconds |
| `worker broke the protocol` | the worker sent something that does not agree with what it was given, or left too many gaps unanswered |
| `not ready in time` | no `ready` within 30 seconds of the first audio |
| `not finished in time` | the worker had not exited 10 seconds after the end of the recording |
| `shutdown` | the daemon was stopping, and the worker had not finished within 2 seconds |
| `superseded` | the next session started while this worker was still finishing |
| `transcript too large` | the file reached 64 MiB; only the `end` line is written past it |
| `transcript not writable` | a line could not be written, so the `end` line may be missing too |

A finished file whose last line is not `end` was cut short: the daemon died or exited before it could write the line, or the disk refused it. A Ctrl-C in a terminal reaches the worker as well as mimi, so the transcript of a recording that is open at that moment ends as `worker exited`.

Some sessions get no file at all, and the log says why: the file cannot be created (the name is already taken, for one), or the workers of the two sessions before are both still there.

The transcript is not part of the recording. The sidecar does not name it, recovery does not touch it, `on_complete` is not handed it, nothing fsyncs it, and mimi never removes it.

## Install

mimi needs macOS 14.2 or newer: that is where the Core Audio process-tap API (`CATapDescription`, `AudioHardwareCreateProcessTap`) arrives. On anything older every session fails to create the tap.

The binary needs a stable code signature so that TCC keeps recognising it across rebuilds:

```sh
security find-identity -v -p codesigning
./scripts/build-signed.sh "Developer ID Application: Your Name (TEAMID)"
```

The script signs with the hardened runtime, which denies the microphone outright unless the binary carries `com.apple.security.device.audio-input` - `mimi.entitlements` is what grants it, and the script prints the entitlements back after signing so you can see it took.

A release goes one step further: the workflow notarizes the signed bundle with Apple and staples the ticket to it, so Gatekeeper answers `accepted` for the app the cask installs - `spctl --assess --type exec /Applications/Mimi.app` shows `source=Notarized Developer ID`. A bundle from `build-signed.sh` is signed but not notarized, which launchd does not mind (it starts the binary directly) and Finder does (it refuses to open the app). The release fails rather than ships if the verdict is anything else.

For distribution there is `scripts/bundle.sh <binary> <out-dir> [identity]`, which assembles `Mimi.app` around the same binary and the `mimi-speech` that stands beside it, gives it the icon and `LSUIElement`, signs the worker with no entitlements and then the bundle with the same entitlements as above. The bundle exists for one reason: TCC identifies a bundle by its identifier at a path that does not move, and a loose binary by its absolute path - which any package manager changes on every version, taking the microphone grant with it. The icon comes from `assets/AppIcon.icns`, which is committed; `scripts/icon.sh` regenerates it from `assets/icon.svg` through a headless browser and `iconutil`, and only needs running when the artwork changes.

The bundle-only keys (`CFBundleExecutable`, `CFBundlePackageType`, `LSUIElement`, `CFBundleIconFile`) are deliberately absent from `Info.plist.template` and added by `bundle.sh`, because `build.rs` embeds that template into the bare binary and declaring a loose daemon an `APPL` bundle makes macOS treat it as a UI application.

Then install the LaunchAgent, which points at the executable you run `install` from, symlinks resolved - `mimi install` through the `mimi` on PATH still records `/Applications/Mimi.app/Contents/MacOS/mimi`:

```sh
./target/release/mimi install
```

That writes `~/Library/LaunchAgents/dev.pkarpovich.mimi.plist` with `RunAtLoad` and `KeepAlive`, and loads it with `launchctl bootstrap gui/<uid>`. Re-installing over a loaded agent replaces it: the old one is booted out, `install` waits for launchd to let go of it, then bootstraps the new one. The resolved path matters beyond tidiness: macOS derives what a process *is* from the path it was executed by, so a daemon started through the symlink is a bare binary to the system - a generic icon next to "mimi" in Control Center and in Privacy & Security, and a microphone grant tied to that path rather than to the bundle. Started from inside `Mimi.app` it is the app.

Installed from the cask, `mimi install` is run once by hand after the first install; the cask itself never touches launchd. Upgrades need nothing: `brew upgrade` swaps the bundle, the running daemon notices within two seconds that its executable is no longer the file it started from, finishes any recording in progress, and exits - and launchd, which keeps the agent alive only while the bundle's own binary exists (`KeepAlive` with `PathState`), starts the new version. `brew uninstall` removes the bundle and the daemon retires the same way, with nothing left for launchd to restart; `brew uninstall --zap` also removes the agent plist, or run `mimi uninstall` first. None of these removes a speech model you built: delete `~/Library/Application Support/mimi/models/gigaam-v4` yourself. The alternative, a cask that unloads and reloads the agent, is closed on both sides: an `uninstall launchctl:` stanza runs on every upgrade and takes the daemon down, and Homebrew 6 runs `postflight_steps` in a sandbox that cannot talk to launchd (measured: `launchctl bootstrap` is refused with `Bootstrap failed: 5` even with the real home directory declared writable).

```sh
mimi uninstall
```

unloads the agent and removes the plist. Recordings and logs are left alone.

You can also run it in the foreground - `mimi run`, or just `mimi` - and stop it with Ctrl-C. SIGINT and SIGTERM close any recording in progress through the normal session-end path, so the file is renamed and its sidecar is written.

Only one mimi runs at a time. A second one exits immediately with `another instance is already running`, holding an advisory lock on `~/Library/Application Support/mimi/instance.lock` for the life of the process. Without that refusal the second daemon looks alive but records nothing: its aggregate device carries the same UID as the first one's, Core Audio refuses to create it, and the failure repeats once per poll while the first daemon keeps writing files - so everything appears to work while the instance you actually installed is dead. The lock lives on the open file, so a `kill -9` releases it too.

## Permissions

mimi carries `NSMicrophoneUsageDescription` and `NSAudioCaptureUsageDescription` in an `__info_plist` section embedded in the binary itself, so it needs no app bundle. It needs:

- **Microphone** access, to record your side of the meeting.
- **Audio capture** for the Core Audio process tap, to record the other participants. This is the
audio-only API; mimi deliberately does not use ScreenCaptureKit, which would demand the broader screen-recording permission.
- **Camera** access, only when a meeting in mimi's window turns your camera on.

Grant whatever macOS prompts for on the first recorded session. If no prompt appears and the recordings come out silent, that is the silence check firing and the permission state is what to look at first.

## Logs

Every event goes to stderr, so under the LaunchAgent the file to read is `~/Library/Logs/mimi.err.log`. `~/Library/Logs/mimi.log` is the agent's `StandardOutPath` and stays empty unless a completion-hook command writes to stdout. mimi logs its version at startup, then one event per session start, session end, device rebuild, rebuild failure, silence verdict and dropped ring blocks, one line of ring buffer statistics per session (with the frames the live transcript missed), one line for the outcome of each live transcript (the worker's own lines go to the same file and start with `mimi-speech:`, the reason a model did not open among them), one event for each interrupted session recovery completes or leaves alone, one warning at start that names the `*.aac.partial` files without a start record - and, with a hook configured, one per delivered recording and one per run that left a recording undelivered, naming why. `mimi --version` (or `-V`) prints the same version, which is what tells you whether an upgrade actually took.

## Development

A Rust toolchain of 1.92 or newer (the speech worker's ONNX Runtime bindings need it) and the Xcode command line tools have to be there already; `.mise.toml` carries the tasks, not a toolchain pin. The first build downloads a prebuilt ONNX Runtime into `~/Library/Caches/ort.pyke.io` and links it into `mimi-speech`.

```sh
mise run check   # cargo fmt --check, clippy -D warnings, cargo test
mise run build
mise run test
mise run lint
mise run fmt
mise run speech-parity
```

`speech-parity` checks the speech engine against the model's reference output. It needs the installed model, so it is not part of `check`.

To try a build beside the installed release, there is a preview channel:

```sh
mise run install-preview   # builds Mimi Preview.app, copies it to /Applications, loads its agent
```

The preview is the same daemon under its own name and bundle identifier (`dev.pkarpovich.mimi.preview`), with its own lock, launchd agent, logs (`~/Library/Logs/mimi-preview.err.log`) and configuration (`~/.config/mimi-preview/config.toml`). Give it a configuration whose `meeting_bundle_prefixes` do not overlap with the release daemon's, or both record the same meeting. The bundle is signed ad hoc, so macOS asks for its permissions again after every rebuild.

The Core Audio surface cannot be unit tested, so the decisions are pushed out of the unsafe code into pure functions that can be: buffer-layout interpretation, event diffing, allow-list matching, silence detection, rebuild decisions, file naming and plist rendering each have their own tests. `CLAUDE.md` carries the conventions the crate is built under.
