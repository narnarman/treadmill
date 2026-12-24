//! `treadmill run`: the engine as a process that stays.
//!
//! It is the loop a timer would be: a tick, a rest, the next tick. The
//! tick is the same code `treadmill tick` runs, and between two ticks this
//! process holds nothing, not even the campaign's lock. So everything that
//! is true of ticks from a timer is true here: a person can pause, stop
//! and resume in between, and when this process dies the next one takes
//! over from the ledger.
//!
//! What staying adds is that the rest can be as short as the campaign's
//! wait, and that a service manager can be told how the engine is.

use std::io::Write as _;
use std::time::{Duration, SystemTime};

use treadmill_core::{Timestamp, parse_duration};
use treadmill_proc::Cancel;

use crate::campaign::Layout;
use crate::cli::{RunArgs, TickArgs};
use crate::commands::Io;
use crate::engine::{Keeper, tick_under};
use crate::error::{CliError, exit};
use crate::journal::Level;
use crate::notify::{Activity, NOTIFY_SOCKET, Notifier, Pinger, watchdog_interval};
use crate::signals::cancel_on_termination;

/// How long the loop sleeps at a time while it rests. A signal is noticed
/// within this.
const NAP: Duration = Duration::from_millis(200);

/// The shortest rest between two ticks, whatever the campaign waits for.
const SHORTEST_REST: Duration = Duration::from_millis(200);

/// How long to rest after a tick that ended at `now`.
///
/// `poll` is the answer unless the campaign waits for a time that comes
/// sooner. A wait that is already over is no reason to hurry: the tick
/// that just ended saw it so and did what it could.
pub(crate) fn rest(poll: Duration, wake_at: Option<Timestamp>, now: Timestamp) -> Duration {
    let until_wake = wake_at.filter(|wake_at| *wake_at > now).map(|wake_at| {
        let micros = wake_at.as_micros().saturating_sub(now.as_micros());
        Duration::from_micros(u64::try_from(micros).unwrap_or(u64::MAX))
    });
    until_wake
        .map_or(poll, |until_wake| until_wake.min(poll))
        .max(SHORTEST_REST)
}

/// Whether an error is one no later tick gets past by itself. The loop
/// ends on these and goes on after every other.
fn ends_the_loop(error: &CliError) -> bool {
    match error {
        CliError::Output(_) | CliError::Clock | CliError::Internal(_) => true,
        other => matches!(other.exit_code(), exit::LEDGER | exit::NOT_ALLOWED),
    }
}

/// How many iterations the campaign has finished, as its snapshot says.
///
/// The limit on iterations is held against this and not against what each
/// tick reports: a tick that finishes an iteration and then fails, say
/// because the remote cannot be reached, reports nothing, and its
/// iteration is in the ledger all the same.
fn finished(layout: &Layout) -> Option<u64> {
    let bytes = std::fs::read(layout.snapshot_path()).ok()?;
    let snapshot: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    snapshot["state"]["totals"]["iterations"].as_u64()
}

/// How many of `limit` iterations are left, when `before` were finished at
/// the start, `now` are finished, and the ticks reported `counted` in all.
/// The snapshot is believed where it can be read.
fn left_of(limit: u64, before: Option<u64>, now: Option<u64>, counted: u64) -> u64 {
    let done = match (before, now) {
        (Some(before), Some(now)) => now.saturating_sub(before).max(counted),
        _ => counted,
    };
    limit.saturating_sub(done)
}

fn length(flag: &str, text: &str) -> Result<Duration, CliError> {
    parse_duration(text)
        .ok()
        .filter(|length| !length.is_zero())
        .ok_or_else(|| {
            CliError::Usage(format!(
                "{flag}: {text:?} is not a length of time longer than zero; write one such as 1m"
            ))
        })
}

pub(crate) fn run(
    layout: &Layout,
    expected: Option<&str>,
    args: &RunArgs,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let poll = length("--poll", &args.poll)?;
    let stall = args
        .stall_limit
        .as_deref()
        .map(|text| length("--stall-limit", text))
        .transpose()?;
    if args.max_iterations == Some(0) {
        return Err(CliError::Usage(
            "--max-iterations: must be at least 1".to_owned(),
        ));
    }
    layout.require_existing()?;

    let terminate = cancel_on_termination()?;
    let notifier = Notifier::to(std::env::var_os(NOTIFY_SOCKET).as_deref());
    let activity = Activity::new();
    activity.mark();
    let _pinger = watchdog_interval(
        std::env::var_os("WATCHDOG_USEC").as_deref(),
        std::env::var_os("WATCHDOG_PID").as_deref(),
        std::process::id(),
    )
    .filter(|_| notifier.listens())
    .map(|every| Pinger::start(notifier.clone(), every, activity.clone(), stall));
    notifier.tell("READY=1");
    notifier.status("starting");

    let keeper = Keeper {
        terminate: &terminate,
        activity: &activity,
    };
    let mut left = args.max_iterations;
    let finished_before = finished(layout);
    let mut counted = 0_u64;
    // What the last tick said. A campaign that waits says the same thing
    // tick after tick, and a log should hold it once.
    let mut said: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut told: Option<String> = None;

    while !terminate.is_cancelled() {
        let now = Timestamp::try_from(SystemTime::now()).map_err(|_| CliError::Clock)?;
        activity.mark();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = tick_under(
            layout,
            expected,
            &TickArgs {
                time_limit: None,
                max_iterations: left,
                json: false,
            },
            now,
            &mut Io {
                out: &mut out,
                err: &mut err,
                leveled: io.leveled,
            },
            &Cancel::new(),
            Some(&keeper),
        );
        activity.mark();

        let (iterations, wake_at, summary, fatal) = match result {
            Ok(ended) => {
                let summary = match &ended.failed {
                    Some(failed) => {
                        let level = Level::Error.prefix(io.leveled);
                        let _ = writeln!(err, "{level}treadmill: {failed}");
                        format!("{}; {failed}", ended.summary)
                    }
                    None => ended.summary,
                };
                (ended.iterations, ended.wake_at, summary, None)
            }
            Err(error) if ends_the_loop(&error) => (0, None, error.to_string(), Some(error)),
            Err(error) => {
                let level = Level::Error.prefix(io.leveled);
                let _ = writeln!(err, "{level}treadmill: {error}");
                (0, None, error.to_string(), None)
            }
        };
        if said.as_ref() != Some(&(out.clone(), err.clone())) {
            io.out.write_all(&out).map_err(CliError::Output)?;
            io.out.flush().map_err(CliError::Output)?;
            let _ = io.err.write_all(&err);
            said = Some((out, err));
        }
        if told.as_deref() != Some(&summary) {
            notifier.status(&summary);
            told = Some(summary);
        }
        if let Some(error) = fatal {
            notifier.tell("STOPPING=1");
            return Err(error);
        }

        counted = counted.saturating_add(iterations);
        if let Some(limit) = args.max_iterations {
            let remaining = left_of(limit, finished_before, finished(layout), counted);
            left = Some(remaining);
            if remaining == 0 {
                break;
            }
        }

        let ended_at = Timestamp::try_from(SystemTime::now()).map_err(|_| CliError::Clock)?;
        let mut resting = rest(poll, wake_at, ended_at);
        while !resting.is_zero() && !terminate.is_cancelled() {
            let nap = resting.min(NAP);
            std::thread::sleep(nap);
            resting -= nap;
            activity.mark();
        }
    }

    notifier.tell("STOPPING=1");
    notifier.status("stopping");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> Timestamp {
        Timestamp::UNIX_EPOCH
            .checked_add(Duration::from_secs(seconds))
            .unwrap()
    }

    #[test]
    fn the_rest_is_the_poll_unless_the_wait_ends_sooner() {
        let poll = Duration::from_secs(60);
        assert_eq!(rest(poll, None, at(100)), poll);
        // The campaign waits for a time that comes sooner.
        assert_eq!(rest(poll, Some(at(115)), at(100)), Duration::from_secs(15));
        // One that comes later does not make the rest longer: a person may
        // resume, or a change may be decided, at any time.
        assert_eq!(rest(poll, Some(at(4000)), at(100)), poll);
        // A wait that is over is no reason to spin.
        assert_eq!(rest(poll, Some(at(90)), at(100)), poll);
        assert_eq!(rest(poll, Some(at(100)), at(100)), poll);
        // Neither is a wait that ends this instant, or a very short poll.
        assert_eq!(
            rest(
                poll,
                Some(at(100).checked_add(Duration::from_millis(1)).unwrap()),
                at(100)
            ),
            SHORTEST_REST
        );
        assert_eq!(rest(Duration::from_millis(1), None, at(100)), SHORTEST_REST);
    }

    #[test]
    fn iterations_a_failed_tick_finished_count_against_the_limit() {
        // Every tick reported what it did.
        assert_eq!(left_of(3, Some(10), Some(11), 1), 2);
        // A tick finished one and then failed: it reported nothing, and
        // the snapshot knows better.
        assert_eq!(left_of(3, Some(10), Some(12), 1), 1);
        assert_eq!(left_of(2, Some(10), Some(13), 0), 0);
        // Without a snapshot the reports are what there is.
        assert_eq!(left_of(3, None, Some(12), 1), 2);
        assert_eq!(left_of(3, Some(10), None, 3), 0);
    }

    #[test]
    fn only_what_no_later_tick_gets_past_ends_the_loop() {
        assert!(ends_the_loop(&CliError::NotAllowed("x".to_owned())));
        assert!(ends_the_loop(&CliError::Clock));
        assert!(!ends_the_loop(&CliError::Usage("x".to_owned())));
        assert!(!ends_the_loop(&CliError::World("x".to_owned())));
        assert!(!ends_the_loop(&CliError::Trouble("x".to_owned())));
        assert!(!ends_the_loop(&CliError::Halted("x".to_owned())));
    }
}
