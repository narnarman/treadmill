//! The `treadmill` command.
//!
//! The command creates a campaign and attaches it to a repository, wakes
//! the engine (`tick`), checks that a tick can run (`doctor`), shows where
//! the campaign stands, pauses, stops and resumes it, checks its ledger and
//! its configuration, and runs its gates by hand.

mod alert;
mod budget;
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
mod several;
mod signals;
mod watchdog;

use std::error::Error as _;
use std::io::Write as _;
use std::process::ExitCode;
use std::time::SystemTime;

use clap::Parser as _;
use treadmill_core::Timestamp;

use crate::error::CliError;

/// What this program does when a confinement names it as the helper of a
/// network with a list of hosts: `None` when it was not started as one.
///
/// Read before the command line proper, and not part of it: these words
/// are what the engine says to itself, and what follows `--` belongs to
/// another program.
fn as_network_helper() -> Option<ExitCode> {
    let words: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let starts =
        |first: [&str; 2]| words.len() >= 2 && words[0] == first[0] && words[1] == first[1];
    let outside = starts(treadmill_proc::HELPER_OUTSIDE);
    if !outside && !starts(treadmill_proc::HELPER_INSIDE) {
        return None;
    }
    let split = words.iter().position(|word| word == "--");
    let ended = match split {
        None => Err("the command has to follow `--`".to_owned()),
        Some(split) if outside => {
            // Between the first words and `--`: `--allow <host>`, repeated.
            let said = &words[2..split];
            let hosts: Option<Vec<String>> = said
                .chunks(2)
                .map(|pair| match pair {
                    [flag, host] if flag == "--allow" => host.to_str().map(str::to_owned),
                    _ => None,
                })
                .collect();
            match hosts {
                Some(hosts) => treadmill_proc::net::outside(&hosts, &words[split + 1..]),
                None => Err("only `--allow <host>` can stand before `--`".to_owned()),
            }
        }
        Some(split) => treadmill_proc::net::inside(&words[split + 1..]),
    };
    Some(match ended {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "treadmill: {why}");
            // What a shell says of a command it could not run.
            ExitCode::from(126)
        }
    })
}

fn main() -> ExitCode {
    if let Some(ended) = as_network_helper() {
        return ended;
    }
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
