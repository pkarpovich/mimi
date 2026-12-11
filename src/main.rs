// build.rs owns the only non-test call site, reaching this file through include! rather than the
// module tree, so the binary itself never links it.
#[cfg(test)]
mod plist;

mod activity;
mod capture;
mod config;
mod executable;
mod finish;
mod hook;
mod identity;
mod instance;
mod macos;
mod provider;
mod remux;
mod service;
mod session;
mod sink;
mod speech;
mod tracks;
mod window;
mod writer;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use argh::FromArgs;
use tracing::{Level, error, info};

use crate::activity::Devices;
use crate::activity::poller::{self, CoreAudio};
use crate::capture::{CaptureConfig, Tap};
use crate::config::Config;
use crate::executable::Executable;
use crate::finish::Deferred;
use crate::hook::HookSettings;
use crate::session::{Alongside, Settings, Shutdown};
use crate::sink::{CompletionHook, LocalFolder};
use crate::window::Channels;

const HOOK_RETRY_BASE: Duration = Duration::from_secs(60);
const HOOK_RETRY_CAP: Duration = Duration::from_secs(1800);
const EXECUTABLE_POLL: Duration = Duration::from_secs(2);

/// mimi records meetings while a meeting application holds the microphone.
#[derive(FromArgs)]
struct Cli {
    /// print the version and exit
    #[argh(switch, short = 'V')]
    version: bool,

    /// load the configuration, print it, and exit
    #[argh(switch)]
    check_config: bool,

    #[argh(subcommand)]
    command: Option<Command>,
}

#[derive(FromArgs)]
#[argh(subcommand)]
enum Command {
    Run(RunCommand),
    Install(InstallCommand),
    Uninstall(UninstallCommand),
}

/// watch for meetings and record them
#[derive(FromArgs)]
#[argh(subcommand, name = "run")]
struct RunCommand {}

/// install the launchd agent
#[derive(FromArgs)]
#[argh(subcommand, name = "install")]
struct InstallCommand {}

/// remove the launchd agent
#[derive(FromArgs)]
#[argh(subcommand, name = "uninstall")]
struct UninstallCommand {}

fn main() -> ExitCode {
    let Cli {
        version,
        check_config,
        command,
    } = argh::from_env();

    if version {
        println!("{}", self::version());
        return ExitCode::SUCCESS;
    }

    if check_config {
        return print_config();
    }

    match command {
        None => run(),
        Some(Command::Run(RunCommand {})) => run(),
        Some(Command::Install(InstallCommand {})) => install(),
        Some(Command::Uninstall(UninstallCommand {})) => uninstall(),
    }
}

/// version is what `mimi --version` prints, and what the log carries at startup.
fn version() -> String {
    format!("mimi {}", env!("CARGO_PKG_VERSION"))
}

fn print_config() -> ExitCode {
    let Some(home) = home_dir() else {
        eprintln!("mimi: HOME is not set");
        return ExitCode::FAILURE;
    };
    let config = match config::load(&home) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("mimi: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("{config}");
    ExitCode::SUCCESS
}

fn home_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home))
}

fn run() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(Level::INFO)
        .init();
    info!("{} starting", version());

    let Some(home) = home_dir() else {
        eprintln!("mimi: HOME is not set");
        return ExitCode::FAILURE;
    };

    let lock = instance::lock_path(&home);
    let _guard = match instance::claim(&lock) {
        Ok(instance::Claim::Held(guard)) => guard,
        Ok(instance::Claim::AlreadyRunning) => {
            eprintln!("mimi: another instance is already running");
            return ExitCode::FAILURE;
        }
        Err(error) => {
            eprintln!("mimi: {error}");
            return ExitCode::FAILURE;
        }
    };

    let config = match config::load(&home) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("mimi: {error}");
            return ExitCode::FAILURE;
        }
    };

    let Config {
        output_dir,
        meeting_bundle_prefixes,
        sample_rate,
        bit_rate,
        stop_grace_seconds,
        poll_interval_ms,
        on_complete,
        on_complete_timeout_seconds,
        live_transcript,
    } = config;

    let shutdown = Shutdown::new();
    if let Err(error) = shutdown.install() {
        eprintln!("mimi: the signal handlers could not be installed: {error}");
        return ExitCode::FAILURE;
    }

    let program = match service::executable() {
        Ok(program) => program,
        Err(error) => {
            eprintln!("mimi: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Some(identity) = executable::identity(&program) else {
        eprintln!("mimi: {} could not be looked at", program.display());
        return ExitCode::FAILURE;
    };
    let mut transcripts = speech::beside(live_transcript, &program, speech::model_dir(&home));
    let (unwatch, unwatched) = mpsc::channel();
    thread::spawn({
        let shutdown = shutdown.clone();
        let watched = Executable {
            path: program,
            identity,
        };
        move || executable::watch(watched, EXECUTABLE_POLL, shutdown, unwatched)
    });

    let (hook, folder, output_dir) = match on_complete {
        None => (None, LocalFolder::new(None), output_dir),
        Some(command) => {
            let output_dir = match hook::claim_private(&output_dir, macos::user_id()) {
                Ok(output_dir) => output_dir,
                Err(exposure) => {
                    eprintln!(
                        "mimi: on_complete is set but {exposure}, so the command would be handed recordings mimi never wrote"
                    );
                    return ExitCode::FAILURE;
                }
            };
            let (sidecars, pending) = mpsc::channel();
            let hook = hook::spawn(
                HookSettings {
                    command,
                    timeout: Duration::from_secs(on_complete_timeout_seconds.into()),
                    output_dir: output_dir.clone(),
                    retry_base: HOOK_RETRY_BASE,
                    retry_cap: HOOK_RETRY_CAP,
                },
                pending,
                shutdown.clone(),
            );
            (Some(hook), LocalFolder::new(Some(sidecars)), output_dir)
        }
    };

    let completion_hook = match &hook {
        Some(_) => CompletionHook::Configured,
        None => CompletionHook::Absent,
    };
    let tracks = tracks::spawn();
    let messages = tracks.messages();
    let interval = Duration::from_millis(poll_interval_ms.into());
    let devices = Devices {
        input: None,
        output: None,
        sample_rate: None,
    };
    let (events, incoming) = mpsc::channel();
    let (stop, stopped) = mpsc::channel();
    thread::spawn({
        let events = events.clone();
        move || poller::poll(&CoreAudio::live(), interval, stopped, events)
    });

    let recovery = thread::spawn({
        let folder = folder.clone();
        let output_dir = output_dir.clone();
        let shutdown = shutdown.clone();
        move || folder.recover(&output_dir, || shutdown.requested() || shutdown.retiring())
    });

    let sink = Deferred::spawn(folder);
    let settings = Settings {
        output_dir,
        prefixes: meeting_bundle_prefixes,
        sample_rate,
        bit_rate,
        grace: Duration::from_secs(stop_grace_seconds.into()),
        completion_hook,
    };

    let (shell, remote) = window::shell();
    let sessions = thread::spawn(move || {
        let _remote = remote;
        let mut capture = Tap::new(CaptureConfig::new(
            identity::NAME,
            format!("{}.aggregate", identity::IDENTIFIER),
        ));
        run_until_exit(
            sink,
            &shutdown,
            |sink| {
                session::run(
                    settings,
                    devices,
                    &mut capture,
                    sink,
                    Alongside {
                        tracks: &tracks,
                        transcripts: &mut transcripts,
                    },
                    incoming,
                    &shutdown,
                );
                transcripts
            },
            |transcripts| {
                if let Some(transcripts) = transcripts {
                    transcripts.close();
                }
            },
            Deferred::join,
            || {
                if recovery.join().is_err() {
                    error!("the recovery of interrupted sessions panicked");
                }
            },
            || {
                if let Some(hook) = hook {
                    hook.join();
                }
            },
        );
    });
    shell.run(Channels { events, messages });

    let finished = sessions.join();
    drop(unwatch);
    drop(stop);
    match finished {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn run_until_exit<S, T>(
    sink: S,
    shutdown: &Shutdown,
    run: impl FnOnce(&S) -> T,
    close_speech: impl FnOnce(T),
    join_sink: impl FnOnce(S),
    join_recovery: impl FnOnce(),
    join_hook: impl FnOnce(),
) {
    let speech = run(&sink);
    shutdown.request();
    close_speech(speech);
    join_sink(sink);
    join_recovery();
    join_hook();
}

fn install() -> ExitCode {
    let Some(home) = home_dir() else {
        eprintln!("mimi: HOME is not set");
        return ExitCode::FAILURE;
    };
    match service::install(&home, macos::user_id()) {
        Ok(agent) => {
            println!("mimi: {} is loaded", agent.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("mimi: {error}");
            ExitCode::FAILURE
        }
    }
}

fn uninstall() -> ExitCode {
    let Some(home) = home_dir() else {
        eprintln!("mimi: HOME is not set");
        return ExitCode::FAILURE;
    };
    match service::uninstall(&home, macos::user_id()) {
        Ok(agent) => {
            println!(
                "mimi: {} is gone; recordings were left alone",
                agent.display()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("mimi: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn the_version_names_the_program_and_the_crate_version() {
        let printed = version();
        assert!(printed.starts_with("mimi "));
        assert!(printed.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn the_exit_raises_the_shutdown_before_it_joins_anything() {
        let shutdown = Shutdown::new();
        let log = RefCell::new(Vec::new());
        let note = |step: &'static str| log.borrow_mut().push((step, shutdown.requested()));

        run_until_exit(
            "sink",
            &shutdown,
            |_| note("run"),
            |()| note("speech"),
            note,
            || note("recovery"),
            || note("hook"),
        );

        assert_eq!(
            *log.borrow(),
            [
                ("run", false),
                ("speech", true),
                ("sink", true),
                ("recovery", true),
                ("hook", true),
            ]
        );
    }
}
