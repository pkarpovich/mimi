#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::process::ExitCode;
use std::thread;

use speech_worker::backlog::{BACKLOG_MILLIS, backlog};
use speech_worker::inert::Inert;
use speech_worker::worker::{read, serve};

fn main() -> ExitCode {
    let (sender, receiver) = backlog(BACKLOG_MILLIS);
    // Never joined: the worker has to exit while stdin is still open.
    thread::spawn(move || read(io::stdin().lock(), sender));
    let Err(error) = serve(receiver, io::stdout().lock(), &mut Inert::default()) else {
        return ExitCode::SUCCESS;
    };
    // `eprintln!` panics on a closed stderr, which a dead recorder leaves behind.
    let _ = writeln!(io::stderr(), "mimi-speech: {error}");
    ExitCode::from(error.exit_code())
}
