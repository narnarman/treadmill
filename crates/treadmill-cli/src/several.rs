//! `treadmill run` for several campaigns in one process.
//!
//! Every campaign has a thread of its own that runs the same loop a
//! process of its own would ([`crate::daemon`]). The campaigns share
//! nothing the ledger knows about: each has its state directory, its lock,
//! its repository and its budget. What they share is this process: its
//! environment, its log, what the service manager hears of it, and, with
//! `--at-once`, the turns they take.
//!
//! One thread, the one that was called, does all the printing and all the
//! talking to the service manager. The others send it what they have to
//! say.

use std::any::Any;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::mpsc::{Sender, channel};
use std::thread;

use crate::campaign::Layout;
use crate::cli::RunArgs;
use crate::commands::Io;
use crate::daemon::{Kept, Pace, Turns, Voice, pinger};
use crate::engine::Keeper;
use crate::error::CliError;
use crate::journal::Level;
use crate::notify::{Activity, NOTIFY_SOCKET, Notifier};
use crate::paths::{Env, resolve_state_dir, state_home, validate_campaign_name};
use crate::signals::cancel_on_termination;

/// What the thread of a campaign has to say.
enum Said {
    Printed { out: Vec<u8>, err: Vec<u8> },
    Status(String),
    Over(Result<(), CliError>),
    Panicked(Box<dyn Any + Send>),
}

/// The voice of a campaign among several.
struct Among {
    number: usize,
    to: Sender<(usize, Said)>,
}

impl Voice for Among {
    fn say(&mut self, out: &[u8], err: &[u8]) -> Result<(), CliError> {
        // The one who listens outlives every campaign.
        let _ = self.to.send((
            self.number,
            Said::Printed {
                out: out.to_vec(),
                err: err.to_vec(),
            },
        ));
        Ok(())
    }

    fn status(&mut self, text: &str) {
        let _ = self.to.send((self.number, Said::Status(text.to_owned())));
    }
}

/// `text` with the name of the campaign in front of every line. The level
/// the system journal reads from a line stays its first word.
fn named(name: &str, text: &[u8], leveled: bool) -> Vec<u8> {
    let mut named = Vec::with_capacity(text.len() + 32);
    for line in text.split_inclusive(|byte| *byte == b'\n') {
        let level = match line {
            [b'<', b'0'..=b'7', b'>', ..] if leveled => 3,
            _ => 0,
        };
        named.extend_from_slice(&line[..level]);
        named.extend_from_slice(name.as_bytes());
        named.extend_from_slice(b": ");
        named.extend_from_slice(&line[level..]);
    }
    named
}

/// Every campaign in one line, for `systemctl status`.
fn all_in_a_line(statuses: &BTreeMap<&str, String>) -> String {
    let each: Vec<String> = statuses
        .iter()
        .map(|(name, status)| format!("{name}: {status}"))
        .collect();
    each.join(" | ")
}

/// The campaigns `args` asks for, each with its state directory.
fn chosen(env: &Env, args: &RunArgs) -> Result<Vec<(String, Layout)>, CliError> {
    let mut names = args.campaigns.clone();
    if args.all {
        let home = state_home(env)?;
        let entries = match std::fs::read_dir(&home) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            entries => {
                Some(entries.map_err(CliError::io(format!("cannot read {}", home.display())))?)
            }
        };
        for entry in entries.into_iter().flatten() {
            let entry = entry.map_err(CliError::io(format!("cannot read {}", home.display())))?;
            // What is not a campaign is somebody else's business.
            if let Ok(name) = entry.file_name().into_string()
                && validate_campaign_name(&name).is_ok()
                && Layout::new(entry.path()).require_existing().is_ok()
            {
                names.push(name);
            }
        }
        if names.is_empty() {
            return Err(CliError::NotAllowed(format!(
                "there is no campaign in {}; create one with `treadmill init`",
                home.display()
            )));
        }
    }
    names.sort();
    if let Some(twice) = names.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(CliError::Usage(format!(
            "the campaign {} was named twice",
            twice[0]
        )));
    }
    names
        .into_iter()
        .map(|name| {
            let layout = Layout::new(resolve_state_dir(None, Some(&name), env)?);
            layout.require_existing()?;
            Ok((name, layout))
        })
        .collect()
}

pub(crate) fn run(env: &Env, args: &RunArgs, io: &mut Io<'_>) -> Result<(), CliError> {
    let pace = Pace::of(args)?;
    let campaigns = chosen(env, args)?;
    let turns = args.at_once.map(|at_once| Turns::new(at_once, &args.turn));

    let terminate = cancel_on_termination()?;
    let notifier = Notifier::to(std::env::var_os(NOTIFY_SOCKET).as_deref());
    let activities: Vec<Activity> = campaigns.iter().map(|_| Activity::new()).collect();
    for activity in &activities {
        activity.mark();
    }
    let _pinger = pinger(&notifier, activities.clone(), pace.stall);
    notifier.tell("READY=1");
    let mut statuses: BTreeMap<&str, String> = campaigns
        .iter()
        .map(|(name, _)| (name.as_str(), "starting".to_owned()))
        .collect();
    notifier.status(&all_in_a_line(&statuses));

    let leveled = io.leveled;
    let mut gave_up: Vec<(String, u8)> = Vec::new();
    let mut unheard = None;
    let mut panicked = None;
    thread::scope(|scope| {
        let (to, from) = channel();
        for (number, (name, layout)) in campaigns.iter().enumerate() {
            let kept = Kept {
                layout,
                expected: Some(name),
                keeper: Keeper {
                    terminate: &terminate,
                    activity: &activities[number],
                },
                turns: turns.as_ref(),
                leveled,
            };
            let (to, pace) = (to.clone(), &pace);
            scope.spawn(move || {
                let mut voice = Among {
                    number,
                    to: to.clone(),
                };
                let ended = catch_unwind(AssertUnwindSafe(|| kept.keep_going(pace, &mut voice)));
                let _ = to.send((
                    number,
                    match ended {
                        Ok(ended) => Said::Over(ended),
                        Err(panic) => Said::Panicked(panic),
                    },
                ));
            });
        }
        drop(to);

        // It ends when the last campaign has ended.
        for (number, said) in from {
            let name = campaigns[number].0.as_str();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            match said {
                Said::Printed {
                    out: printed,
                    err: noted,
                } => (out, err) = (printed, noted),
                Said::Status(status) => {
                    statuses.insert(name, status);
                }
                Said::Over(ended) => {
                    activities[number].over();
                    match ended {
                        // The word it has last is the one that says why.
                        Err(error) => {
                            let level = Level::Error.prefix(leveled);
                            let _ = writeln!(err, "{level}treadmill: {error}");
                            if let Some(hint) = error.hint() {
                                let _ = writeln!(err, "{level}  {hint}");
                            }
                            let _ = writeln!(
                                err,
                                "{level}treadmill: this campaign is not kept going any more"
                            );
                            statuses.insert(name, format!("given up: {error}"));
                            gave_up.push((name.to_owned(), error.exit_code()));
                        }
                        Ok(()) => {
                            statuses.insert(name, "ended".to_owned());
                        }
                    }
                }
                Said::Panicked(panic) => {
                    // A bug in the engine. The others come to an end in
                    // good order, and then this process ends as it would
                    // have with one campaign.
                    panicked = Some(panic);
                    terminate.cancel();
                }
            }
            let printed = io
                .out
                .write_all(&named(name, &out, leveled))
                .and_then(|()| io.out.flush());
            if let Err(error) = printed
                && unheard.is_none()
            {
                // Nobody reads what is printed: with one campaign that ends
                // the engine too.
                unheard = Some(error);
                terminate.cancel();
            }
            let _ = io.err.write_all(&named(name, &err, leveled));
            notifier.status(&all_in_a_line(&statuses));
        }
    });

    notifier.tell("STOPPING=1");
    if let Some(panic) = panicked {
        resume_unwind(panic);
    }
    if let Some(error) = unheard {
        return Err(CliError::Output(error));
    }
    match gave_up.first() {
        // An engine that was told to end did as it was told.
        Some((_, code)) if !terminate.is_cancelled() => Err(CliError::GaveUp {
            code: *code,
            names: gave_up.iter().map(|(name, _)| name.clone()).collect(),
        }),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_says_whose_it_is_after_its_level() {
        let named = |text: &str, leveled| {
            String::from_utf8(named("alpha", text.as_bytes(), leveled)).unwrap()
        };
        assert_eq!(named("one\ntwo\n", false), "alpha: one\nalpha: two\n");
        assert_eq!(named("<4>a\n<3>  b", true), "<4>alpha: a\n<3>alpha:   b");
        // Without a journal it is text like any other.
        assert_eq!(named("<4>a\n", false), "alpha: <4>a\n");
        assert_eq!(named("", true), "");
    }

    #[test]
    fn the_status_is_one_line_with_every_campaign() {
        let statuses = BTreeMap::from([
            ("beta", "starting".to_owned()),
            ("alpha", "waiting for a person".to_owned()),
        ]);
        assert_eq!(
            all_in_a_line(&statuses),
            "alpha: waiting for a person | beta: starting"
        );
    }
}
