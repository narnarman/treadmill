//! The `treadmill` command.
//!
//! The command creates a campaign and attaches it to a repository, wakes
//! the engine (`tick`), checks that a tick can run (`doctor`), shows where
//! the campaign stands, pauses, stops and resumes it, checks its ledger and
//! its configuration, and runs its gates by hand.

mod alert;
mod campaign;
mod checks;
mod cli;
mod commands;
mod daemon;
mod engine;
mod error;
mod heartbeat;
mod history;
mod journal;
mod notify;
mod paths;
mod signals;
mod watchdog;

use std::error::Error as _;
use std::io::Write as _;
use std::process::ExitCode;
use std::time::SystemTime;

use clap::Parser as _;
use treadmill_core::Timestamp;

use crate::error::CliError;

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    let mut out = std::io::stdout().lock();
    let mut err = std::io::stderr().lock();

    let leveled = journal::stderr_is_the_journal();
    let level = journal::Level::Error.prefix(leveled);

    let result = Timestamp::try_from(SystemTime::now())
        .map_err(|_| CliError::Clock)
        .and_then(|now| {
            let mut io = commands::Io {
                out: &mut out,
                err: &mut err,
                leveled,
            };
            commands::run(&cli, &paths::Env::from_process(), now, &mut io)
        })
        .and_then(|()| out.flush().map_err(CliError::Output));

    match result {
        Ok(()) => ExitCode::SUCCESS,
        // The reader of our output went away, as in `treadmill status | head`.
        Err(error) if error.is_broken_pipe() => ExitCode::SUCCESS,
        Err(error) => {
            let mut shown = error.to_string();
            let _ = writeln!(err, "{level}treadmill: {shown}");
            let mut source = error.source();
            while let Some(cause) = source {
                // Many messages already end with their cause; say it once.
                let text = cause.to_string();
                if !shown.contains(&text) {
                    let _ = writeln!(err, "{level}  caused by: {text}");
                    shown = text;
                }
                source = cause.source();
            }
            if let Some(hint) = error.hint() {
                let _ = writeln!(err, "{level}  {hint}");
            }
            ExitCode::from(error.exit_code())
        }
    }
}
