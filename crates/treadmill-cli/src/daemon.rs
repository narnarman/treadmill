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

use std::collections::VecDeque;
use std::io::Write as _;
use std::sync::{Condvar, Mutex, PoisonError};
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

/// The options of `run`, read.
#[derive(Clone, Debug)]
pub(crate) struct Pace {
    /// How long to rest between two ticks.
    pub(crate) poll: Duration,
    /// How long nothing may be recorded before the engine stops saying
    /// that it is well.
    pub(crate) stall: Option<Duration>,
    /// How many iterations of a campaign to finish.
    pub(crate) max_iterations: Option<u64>,
}

impl Pace {
    pub(crate) fn of(args: &RunArgs) -> Result<Self, CliError> {
        let poll = length("--poll", &args.poll)?;
        let stall = args
            .stall_limit
            .as_deref()
            .map(|text| length("--stall-limit", text))
            .transpose()?;
        length("--turn", &args.turn)?;
        if args.max_iterations == Some(0) {
            return Err(CliError::Usage(
                "--max-iterations: must be at least 1".to_owned(),
            ));
        }
        Ok(Self {
            poll,
            stall,
            max_iterations: args.max_iterations,
        })
    }
}

/// The thread that tells the service manager that the engine is well, when
/// the service manager asked for it.
pub(crate) fn pinger(
    notifier: &Notifier,
    activities: Vec<Activity>,
    stall: Option<Duration>,
) -> Option<Pinger> {
    watchdog_interval(
        std::env::var_os("WATCHDOG_USEC").as_deref(),
        std::env::var_os("WATCHDOG_PID").as_deref(),
        std::process::id(),
    )
    .filter(|_| notifier.listens())
    .map(|every| Pinger::start(notifier.clone(), every, activities, stall))
}

/// One campaign that is kept going, and whoever keeps it.
pub(crate) struct Kept<'a> {
    pub(crate) layout: &'a Layout,
    pub(crate) expected: Option<&'a str>,
    pub(crate) keeper: Keeper<'a>,
    /// Set when the campaigns of this process take turns.
    pub(crate) turns: Option<&'a Turns>,
    /// Whether standard error is the system journal's.
    pub(crate) leveled: bool,
}

/// Where the loop of a campaign says what there is to say.
pub(crate) trait Voice {
    /// What a tick printed, unless the one before it printed the same.
    fn say(&mut self, out: &[u8], err: &[u8]) -> Result<(), CliError>;
    /// The campaign in a sentence, when it is another than before.
    fn status(&mut self, text: &str);
}

/// The voice of a process that keeps one campaign going.
struct Direct<'a, 'b> {
    io: &'a mut Io<'b>,
    notifier: &'a Notifier,
}

impl Voice for Direct<'_, '_> {
    fn say(&mut self, out: &[u8], err: &[u8]) -> Result<(), CliError> {
        self.io.out.write_all(out).map_err(CliError::Output)?;
        self.io.out.flush().map_err(CliError::Output)?;
        let _ = self.io.err.write_all(err);
        Ok(())
    }

    fn status(&mut self, text: &str) {
        self.notifier.status(text);
    }
}

pub(crate) fn run(
    layout: &Layout,
    expected: Option<&str>,
    args: &RunArgs,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let pace = Pace::of(args)?;
    if args.at_once.is_some() {
        return Err(CliError::Usage(
            "--at-once: there is one campaign; name several, or use --all".to_owned(),
        ));
    }
    layout.require_existing()?;

    let terminate = cancel_on_termination()?;
    let notifier = Notifier::to(std::env::var_os(NOTIFY_SOCKET).as_deref());
    let activity = Activity::new();
    activity.mark();
    let _pinger = pinger(&notifier, vec![activity.clone()], pace.stall);
    notifier.tell("READY=1");
    notifier.status("starting");

    let kept = Kept {
        layout,
        expected,
        keeper: Keeper {
            terminate: &terminate,
            activity: &activity,
        },
        turns: None,
        leveled: io.leveled,
    };
    let ended = kept.keep_going(
        &pace,
        &mut Direct {
            io,
            notifier: &notifier,
        },
    );
    notifier.tell("STOPPING=1");
    if ended.is_ok() {
        notifier.status("stopping");
    }
    ended
}

impl Kept<'_> {
    /// Sleeps, and notices within a moment that the engine is to end.
    fn nap(&self, mut resting: Duration) {
        while !resting.is_zero() && !self.keeper.terminate.is_cancelled() {
            let nap = resting.min(NAP);
            std::thread::sleep(nap);
            resting -= nap;
            self.keeper.activity.mark();
        }
    }

    /// One tick after another, until the engine is told to end, the
    /// iterations asked for are finished, or no later tick could do any
    /// better than the last one.
    pub(crate) fn keep_going(&self, pace: &Pace, voice: &mut dyn Voice) -> Result<(), CliError> {
        let Keeper {
            terminate,
            activity,
        } = self.keeper;
        let mut left = pace.max_iterations;
        let finished_before = finished(self.layout);
        let mut counted = 0_u64;
        // What the last tick said. A campaign that waits says the same
        // thing tick after tick, and a log should hold it once.
        let mut said: Option<(Vec<u8>, Vec<u8>)> = None;
        let mut told: Option<String> = None;

        while !terminate.is_cancelled() {
            let turn = match self.turns {
                None => None,
                Some(turns) => match turns.take(terminate, activity) {
                    None => break,
                    turn => turn,
                },
            };
            let now = Timestamp::try_from(SystemTime::now()).map_err(|_| CliError::Clock)?;
            activity.mark();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let result = tick_under(
                self.layout,
                self.expected,
                &TickArgs {
                    time_limit: self.turns.map(|turns| turns.length.clone()),
                    max_iterations: left,
                    json: false,
                },
                now,
                &mut Io {
                    out: &mut out,
                    err: &mut err,
                    leveled: self.leveled,
                },
                &Cancel::new(),
                Some(&self.keeper),
            );
            drop(turn);
            activity.mark();

            let level = Level::Error.prefix(self.leveled);
            let (iterations, wake_at, cut_short, summary, fatal) = match result {
                Ok(ended) => {
                    let summary = match &ended.failed {
                        Some(failed) => {
                            let _ = writeln!(err, "{level}treadmill: {failed}");
                            format!("{}; {failed}", ended.summary)
                        }
                        None => ended.summary,
                    };
                    (
                        ended.iterations,
                        ended.wake_at,
                        ended.cut_short,
                        summary,
                        None,
                    )
                }
                Err(error) if ends_the_loop(&error) => {
                    (0, None, false, error.to_string(), Some(error))
                }
                Err(error) => {
                    let _ = writeln!(err, "{level}treadmill: {error}");
                    (0, None, false, error.to_string(), None)
                }
            };
            if said.as_ref() != Some(&(out.clone(), err.clone())) {
                voice.say(&out, &err)?;
                said = Some((out, err));
            }
            if told.as_deref() != Some(&summary) {
                voice.status(&summary);
                told = Some(summary);
            }
            if let Some(error) = fatal {
                return Err(error);
            }

            counted = counted.saturating_add(iterations);
            if let Some(limit) = pace.max_iterations {
                let remaining = left_of(limit, finished_before, finished(self.layout), counted);
                left = Some(remaining);
                if remaining == 0 {
                    break;
                }
            }

            let ended_at = Timestamp::try_from(SystemTime::now()).map_err(|_| CliError::Clock)?;
            self.nap(if cut_short {
                // Its turn was over, and its work is not.
                SHORTEST_REST
            } else {
                rest(pace.poll, wake_at, ended_at)
            });
        }
        Ok(())
    }
}

/// The turns of campaigns that may not all be at work at the same time.
/// Whoever asked first is next.
#[derive(Debug)]
pub(crate) struct Turns {
    /// How long a turn is, as the time limit of a tick.
    length: String,
    line: Mutex<Line>,
    bell: Condvar,
}

#[derive(Debug)]
struct Line {
    /// How many more may be at work.
    free: u32,
    /// The tickets of those who wait, in the order they came.
    waiting: VecDeque<u64>,
    next_ticket: u64,
}

/// The right to be at work. It is given back when this is dropped.
#[derive(Debug)]
pub(crate) struct Turn<'a> {
    turns: &'a Turns,
}

impl Turns {
    pub(crate) fn new(at_once: u32, length: &str) -> Self {
        Self {
            length: length.to_owned(),
            line: Mutex::new(Line {
                free: at_once.max(1),
                waiting: VecDeque::new(),
                next_ticket: 0,
            }),
            bell: Condvar::new(),
        }
    }

    /// Waits for a turn. `None` when `terminate` is set before it comes.
    /// Standing in line is not being stuck, so `activity` is told.
    pub(crate) fn take(&self, terminate: &Cancel, activity: &Activity) -> Option<Turn<'_>> {
        let mut line = self.line.lock().unwrap_or_else(PoisonError::into_inner);
        let ticket = line.next_ticket;
        line.next_ticket += 1;
        line.waiting.push_back(ticket);
        loop {
            if terminate.is_cancelled() {
                line.waiting.retain(|waiting| *waiting != ticket);
                self.bell.notify_all();
                return None;
            }
            if line.free > 0 && line.waiting.front() == Some(&ticket) {
                line.waiting.pop_front();
                line.free -= 1;
                // There may be room for the next one as well.
                self.bell.notify_all();
                return Some(Turn { turns: self });
            }
            activity.mark();
            line = self
                .bell
                .wait_timeout(line, NAP)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut line = self
            .turns
            .line
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        line.free += 1;
        drop(line);
        self.turns.bell.notify_all();
    }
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

    #[test]
    fn whoever_waited_longest_for_a_turn_is_next() {
        let turns = Turns::new(1, "30m");
        let (terminate, activity) = (Cancel::new(), Activity::new());
        let first = turns.take(&terminate, &activity).unwrap();
        let order = Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for number in 0..4 {
                let (turns, terminate, order) = (&turns, &terminate, &order);
                scope.spawn(move || {
                    let turn = turns.take(terminate, &Activity::new());
                    assert_eq!(turns.line.lock().unwrap().free, 0);
                    order.lock().unwrap().push(number);
                    drop(turn);
                });
                // The next one comes when this one stands in line.
                while turns.line.lock().unwrap().waiting.len() <= number {
                    std::thread::yield_now();
                }
            }
            drop(first);
        });
        assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3]);

        // Two may be at work, and the third is let go of when the engine
        // ends.
        let turns = Turns::new(2, "30m");
        let _one = turns.take(&terminate, &activity).unwrap();
        let _two = turns.take(&terminate, &activity).unwrap();
        terminate.cancel();
        assert!(turns.take(&terminate, &activity).is_none());
        assert!(turns.line.lock().unwrap().waiting.is_empty());
    }
}
