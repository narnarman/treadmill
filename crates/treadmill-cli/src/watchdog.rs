//! `treadmill watchdog`: says when a campaign has been quiet for too long.
//!
//! This is the last line: what tells a person when the engine, or the
//! timer that wakes it, is gone. It is run from a timer of its own, and
//! what it does is small on purpose. It reads two files, the snapshot of
//! the state and the engine's sign of life, and compares times. It takes
//! no lock, reads no journal, asks no forge and runs no git. Nothing it
//! depends on can be what broke.
//!
//! It reports by its exit code, which a scheduler can act on (systemd's
//! `OnFailure=`), and in words.

use std::time::Duration;

use serde_json::{Value, json};
use treadmill_core::{HaltReason, Timestamp, WAIT_REVERT, parse_duration};

use treadmill_proc::Cancel;

use crate::alert::{Alert, Telling, Told, WEBHOOK_ENV, Webhook, telling};
use crate::campaign::{Layout, SNAPSHOT_FORMAT};
use crate::commands::{Io, describe_halt};
use crate::error::CliError;
use crate::heartbeat::{self, BEAT_INTERVAL, Beat};

/// How long an active campaign may record nothing before it is reported,
/// when the command line does not say.
pub(crate) const DEFAULT_NO_PROGRESS: &str = "6h";

/// How long a campaign may wait for one thing before it is reported, when
/// the command line does not say.
pub(crate) const DEFAULT_MAX_WAIT: &str = "24h";

/// What the watchdog compares the times with.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) no_progress: Duration,
    pub(crate) max_wait: Duration,
}

/// Whether the campaign may start new work, as the snapshot says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    Active,
    /// A person set it aside, by a pause or by halting it themselves.
    Paused,
    Halted {
        since: Option<Timestamp>,
        why: String,
    },
}

/// What the campaign waits for, as the snapshot says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub(crate) reason: String,
    pub(crate) since: Timestamp,
    pub(crate) until: Option<Timestamp>,
}

/// Everything the watchdog looks at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) standing: Standing,
    /// What the campaign as a whole waits for: nothing goes on beside it.
    pub(crate) waiting: Option<Waiting>,
    /// The iteration that has waited longest while others go on.
    pub(crate) held_up: Option<(u64, Waiting)>,
    pub(crate) last_event_at: Option<Timestamp>,
    pub(crate) beat: Option<Beat>,
}

/// One thing a person should hear about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    /// `halted`, `waiting`, `stuck` or `silent`. The same trouble has the
    /// same kind from one look to the next, while its sentence changes
    /// with the time.
    pub(crate) kind: &'static str,
    pub(crate) text: String,
}

impl Finding {
    fn new(kind: &'static str, text: String) -> Self {
        Self { kind, text }
    }
}

fn between(earlier: Timestamp, later: Timestamp) -> Duration {
    let micros = later.as_micros().saturating_sub(earlier.as_micros());
    Duration::from_micros(u64::try_from(micros).unwrap_or(0))
}

/// A length of time as a person says it: `3d 4h`, `7h 12m`, `45m`, `30s`.
pub(crate) fn roughly(length: Duration) -> String {
    let seconds = length.as_secs();
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3_600 % 24, seconds / 60 % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, _) => format!("{minutes}m"),
        (0, _, 0) => format!("{hours}h"),
        (0, _, _) => format!("{hours}h {minutes}m"),
        (_, 0, _) => format!("{days}d"),
        _ => format!("{days}d {hours}h"),
    }
}

/// What a person should hear about, one sentence each. Empty when the
/// campaign is as it should be.
///
/// - A halted campaign is always reported: the engine stopped by itself
///   and will not go on by itself.
/// - A paused campaign never is: a person paused it.
/// - A campaign that waits is reported when it has waited longer than
///   `max_wait` for the same thing. So is an iteration that waits while
///   others go on.
/// - An active campaign that waits for nothing, or whose wait is over, is
///   reported when nothing was recorded for longer than `no_progress`.
///   Whether an engine looks alive decides what the sentence says, and
///   nothing else.
pub(crate) fn found_in(seen: &Seen, limits: Limits, now: Timestamp) -> Vec<Finding> {
    let mut found = Vec::new();
    match &seen.standing {
        Standing::Paused => return found,
        Standing::Halted { since, why } => {
            found.push(Finding::new(
                "halted",
                format!(
                    "the campaign is halted{}: {why}. It does nothing until somebody looks into it \
                 and runs `treadmill resume`",
                    since.map_or_else(String::new, |since| format!(" since {since}"))
                ),
            ));
            return found;
        }
        Standing::Active => {}
    }

    // The moment from which the campaign had something to do.
    let mut idle_since = seen.last_event_at;
    if let Some(waiting) = &seen.waiting {
        let waited = between(waiting.since, now);
        if waited > limits.max_wait {
            found.push(Finding::new(
                "waiting",
                format!(
                    "the campaign has waited for {} since {} ({}), longer than {}",
                    waiting.reason,
                    waiting.since,
                    roughly(waited),
                    roughly(limits.max_wait)
                ),
            ));
        }
        match waiting.until {
            // A wait that is over is the engine's to take up.
            Some(until) if until <= now => idle_since = idle_since.max(Some(until)),
            // It waits, as it should.
            _ => return found,
        }
    } else if let Some((iter, waiting)) = &seen.held_up {
        let waited = between(waiting.since, now);
        if waited > limits.max_wait {
            found.push(Finding::new(
                "waiting",
                format!(
                    "iteration {iter} has waited for {} since {} ({}), longer than {}, and holds \
                     a lane",
                    waiting.reason,
                    waiting.since,
                    roughly(waited),
                    roughly(limits.max_wait)
                ),
            ));
        }
    }

    let Some(idle_since) = idle_since else {
        return found;
    };
    let quiet = between(idle_since, now);
    if quiet <= limits.no_progress {
        return found;
    }
    let alive = seen
        .beat
        .as_ref()
        .filter(|beat| beat.ended_at.is_none() && between(beat.beat_at, now) <= BEAT_INTERVAL * 3);
    found.push(match alive {
        Some(beat) => Finding::new(
            "stuck",
            format!(
                "an engine is running (process {}) and has recorded nothing for {}, longer than \
             {}{}. It may be stuck; `treadmill stop` ends what it is running",
                beat.pid,
                roughly(quiet),
                roughly(limits.no_progress),
                match beat.steps() {
                    steps if steps.is_empty() => steps,
                    steps => format!(": it is in the step {steps}"),
                }
            ),
        ),
        None => Finding::new(
            "silent",
            format!(
                "nothing was recorded for {}, longer than {}, and no engine shows a sign of life. \
             Check that whatever runs `treadmill tick` (a timer, cron) still does",
                roughly(quiet),
                roughly(limits.no_progress)
            ),
        ),
    });
    found
}

/// The sentences of [`found_in`].
#[cfg(test)]
pub(crate) fn findings(seen: &Seen, limits: Limits, now: Timestamp) -> Vec<String> {
    found_in(seen, limits, now)
        .into_iter()
        .map(|finding| finding.text)
        .collect()
}

fn time_at(value: &Value) -> Option<Timestamp> {
    Timestamp::parse_rfc3339(value.as_str()?).ok()
}

fn waiting_in(wait: &Value) -> Result<Waiting, String> {
    Ok(Waiting {
        reason: wait["reason"].as_str().unwrap_or("something").to_owned(),
        since: time_at(&wait["since"]).ok_or("its wait has no time it began at")?,
        until: time_at(&wait["until"]),
    })
}

/// What the campaign as a whole waits for, and the iteration that has
/// waited longest while others go on.
type Waits = (Option<Waiting>, Option<(u64, Waiting)>);

/// The waits of a campaign: its own, or those of its iterations. When every
/// lane in use waits and none is free, the campaign waits, and so it does
/// when the change that undoes a merge lies with a person: nothing is
/// planned or merged before that is decided.
fn waits_in(state: &Value) -> Result<Waits, String> {
    if !state["wait"].is_null() {
        return Ok((Some(waiting_in(&state["wait"])?), None));
    }
    let mut waits = Vec::new();
    for (iter, wait) in state["waits"].as_object().into_iter().flatten() {
        let iter: u64 = iter
            .parse()
            .map_err(|_| format!("it has a wait for an iteration {iter:?}"))?;
        waits.push((iter, waiting_in(wait)?));
    }
    let open = state["open"].as_object();
    let one_goes_on = open
        .into_iter()
        .flat_map(|open| open.keys())
        .any(|open| state["waits"].get(open).is_none());
    let lanes = usize::try_from(state["lanes"].as_u64().unwrap_or(1)).unwrap_or(usize::MAX);
    let all_wait = !one_goes_on && waits.len() >= lanes.max(1);
    if all_wait || waits.iter().any(|(_, wait)| wait.reason == WAIT_REVERT) {
        let nearest = waits
            .into_iter()
            .min_by_key(|(_, wait)| wait.until.unwrap_or(Timestamp::MAX));
        return Ok((nearest.map(|(_, wait)| wait), None));
    }
    Ok((None, waits.into_iter().min_by_key(|(_, wait)| wait.since)))
}

/// Reads the part of the snapshot the watchdog needs. What it saw of the
/// engine itself is not in there.
fn standing_in(snapshot: &Value) -> Result<Seen, String> {
    if snapshot["format"].as_u64() != Some(u64::from(SNAPSHOT_FORMAT)) {
        return Err(format!(
            "it has format {}, this version reads format {SNAPSHOT_FORMAT}",
            snapshot["format"]
        ));
    }
    let state = &snapshot["state"];
    let status = &state["status"];
    let standing = match status["state"].as_str() {
        Some("active") => Standing::Active,
        Some("paused") => Standing::Paused,
        Some("halted") => match serde_json::from_value::<HaltReason>(status["reason"].clone()) {
            // A person stopped it. That is quiet on purpose, as a pause is.
            Ok(HaltReason::Operator { .. }) => Standing::Paused,
            Ok(reason) => Standing::Halted {
                since: time_at(&status["since"]),
                why: describe_halt(&reason),
            },
            Err(_) => Standing::Halted {
                since: time_at(&status["since"]),
                why: format!(
                    "for a reason this version cannot read ({})",
                    status["reason"]
                ),
            },
        },
        other => return Err(format!("it says the campaign is {other:?}")),
    };
    let (waiting, held_up) = waits_in(state)?;
    Ok(Seen {
        standing,
        waiting,
        held_up,
        last_event_at: time_at(&state["last_event_at"]),
        beat: None,
    })
}

pub(crate) fn watchdog(
    layout: &Layout,
    no_progress: &str,
    max_wait: &str,
    as_json: bool,
    notify: bool,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let length = |flag: &str, text: &str| {
        parse_duration(text)
            .ok()
            .filter(|length| !length.is_zero())
            .ok_or_else(|| {
                CliError::Usage(format!(
                    "{flag}: {text:?} is not a length of time longer than zero; write one such \
                     as 6h"
                ))
            })
    };
    let limits = Limits {
        no_progress: length("--no-progress", no_progress)?,
        max_wait: length("--max-wait", max_wait)?,
    };

    layout.require_existing()?;
    let path = layout.snapshot_path();
    let damaged = |reason: String| CliError::Snapshot {
        path: path.clone(),
        reason,
    };
    let bytes = std::fs::read(&path).map_err(|error| damaged(error.to_string()))?;
    let snapshot: Value =
        serde_json::from_slice(&bytes).map_err(|error| damaged(error.to_string()))?;
    let seen = Seen {
        beat: heartbeat::read(layout.root()),
        ..standing_in(&snapshot).map_err(damaged)?
    };
    let found = found_in(&seen, limits, now);
    let campaign = snapshot["state"]["campaign"]["name"]
        .as_str()
        .unwrap_or("?")
        .to_owned();
    let told = if notify {
        tell(layout, &campaign, &found, now, io)
    } else {
        "off"
    };
    let found: Vec<String> = found.into_iter().map(|finding| finding.text).collect();

    if as_json {
        io.json(&json!({
            "checked_at": now,
            "campaign": campaign,
            "findings": found,
            "alert": told,
        }))?;
    } else if found.is_empty() {
        io.say(format_args!("nothing to report"))?;
    }
    if found.is_empty() {
        return Ok(());
    }
    Err(CliError::Alarm(found))
}

/// The file the watchdog keeps of what it told. It is the only thing the
/// watchdog writes, and only when it is asked to tell.
const TOLD_FILE: &str = "watchdog.json";

/// Sends what was found to the webhook, unless the same was told lately,
/// and says that all is well again when it is. Returns what was done, in
/// a word. Nothing here fails the watchdog: its exit code is the alarm
/// that does not depend on a network.
fn tell(
    layout: &Layout,
    campaign: &str,
    found: &[Finding],
    now: Timestamp,
    io: &mut Io<'_>,
) -> &'static str {
    let scratch = layout.root().join(treadmill_engine::world::SCRATCH_DIR);
    let Some(webhook) = Webhook::to(
        std::env::var_os(WEBHOOK_ENV).as_deref(),
        &scratch,
        Cancel::new(),
    ) else {
        return "off";
    };
    let path = layout.root().join(TOLD_FILE);
    let told: Option<Told> = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let about = found
        .iter()
        .map(|finding| finding.kind)
        .collect::<Vec<_>>()
        .join(",");
    let alert = match telling(told.as_ref(), &about, now) {
        Telling::Nothing => return "none",
        Telling::Hold => return "held",
        Telling::Tell => Alert {
            kind: "deadman",
            iter: None,
            text: found
                .iter()
                .map(|finding| finding.text.as_str())
                .collect::<Vec<_>>()
                .join(". "),
        },
        Telling::AllClear => Alert {
            kind: "recovered",
            iter: None,
            text: "The watchdog has nothing to report any more.".to_owned(),
        },
    };
    if let Err(why) = webhook.send(campaign, now, &alert) {
        // Nothing is remembered, so the next look tries again.
        io.note(format_args!("warning: {why}"));
        return "failed";
    }
    if alert.kind == "recovered" {
        let _ = std::fs::remove_file(&path);
        return "recovered";
    }
    let times = told
        .filter(|told| told.about == about)
        .map_or(1, |told| told.times.saturating_add(1));
    let memory = Told {
        about,
        last_at: now,
        times,
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&memory) {
        let _ = treadmill_ledger::write_atomic(&path, &bytes);
    }
    "sent"
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits {
        no_progress: Duration::from_secs(6 * 3_600),
        max_wait: Duration::from_secs(24 * 3_600),
    };

    fn at(hours: u64, minutes: u64) -> Timestamp {
        Timestamp::UNIX_EPOCH
            .checked_add(Duration::from_secs(hours * 3_600 + minutes * 60))
            .unwrap()
    }

    fn active(last_event: Timestamp) -> Seen {
        Seen {
            standing: Standing::Active,
            waiting: None,
            held_up: None,
            last_event_at: Some(last_event),
            beat: None,
        }
    }

    fn beat(beat_at: Timestamp, ended: bool) -> Beat {
        Beat {
            format: 1,
            pid: 4242,
            started_at: at(0, 0),
            beat_at,
            ended_at: ended.then_some(beat_at),
            seq: 9,
            iter: Some(3),
            phase: Some("build".to_owned()),
            step: Some("build.agent.1".to_owned()),
            step_started_at: Some(at(1, 0)),
            beside: Vec::new(),
            last_progress_at: Some(at(1, 0)),
        }
    }

    #[test]
    fn a_campaign_that_gets_somewhere_is_not_reported() {
        assert!(findings(&active(at(1, 0)), LIMITS, at(7, 0)).is_empty());
        // A campaign that has recorded nothing at all has nothing to be
        // late with.
        let empty = Seen {
            last_event_at: None,
            ..active(at(0, 0))
        };
        assert!(findings(&empty, LIMITS, at(99, 0)).is_empty());
    }

    #[test]
    fn a_campaign_nobody_works_on_is_reported_once_it_is_quiet_too_long() {
        let found = findings(&active(at(1, 0)), LIMITS, at(7, 1));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "nothing was recorded for 6h 1m, longer than 6h, and no engine shows a sign of \
                 life."
            ),
            "{found:?}"
        );
        // A sign of life that ended, or that is old, is none.
        for stale in [beat(at(7, 1), true), beat(at(6, 0), false)] {
            let seen = Seen {
                beat: Some(stale),
                ..active(at(1, 0))
            };
            let found = findings(&seen, LIMITS, at(7, 1));
            assert!(
                found[0].contains("no engine shows a sign of life"),
                "{found:?}"
            );
        }
    }

    #[test]
    fn an_engine_that_is_alive_and_gets_nowhere_is_reported_as_stuck() {
        let seen = Seen {
            beat: Some(beat(at(7, 1), false)),
            ..active(at(1, 0))
        };
        let found = findings(&seen, LIMITS, at(7, 1));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "an engine is running (process 4242) and has recorded nothing for 6h 1m, longer \
                 than 6h: it is in the step build.agent.1 since 1970-01-01T01:00:00.000000Z."
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_wait_is_no_silence_until_it_is_over_or_too_long() {
        let waiting = |since: Timestamp, until: Option<Timestamp>| Seen {
            waiting: Some(Waiting {
                reason: "human_review".to_owned(),
                since,
                until,
            }),
            ..active(since)
        };
        // Waiting for a person, for ten hours: as it should be.
        assert!(findings(&waiting(at(1, 0), None), LIMITS, at(11, 0)).is_empty());
        // For more than a day: somebody should know.
        let found = findings(&waiting(at(1, 0), None), LIMITS, at(26, 0));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0],
            "the campaign has waited for human_review since 1970-01-01T01:00:00.000000Z (1d 1h), \
             longer than 1d"
        );
        // A wait with an end that is still ahead is no silence either.
        assert!(findings(&waiting(at(1, 0), Some(at(12, 0))), LIMITS, at(11, 0)).is_empty());
        // Once it is over, the time counts from its end.
        assert!(findings(&waiting(at(1, 0), Some(at(2, 0))), LIMITS, at(7, 30)).is_empty());
        let found = findings(&waiting(at(1, 0), Some(at(2, 0))), LIMITS, at(8, 1));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("nothing was recorded for 6h 1m"),
            "{found:?}"
        );
    }

    #[test]
    fn a_halted_campaign_is_always_reported_and_a_paused_one_never() {
        let halted = Seen {
            standing: Standing::Halted {
                since: Some(at(1, 0)),
                why: "the breaker".to_owned(),
            },
            ..active(at(1, 0))
        };
        let found = findings(&halted, LIMITS, at(1, 1));
        assert_eq!(found.len(), 1);
        assert!(
            found[0].starts_with(
                "the campaign is halted since 1970-01-01T01:00:00.000000Z: the breaker."
            ),
            "{found:?}"
        );
        let paused = Seen {
            standing: Standing::Paused,
            ..active(at(1, 0))
        };
        assert!(findings(&paused, LIMITS, at(999, 0)).is_empty());
    }

    #[test]
    fn the_snapshot_is_read_for_what_the_campaign_is_doing() {
        let snapshot = |status: Value, wait: Value| {
            json!({"format": 1, "state": {
                "status": status, "wait": wait, "last_event_at": "1970-01-01T02:00:00Z",
            }})
        };
        assert_eq!(
            standing_in(&snapshot(json!({"state": "active"}), Value::Null)).unwrap(),
            active(at(2, 0))
        );

        let waits =
            json!({"until": null, "reason": "human_review", "since": "1970-01-01T01:00:00Z"});
        let seen = standing_in(&snapshot(json!({"state": "active"}), waits)).unwrap();
        assert_eq!(
            seen.waiting,
            Some(Waiting {
                reason: "human_review".to_owned(),
                since: at(1, 0),
                until: None
            })
        );

        let halted = |reason: Value| {
            let status =
                json!({"state": "halted", "since": "1970-01-01T01:00:00Z", "reason": reason});
            standing_in(&snapshot(status, Value::Null))
                .unwrap()
                .standing
        };
        assert_eq!(
            halted(json!({"kind": "breaker", "consecutive_failures": 3})),
            Standing::Halted {
                since: Some(at(1, 0)),
                why: "circuit breaker, after 3 failed iterations in a row".to_owned()
            }
        );
        // A person who halts a campaign knows that it is halted.
        assert_eq!(
            halted(json!({"kind": "operator", "note": "enough"})),
            Standing::Paused
        );
        // A reason from a later version is still a halt.
        assert!(matches!(
            halted(json!({"kind": "new"})),
            Standing::Halted { .. }
        ));

        let paused = json!({"state": "paused", "reason": "r", "since": "1970-01-01T01:00:00Z"});
        assert_eq!(
            standing_in(&snapshot(paused, Value::Null))
                .unwrap()
                .standing,
            Standing::Paused
        );
        assert!(standing_in(&json!({"format": 2})).is_err());
        assert!(standing_in(&snapshot(json!({"state": "odd"}), Value::Null)).is_err());
    }

    #[test]
    fn an_iteration_that_waits_beside_others_is_no_wait_of_the_campaign() {
        let seen = |lanes: u32, open: Value, waits: Value| {
            standing_in(&json!({"format": 1, "state": {
                "status": {"state": "active"}, "wait": null, "lanes": lanes, "open": open,
                "waits": waits, "last_event_at": "1970-01-01T02:00:00Z",
            }}))
            .unwrap()
        };
        let wait = |reason: &str| json!({"until": null, "reason": reason, "since": "1970-01-01T01:00:00Z"});
        let review = json!({"1": wait("human_review")});

        // The only lane there is waits.
        let alone = seen(1, json!({}), review.clone());
        assert!(alone.waiting.is_some() && alone.held_up.is_none());

        // The other lane has work, or could have.
        for open in [json!({"2": {}}), json!({})] {
            let beside = seen(2, open, review.clone());
            assert_eq!(beside.waiting, None);
            assert_eq!(beside.held_up.as_ref().map(|(iter, _)| *iter), Some(1));
            // Nothing recorded for too long is reported all the same.
            let found = findings(&beside, LIMITS, at(9, 0));
            assert!(
                found[0].starts_with("nothing was recorded for 7h"),
                "{found:?}"
            );
            let found = findings(&beside, LIMITS, at(26, 0));
            assert!(
                found[0].starts_with("iteration 1 has waited for human_review since"),
                "{found:?}"
            );
        }

        // Every lane waits, and the campaign with them.
        let both = json!({"1": wait("human_review"), "2": wait("rate_limit")});
        assert!(seen(2, json!({"2": {}}), both).waiting.is_some());

        // Nothing is planned or merged while an undoing waits.
        let undoing = json!({"1": wait("revert_review")});
        assert!(seen(3, json!({"2": {}}), undoing).waiting.is_some());
    }

    #[test]
    fn lengths_of_time_are_said_the_way_a_person_would() {
        for (seconds, text) in [
            (30, "30s"),
            (45 * 60, "45m"),
            (6 * 3_600, "6h"),
            (7 * 3_600 + 12 * 60, "7h 12m"),
            (24 * 3_600, "1d"),
            (3 * 86_400 + 4 * 3_600 + 5 * 60, "3d 4h"),
        ] {
            assert_eq!(roughly(Duration::from_secs(seconds)), text);
        }
    }
}
