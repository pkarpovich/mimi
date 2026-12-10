#![forbid(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::fmt::Display;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;

use speech_protocol::EXIT_NO_MODEL;
use speech_worker::backlog::{BACKLOG_MILLIS, Receiver, backlog};
use speech_worker::engine::Engine;
use speech_worker::gigaam::GigaAm;
use speech_worker::inert::Inert;
use speech_worker::model::Model;
use speech_worker::worker::{Input, read, serve};

const EXIT_USAGE: u8 = 64;

fn main() -> ExitCode {
    let mut arguments: Vec<OsString> = Vec::new();
    for argument in env::args_os().skip(1) {
        arguments.push(argument);
    }
    let model = match arguments.as_slice() {
        [] => None,
        [flag, dir] if flag == "--model" => Some(PathBuf::from(dir)),
        [..] => {
            report("usage: mimi-speech [--model <dir>]");
            return ExitCode::from(EXIT_USAGE);
        }
    };

    let (sender, receiver) = backlog(BACKLOG_MILLIS);
    // Never joined: the worker has to exit while stdin is still open.
    thread::spawn(move || read(io::stdin().lock(), sender));

    let Some(dir) = model else {
        return answer(receiver, &mut Inert::default());
    };
    let model = match Model::open(&dir) {
        Ok(model) => model,
        Err(error) => {
            report(error.to_string().replace('\n', " "));
            return ExitCode::from(EXIT_NO_MODEL);
        }
    };
    let vocabulary = model.vocabulary();
    answer(receiver, &mut GigaAm::new(model, vocabulary))
}

fn answer(receiver: Receiver<Input>, engine: &mut impl Engine) -> ExitCode {
    let Err(error) = serve(receiver, io::stdout().lock(), engine) else {
        return ExitCode::SUCCESS;
    };
    report(&error);
    ExitCode::from(error.exit_code())
}

fn report(message: impl Display) {
    // `eprintln!` panics on a closed stderr, which a dead recorder leaves behind.
    let _ = writeln!(io::stderr(), "mimi-speech: {message}");
}
