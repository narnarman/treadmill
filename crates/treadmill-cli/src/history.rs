//! `treadmill history` and `treadmill report`: what the journal says the
//! campaign did.
//!
//! Both read the journal from its first record, without a lock, and change
//! nothing. The state the engine works from keeps totals only; these two
//! commands keep what the totals are made of: one row for each iteration,
//! with when it ran, how it ended, why it failed and what it spent.
//!
//! Times are those the engine wrote into the records. An iteration that
//! sat through a pause, a wait or a dead engine took that long: the rows
//! say how long it was until the work was done, not how long a process
//! ran. The time processes ran is in the spending.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Serialize;
use treadmill_core::{
    Disposition, Event, FailureKind, HaltReason, IterationOutcome, Phase, PhaseOutcome, Timestamp,
    Usage, WAIT_REVERT, WAIT_REVIEW, parse_duration,
};

use crate::campaign::{Layout, read_anchor, replay_into};
use crate::checks::dollars;
use crate::commands::{Io, check_name, describe_halt, loss_warning, plural};
use crate::error::CliError;
use crate::watchdog::roughly;

/// How many iterations `history` shows when the command line does not say.
pub(crate) const DEFAULT_LAST: u64 = 20;

/// The step whose result names the backlog item an iteration took up.
const PLAN_STEP: &str = "plan.accept";

/// The step whose result names the change an iteration opened.
const CHANGE_STEP: &str = "build.change";

/// The steps whose result says why a change was not simply merged.
const DECIDING_STEPS: [&str; 4] = [
    "feedback.close",
    "feedback.comment",
    "feedback.revert.merge",
    "feedback.gave_up",
];

/// What the steps are called that judge one build each.
const CHECK_STEPS: &str = "build.check.";

/// What the steps are called that hold one call of the builder each.
const BUILDER_STEPS: &str = "build.agent.";

/// One run of a phase within an iteration.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct PhaseRow {
    pub(crate) phase: Phase,
    pub(crate) attempt: u32,
    pub(crate) started_at: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) finished_at: Option<Timestamp>,
    /// From start to finish, in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) took_ms: Option<u64>,
    /// How often an engine picked the phase up again after it was
    /// interrupted.
    pub(crate) resumed: u32,
    /// `None` while the phase is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) passed: Option<bool>,
    pub(crate) spent: Usage,
}

/// Why an iteration did not get through a phase.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Failure {
    pub(crate) phase: Phase,
    pub(crate) reason: FailureKind,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) detail: String,
}

/// One iteration, as the journal tells it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Row {
    pub(crate) iter: u64,
    pub(crate) started_at: Timestamp,
    /// `None` while the iteration is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) finished_at: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) took_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) outcome: Option<IterationOutcome>,
    /// What became of the change, when the iteration opened one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) change: Option<Disposition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) change_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) item: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    /// The last failed phase. An iteration can fail a phase and still be
    /// merged, when a later attempt passed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) failure: Option<Failure>,
    /// Why the change was closed or left to a person, in the engine's
    /// words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) decided: Option<String>,
    /// What a person made of the change that was left to them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) by_a_person: Option<Disposition>,
    /// How many builds were sent back to the builder.
    pub(crate) sent_back: u32,
    /// How the builder's last call ended, when it did not run to its end.
    /// What such a call left is judged like any other work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cut_short: Option<String>,
    pub(crate) spent: Usage,
    /// True when part of the spending is an estimate.
    pub(crate) estimated: bool,
    pub(crate) phases: Vec<PhaseRow>,
}

/// One stretch of waiting.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Wait {
    /// The iteration that waited, while others could go on. Absent when
    /// the campaign did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) iter: Option<u64>,
    pub(crate) reason: String,
    pub(crate) since: Timestamp,
    /// `None` while the campaign still waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ended_at: Option<Timestamp>,
}

/// One charge, kept so that a report can sum those of a period.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Charge {
    at: Timestamp,
    phase: Option<Phase>,
    usage: Usage,
    estimated: bool,
}

/// Everything the two commands show, folded from the records in order.
#[derive(Debug, Default)]
pub(crate) struct Chronicle {
    pub(crate) campaign: Option<String>,
    pub(crate) rows: Vec<Row>,
    pub(crate) waits: Vec<Wait>,
    pub(crate) halts: Vec<(Timestamp, HaltReason)>,
    charges: Vec<Charge>,
    pub(crate) first_at: Option<Timestamp>,
    pub(crate) last_at: Option<Timestamp>,
}

fn millis_between(from: Timestamp, to: Timestamp) -> u64 {
    u64::try_from(to.as_micros().saturating_sub(from.as_micros()) / 1000).unwrap_or(0)
}

impl Chronicle {
    fn row(&mut self, iter: u64) -> Option<&mut Row> {
        self.rows.iter_mut().rev().find(|row| row.iter == iter)
    }

    fn open_phase(&mut self, iter: u64, phase: Phase) -> Option<&mut PhaseRow> {
        self.row(iter)?
            .phases
            .iter_mut()
            .rev()
            .find(|run| run.phase == phase && run.finished_at.is_none())
    }

    /// The iteration that was started last.
    fn last_iter(&self) -> Option<u64> {
        self.rows.last().map(|row| row.iter)
    }

    /// The wait of the iteration `iter`, or of the campaign, that has not
    /// ended.
    fn open_wait(&mut self, iter: Option<u64>) -> Option<&mut Wait> {
        self.waits
            .iter_mut()
            .rev()
            .find(|wait| wait.iter == iter && wait.ended_at.is_none())
    }

    /// Takes the next record. Records that say nothing these commands show
    /// are passed over, and so is one that names an iteration the journal
    /// never started: whether the journal is sound is `ledger verify`'s
    /// question, not this one's.
    pub(crate) fn take(&mut self, at: Timestamp, event: &Event) {
        self.first_at.get_or_insert(at);
        self.last_at = Some(at);
        match event {
            Event::CampaignCreated { name, .. } => self.campaign = Some(name.clone()),
            Event::CampaignHalted { reason } => self.halts.push((at, reason.clone())),
            Event::IterationStarted { iter } => self.rows.push(Row {
                iter: *iter,
                started_at: at,
                finished_at: None,
                took_ms: None,
                outcome: None,
                change: None,
                change_url: None,
                item: None,
                title: None,
                failure: None,
                decided: None,
                by_a_person: None,
                sent_back: 0,
                cut_short: None,
                spent: Usage::ZERO,
                estimated: false,
                phases: Vec::new(),
            }),
            Event::PhaseStarted {
                iter,
                phase,
                attempt,
            } => {
                if let Some(row) = self.row(*iter) {
                    row.phases.push(PhaseRow {
                        phase: *phase,
                        attempt: *attempt,
                        started_at: at,
                        finished_at: None,
                        took_ms: None,
                        resumed: 0,
                        passed: None,
                        spent: Usage::ZERO,
                    });
                }
            }
            Event::PhaseResumed {
                iter,
                phase,
                attempt,
                ..
            } => {
                if let Some(run) = self.open_phase(*iter, *phase) {
                    // A phase found open without a word of explanation
                    // is taken up as a new attempt.
                    run.attempt = *attempt;
                    run.resumed = run.resumed.saturating_add(1);
                }
            }
            Event::PhaseFinished {
                iter,
                phase,
                outcome,
            } => {
                if let Some(run) = self.open_phase(*iter, *phase) {
                    run.finished_at = Some(at);
                    run.took_ms = Some(millis_between(run.started_at, at));
                    run.passed = Some(outcome.passed());
                }
                if let PhaseOutcome::Failed { reason, detail } = outcome
                    && let Some(row) = self.row(*iter)
                {
                    row.failure = Some(Failure {
                        phase: *phase,
                        reason: *reason,
                        detail: detail.clone(),
                    });
                }
            }
            Event::StepDone { iter, key, result } => {
                let text = |name: &str| {
                    result
                        .get(name)
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                };
                if let Some(row) = self.row(*iter) {
                    if key == PLAN_STEP {
                        row.item = text("item");
                        row.title = text("title");
                    } else if key == CHANGE_STEP {
                        row.change_url = text("url");
                    } else if DECIDING_STEPS.contains(&key.as_str()) {
                        row.decided = text("reason").or(row.decided.take());
                    } else if key.starts_with(CHECK_STEPS)
                        && text("verdict").is_some_and(|verdict| verdict != "pass")
                    {
                        row.sent_back = row.sent_back.saturating_add(1);
                    } else if key.starts_with(BUILDER_STEPS) {
                        row.cut_short = text("status").filter(|status| status != "completed");
                    }
                }
            }
            Event::ChangeDisposed { iter, disposition } => {
                if let Some(row) = self.row(*iter) {
                    row.change = Some(*disposition);
                }
            }
            Event::IterationFinished { iter, outcome } => {
                if let Some(row) = self.row(*iter) {
                    row.finished_at = Some(at);
                    row.took_ms = Some(millis_between(row.started_at, at));
                    row.outcome = Some(*outcome);
                }
            }
            Event::BudgetCharged {
                iter,
                phase,
                usage,
                estimated,
                ..
            } => {
                self.charges.push(Charge {
                    at,
                    phase: *phase,
                    usage: *usage,
                    estimated: *estimated,
                });
                if let Some(row) = iter.and_then(|iter| self.row(iter)) {
                    row.spent = row.spent.saturating_add(*usage);
                    row.estimated |= *estimated;
                    if let Some(run) = phase.and_then(|phase| {
                        row.phases.iter_mut().rev().find(|run| run.phase == phase)
                    }) {
                        run.spent = run.spent.saturating_add(*usage);
                    }
                }
            }
            Event::WaitSet { reason, iter, .. } => {
                // Engines that worked on one thing at a time did not say
                // whose wait for a person it was. The state takes it for
                // the last iteration's, and so the record that ends it may
                // have a number.
                let iter = iter.or_else(|| {
                    (reason == WAIT_REVIEW || reason == WAIT_REVERT)
                        .then(|| self.last_iter())
                        .flatten()
                });
                // A wait that is set again for the same thing goes on.
                let open = self.open_wait(iter);
                if open.as_ref().is_none_or(|wait| wait.reason != *reason) {
                    if let Some(wait) = open {
                        wait.ended_at = Some(at);
                    }
                    self.waits.push(Wait {
                        iter,
                        reason: reason.clone(),
                        since: at,
                        ended_at: None,
                    });
                }
            }
            Event::WaitCleared { iter, change } => {
                if let (Some(iter), Some(change)) = (iter, change)
                    && let Some(row) = self.row(*iter)
                {
                    row.by_a_person = Some(*change);
                }
                let iter = match iter {
                    None if self.open_wait(None).is_none() => self.last_iter(),
                    iter => *iter,
                };
                if let Some(wait) = self.open_wait(iter) {
                    wait.ended_at = Some(at);
                }
            }
            _ => {}
        }
    }
}

/// Reads the whole journal into a chronicle. Fails as `status` does when
/// the journal does not replay, so a row is never shown from records the
/// engine itself would refuse.
///
/// Also says, as `status` does, when the journal no longer has a record
/// the snapshot knows was acknowledged: what is shown is then not all the
/// campaign did, and must not pass for it.
pub(crate) fn read(
    layout: &Layout,
    expected: Option<&str>,
    io: &mut Io<'_>,
) -> Result<(Chronicle, Vec<String>), CliError> {
    layout.require_existing()?;
    let mut warnings = Vec::new();
    // Snapshot first, journal second: the journal is then at least as new.
    let anchor = match read_anchor(&layout.snapshot_path()) {
        Ok(anchor) => anchor,
        Err(error) => {
            warnings.push(format!("{error}; the lost-record check is skipped"));
            None
        }
    };
    let mut chronicle = Chronicle::default();
    let mut state = treadmill_core::CampaignState::new();
    let mut hash_at_anchor = None;
    let scanned = {
        let mut replay = replay_into(&mut state);
        treadmill_ledger::scan(&layout.ledger_dir(), |record| {
            if anchor.is_some_and(|anchor| anchor.seq == record.seq) {
                hash_at_anchor = Some(record.hash);
            }
            replay(record)?;
            let at = Timestamp::parse_rfc3339(&record.ts)?;
            let event = Event::from_parts(&record.kind, record.data.clone())?;
            chronicle.take(at, &event);
            Ok(())
        })?
    };
    warnings.extend(loss_warning(anchor, &scanned, hash_at_anchor));
    for warning in &warnings {
        io.note(format_args!("warning: {warning}"));
    }
    if state.campaign.is_none() {
        return Err(CliError::NotAllowed(format!(
            "no campaign has been created in {}; create one with `treadmill init`",
            layout.root().display()
        )));
    }
    check_name(&state, expected)?;
    Ok((chronicle, warnings))
}

/// `2026-12-24 07:30`, in UTC.
fn minute(at: Timestamp) -> String {
    let text = at.to_rfc3339();
    text.get(..16).unwrap_or(&text).replace('T', " ")
}

/// `1.2M`, `15k`, `980`.
pub(crate) fn count(value: u64) -> String {
    match value {
        0..1_000 => value.to_string(),
        // Rounded, and so is the place where the next form begins.
        1_000..9_950 => {
            let tenths = value.saturating_add(50) / 100;
            format!("{}.{}k", tenths / 10, tenths % 10)
        }
        9_950..999_500 => format!("{}k", value.saturating_add(500) / 1_000),
        _ => {
            let tenths = value.saturating_add(50_000) / 100_000;
            format!("{}.{}M", tenths / 10, tenths % 10)
        }
    }
}

/// The smallest unit [`roughly`] shows for a length, in milliseconds.
const fn shown_unit(millis: u64) -> u64 {
    match millis {
        0..60_000 => 1_000,
        60_000..86_400_000 => 60_000,
        _ => 3_600_000,
    }
}

/// A length, rounded to what is shown of it.
fn took(millis: u64) -> String {
    let unit = shown_unit(millis);
    let units = millis.saturating_add(unit / 2) / unit;
    roughly(Duration::from_millis(units.saturating_mul(unit)))
}

/// A length for a sentence that says "within": never less than it was.
fn took_at_most(millis: u64) -> String {
    let unit = shown_unit(millis);
    roughly(Duration::from_millis(
        millis.div_ceil(unit).saturating_mul(unit),
    ))
}

/// What the calls cost. A model that nobody named a price for is not free.
fn cost(usage: &Usage, micros: u64) -> String {
    if usage.cost_micros == 0 && usage.tokens() > 0 {
        "no cost reported".to_owned()
    } else {
        dollars(micros)
    }
}

/// What was spent, shortest form: only what is not zero.
fn spent(usage: &Usage, estimated: bool) -> String {
    let mut parts = Vec::new();
    if usage.cost_micros > 0 {
        parts.push(dollars(usage.cost_micros));
    }
    if usage.tokens() > 0 {
        parts.push(format!("{} tokens", count(usage.tokens())));
    }
    if usage.agent_runs > 0 {
        parts.push(plural(usage.agent_runs, "agent run", "agent runs"));
    }
    if parts.is_empty() {
        return "-".to_owned();
    }
    let mark = if estimated { " (estimated)" } else { "" };
    format!("{}{mark}", parts.join(", "))
}

fn snake(value: &impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// One line saying why the iteration did not end merged, or nothing.
fn why(row: &Row) -> Option<String> {
    if row.outcome == Some(IterationOutcome::Merged) {
        return None;
    }
    let Some(failure) = &row.failure else {
        return row.decided.clone();
    };
    let first_line = failure.detail.lines().next().unwrap_or("").trim();
    let detail = if first_line.is_empty() {
        String::new()
    } else {
        format!(": {first_line}")
    };
    Some(format!(
        "{} failed, {}{detail}",
        failure.phase,
        snake(&failure.reason)
    ))
}

fn what(row: &Row) -> String {
    match (&row.item, &row.title) {
        (Some(item), Some(title)) => format!("{item}: {title}"),
        (Some(item), None) => item.clone(),
        (None, Some(title)) => title.clone(),
        (None, None) => "(nothing was planned)".to_owned(),
    }
}

/// What a person made of the change, as a word: `merged` or `closed`. For
/// a merge the engine wanted undone, `reverted`.
fn by_a_person(row: &Row) -> Option<String> {
    row.by_a_person.map(|change| snake(&change))
}

fn ended(row: &Row) -> String {
    match row.outcome {
        Some(outcome) => match by_a_person(row) {
            Some(change) => format!("{}, then {change}", outcome.as_str()),
            None => outcome.as_str().to_owned(),
        },
        None => match row.phases.last() {
            Some(run) if run.finished_at.is_none() => format!("open, in {}", run.phase),
            _ => "open".to_owned(),
        },
    }
}

/// `treadmill history`.
pub(crate) fn history(
    layout: &Layout,
    expected: Option<&str>,
    last: u64,
    only: Option<u64>,
    as_json: bool,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let (chronicle, warnings) = read(layout, expected, io)?;
    if let Some(iter) = only {
        let Some(row) = chronicle.rows.iter().rev().find(|row| row.iter == iter) else {
            return Err(CliError::NotAllowed(format!(
                "the journal has no iteration {iter}; it has {}",
                plural(chronicle.rows.len() as u64, "iteration", "iterations")
            )));
        };
        return if as_json {
            io.json(row)
        } else {
            render_one(row, io)
        };
    }
    let skip = match usize::try_from(last) {
        Ok(0) | Err(_) => 0,
        Ok(last) => chronicle.rows.len().saturating_sub(last),
    };
    let rows = &chronicle.rows[skip..];
    if as_json {
        return io.json(&serde_json::json!({
            "campaign": chronicle.campaign,
            "iterations": chronicle.rows.len(),
            "rows": rows,
            "warnings": warnings,
        }));
    }
    if rows.is_empty() {
        return io.say(format_args!("no iteration has started yet"));
    }
    if skip > 0 {
        io.say(format_args!(
            "the last {} of {} iterations (--last 0 shows all), times in UTC",
            rows.len(),
            chronicle.rows.len()
        ))?;
    } else {
        io.say(format_args!(
            "{}, times in UTC",
            plural(rows.len() as u64, "iteration", "iterations")
        ))?;
    }
    let width = rows
        .iter()
        .map(|row| ended(row).len())
        .max()
        .unwrap_or(0)
        .max(6);
    for row in rows {
        io.say(format_args!(
            "{:>5}  {}  {:>7}  {:<width$}  {}",
            row.iter,
            minute(row.started_at),
            row.took_ms.map_or_else(|| "-".to_owned(), took),
            ended(row),
            what(row),
        ))?;
        let mut second = Vec::new();
        if let Some(why) = why(row) {
            second.push(why);
        }
        // Where the build failed, the reason says it already.
        if let Some(status) = &row.cut_short
            && row
                .failure
                .as_ref()
                .is_none_or(|it| it.phase != Phase::Build)
        {
            second.push(format!("the builder's last call ended as {status}"));
        }
        let resumed: u32 = row.phases.iter().map(|run| run.resumed).sum();
        if resumed > 0 {
            second.push(format!(
                "picked up again {}",
                plural(u64::from(resumed), "time", "times")
            ));
        }
        if !row.spent.is_zero() {
            second.push(format!("spent {}", spent(&row.spent, row.estimated)));
        }
        if !second.is_empty() {
            io.say(format_args!("{:>5}  {}", "", second.join("; ")))?;
        }
    }
    Ok(())
}

fn render_one(row: &Row, io: &mut Io<'_>) -> Result<(), CliError> {
    io.say(format_args!("iteration {}: {}", row.iter, ended(row)))?;
    io.say(format_args!("  what:     {}", what(row)))?;
    io.say(format_args!("  started:  {} UTC", minute(row.started_at)))?;
    if let (Some(at), Some(millis)) = (row.finished_at, row.took_ms) {
        io.say(format_args!(
            "  finished: {} UTC, after {}",
            minute(at),
            took(millis)
        ))?;
    }
    if let Some(change) = row.change {
        let url = row
            .change_url
            .as_ref()
            .map_or_else(String::new, |url| format!(" ({url})"));
        io.say(format_args!("  change:   {}{url}", snake(&change)))?;
    } else if let Some(url) = &row.change_url {
        io.say(format_args!("  change:   open ({url})"))?;
    }
    if let Some(failure) = &row.failure {
        io.say(format_args!(
            "  failed:   {}, {}",
            failure.phase,
            snake(&failure.reason)
        ))?;
        for line in failure
            .detail
            .lines()
            .filter(|line| !line.trim().is_empty())
        {
            io.say(format_args!("            {line}"))?;
        }
    }
    // Where a phase failed the change was closed for that, and the reason
    // is the same.
    if row.failure.is_none()
        && let Some(decided) = &row.decided
    {
        io.say(format_args!("  decided:  {decided}"))?;
    }
    if let Some(change) = by_a_person(row) {
        io.say(format_args!("  after:    a person decided: {change}"))?;
    }
    if row.sent_back > 0 {
        io.say(format_args!(
            "  again:    {} sent back to the builder",
            plural(u64::from(row.sent_back), "build was", "builds were")
        ))?;
    }
    if let Some(status) = &row.cut_short {
        io.say(format_args!(
            "  cut off:  the builder's last call ended as {status}; what it left was judged"
        ))?;
    }
    io.say(format_args!(
        "  spent:    {}",
        spent(&row.spent, row.estimated)
    ))?;
    if !row.phases.is_empty() {
        io.say(format_args!("  phases:"))?;
    }
    for run in &row.phases {
        let how = match run.passed {
            Some(true) => "passed",
            Some(false) => "failed",
            None => "open",
        };
        let again = if run.resumed > 0 {
            format!(
                ", picked up again {}",
                plural(u64::from(run.resumed), "time", "times")
            )
        } else {
            String::new()
        };
        io.say(format_args!(
            "    {:<10} attempt {}  {:>7}  {how}{again}; {}",
            run.phase.to_string(),
            run.attempt,
            run.took_ms.map_or_else(|| "-".to_owned(), took),
            spent(&run.spent, false),
        ))?;
    }
    Ok(())
}

/// The spread of a set of lengths, in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Spread {
    pub(crate) count: u64,
    pub(crate) shortest_ms: u64,
    pub(crate) median_ms: u64,
    /// Nine in ten were no longer than this.
    pub(crate) p90_ms: u64,
    pub(crate) longest_ms: u64,
}

impl Spread {
    /// Nearest-rank percentiles: each value is one that was measured.
    pub(crate) fn of(mut lengths: Vec<u64>) -> Option<Self> {
        lengths.sort_unstable();
        let rank = |percent: usize| {
            let at = (lengths.len() * percent).div_ceil(100).max(1) - 1;
            lengths.get(at).copied()
        };
        Some(Self {
            count: lengths.len() as u64,
            shortest_ms: *lengths.first()?,
            median_ms: rank(50)?,
            p90_ms: rank(90)?,
            longest_ms: *lengths.last()?,
        })
    }

    fn line(&self) -> String {
        format!(
            "median {}, nine in ten within {}, shortest {}, longest {}",
            took(self.median_ms),
            took_at_most(self.p90_ms),
            took(self.shortest_ms),
            took(self.longest_ms)
        )
    }
}

/// What `treadmill report` says about a period.
#[derive(Debug, Serialize)]
pub(crate) struct Report {
    pub(crate) campaign: Option<String>,
    /// The start of the period. `None` when it is the whole journal.
    pub(crate) since: Option<Timestamp>,
    pub(crate) until: Timestamp,
    /// Iterations that finished in the period.
    pub(crate) finished: u64,
    /// How they ended, by outcome. Outcomes that did not happen are left
    /// out.
    pub(crate) outcomes: BTreeMap<String, u64>,
    /// What people have made of the escalated ones among them so far.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) escalated: BTreeMap<String, u64>,
    /// Why those that were not merged failed: phase, reason, how many.
    pub(crate) failures: Vec<(Phase, FailureKind, u64)>,
    /// Iterations that are open at the end of the period.
    pub(crate) open: u64,
    /// Everything charged in the period, inside iterations or not.
    pub(crate) spent: Usage,
    pub(crate) estimated: bool,
    pub(crate) spent_by_phase: BTreeMap<String, Usage>,
    /// How long the finished iterations took, start to finish.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) iteration_took: Option<Spread>,
    /// How long the runs of each phase took that finished in the period.
    pub(crate) phase_took: BTreeMap<String, Spread>,
    /// Waiting that overlapped the period: reason, how often, how long
    /// within the period in milliseconds.
    pub(crate) waits: Vec<(String, u64, u64)>,
    /// How often the engine halted the campaign in the period.
    pub(crate) halts: u64,
    /// What makes the report less than the whole truth, such as records
    /// lost from the journal.
    pub(crate) warnings: Vec<String>,
}

impl Report {
    pub(crate) fn of(chronicle: &Chronicle, since: Option<Timestamp>, until: Timestamp) -> Self {
        let within = |at: Timestamp| since.is_none_or(|since| at >= since) && at <= until;
        let finished: Vec<&Row> = chronicle
            .rows
            .iter()
            .filter(|row| row.finished_at.is_some_and(within))
            .collect();

        let mut outcomes = BTreeMap::new();
        let mut escalated = BTreeMap::new();
        let mut failures: Vec<(Phase, FailureKind, u64)> = Vec::new();
        for row in &finished {
            let Some(outcome) = row.outcome else { continue };
            *outcomes.entry(outcome.as_str().to_owned()).or_insert(0) += 1;
            if outcome == IterationOutcome::Escalated
                && let Some(change) = by_a_person(row)
            {
                *escalated.entry(change).or_insert(0) += 1;
            }
            if outcome != IterationOutcome::Merged
                && let Some(failure) = &row.failure
            {
                match failures
                    .iter_mut()
                    .find(|(phase, reason, _)| *phase == failure.phase && *reason == failure.reason)
                {
                    Some((_, _, times)) => *times += 1,
                    None => failures.push((failure.phase, failure.reason, 1)),
                }
            }
        }
        // Most frequent first; the order they were first seen breaks ties.
        failures.sort_by_key(|(_, _, times)| std::cmp::Reverse(*times));

        let mut spent = Usage::ZERO;
        let mut estimated = false;
        let mut spent_by_phase: BTreeMap<String, Usage> = BTreeMap::new();
        for charge in chronicle.charges.iter().filter(|charge| within(charge.at)) {
            spent = spent.saturating_add(charge.usage);
            estimated |= charge.estimated;
            if let Some(phase) = charge.phase {
                let sum = spent_by_phase.entry(phase.to_string()).or_default();
                *sum = sum.saturating_add(charge.usage);
            }
        }

        let mut phase_lengths: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for run in chronicle.rows.iter().flat_map(|row| &row.phases) {
            if let (Some(at), Some(millis)) = (run.finished_at, run.took_ms)
                && within(at)
            {
                phase_lengths
                    .entry(run.phase.to_string())
                    .or_default()
                    .push(millis);
            }
        }

        let mut waits: Vec<(String, u64, u64)> = Vec::new();
        for wait in &chronicle.waits {
            let from = since.map_or(wait.since, |since| wait.since.max(since));
            let to = wait.ended_at.map_or(until, |ended| ended.min(until));
            if to < from || wait.since > until {
                continue;
            }
            let millis = millis_between(from, to);
            match waits
                .iter_mut()
                .find(|(reason, _, _)| *reason == wait.reason)
            {
                Some((_, times, total)) => {
                    *times += 1;
                    *total = total.saturating_add(millis);
                }
                None => waits.push((wait.reason.clone(), 1, millis)),
            }
        }

        Self {
            campaign: chronicle.campaign.clone(),
            since,
            until,
            finished: finished.len() as u64,
            outcomes,
            escalated,
            failures,
            open: chronicle
                .rows
                .iter()
                .filter(|row| {
                    row.started_at <= until && row.finished_at.is_none_or(|at| at > until)
                })
                .count() as u64,
            spent,
            estimated,
            spent_by_phase,
            iteration_took: Spread::of(finished.iter().filter_map(|row| row.took_ms).collect()),
            phase_took: phase_lengths
                .into_iter()
                .filter_map(|(phase, lengths)| Some((phase, Spread::of(lengths)?)))
                .collect(),
            waits,
            halts: chronicle
                .halts
                .iter()
                .filter(|(at, reason)| {
                    within(*at) && !matches!(reason, HaltReason::Operator { .. })
                })
                .count() as u64,
            warnings: Vec::new(),
        }
    }
}

/// ` (a person has merged 2, closed 1)`, or nothing when nobody has decided
/// about an escalated change yet.
pub(crate) fn decided_since(merged: u64, closed: u64, undone: u64) -> String {
    let parts: Vec<String> = [("merged", merged), ("closed", closed), ("undone", undone)]
        .into_iter()
        .filter(|(_, times)| *times > 0)
        .map(|(what, times)| format!("{what} {times}"))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" (a person has {})", parts.join(", "))
    }
}

fn usage_line(usage: &Usage, estimated: bool) -> String {
    let mark = if estimated {
        " (part of it estimated)"
    } else {
        ""
    };
    format!(
        "{} of process time, {} tokens in, {} out, {}, {}{mark}",
        took(usage.wall_clock_ms),
        count(usage.tokens_in),
        count(usage.tokens_out),
        cost(usage, usage.cost_micros),
        plural(usage.agent_runs, "agent run", "agent runs"),
    )
}

/// The lines that say how long things took. Phases are shown also when
/// no iteration finished in the period: a long iteration has phases that
/// did.
fn took_lines(report: &Report) -> Vec<String> {
    let mut lines = Vec::new();
    match &report.iteration_took {
        Some(spread) => lines.push(format!(
            "how long an iteration took, start to finish: {}",
            spread.line()
        )),
        None if report.phase_took.is_empty() => return lines,
        None => lines.push("how long a phase took (no iteration finished):".to_owned()),
    }
    for (phase, spread) in &report.phase_took {
        lines.push(format!(
            "  {phase:<10} {} ({})",
            spread.line(),
            plural(spread.count, "run", "runs")
        ));
    }
    lines
}

/// `treadmill report`.
pub(crate) fn report(
    layout: &Layout,
    expected: Option<&str>,
    since: Option<&str>,
    as_json: bool,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let length = since
        .map(|text| {
            parse_duration(text).map_err(|error| CliError::Usage(format!("--since: {error}")))
        })
        .transpose()?;
    let (chronicle, warnings) = read(layout, expected, io)?;
    let start = length.map(|length| {
        let micros = i64::try_from(length.as_micros()).unwrap_or(i64::MAX);
        Timestamp::from_micros(now.as_micros().saturating_sub(micros)).unwrap_or(Timestamp::MIN)
    });
    let mut report = Report::of(&chronicle, start, now);
    report.warnings = warnings;
    if as_json {
        return io.json(&report);
    }

    let name = report.campaign.as_deref().unwrap_or("?");
    match (start, chronicle.first_at) {
        (Some(start), _) => io.say(format_args!(
            "campaign {name}, {} to {} UTC",
            minute(start),
            minute(now)
        ))?,
        (None, Some(first)) => io.say(format_args!(
            "campaign {name}, all of it: {} to {} UTC",
            minute(first),
            minute(now)
        ))?,
        (None, None) => io.say(format_args!("campaign {name}"))?,
    }

    io.say(format_args!(""))?;
    io.say(format_args!(
        "finished: {}{}",
        plural(report.finished, "iteration", "iterations"),
        if report.open > 0 {
            format!(" ({} open)", report.open)
        } else {
            String::new()
        }
    ))?;
    for (outcome, times) in &report.outcomes {
        let decided = if outcome == IterationOutcome::Escalated.as_str() {
            let times = |change: &str| report.escalated.get(change).copied().unwrap_or(0);
            decided_since(times("merged"), times("closed"), times("reverted"))
        } else {
            String::new()
        };
        io.say(format_args!(
            "  {outcome:<10} {times:>5}  {:>3}%{decided}",
            (times * 100 + report.finished / 2) / report.finished.max(1)
        ))?;
    }
    if !report.failures.is_empty() {
        io.say(format_args!(""))?;
        io.say(format_args!("why the ones that were not merged failed:"))?;
        for (phase, reason, times) in &report.failures {
            io.say(format_args!(
                "  {:<10} {:<18} {times:>5}",
                phase.to_string(),
                snake(reason)
            ))?;
        }
    }

    io.say(format_args!(""))?;
    io.say(format_args!(
        "spent: {}",
        usage_line(&report.spent, report.estimated)
    ))?;
    // A change a person took is in the base branch like any other.
    let merged = report.outcomes.get("merged").copied().unwrap_or(0)
        + report.escalated.get("merged").copied().unwrap_or(0);
    if merged > 0 && !report.spent.is_zero() {
        io.say(format_args!(
            "  for each merged change: {} of process time, {} tokens, {}",
            took(report.spent.wall_clock_ms / merged),
            count(report.spent.tokens() / merged),
            cost(&report.spent, report.spent.cost_micros / merged),
        ))?;
    }
    for (phase, usage) in &report.spent_by_phase {
        io.say(format_args!("  {phase:<10} {}", usage_line(usage, false)))?;
    }

    let lengths = took_lines(&report);
    if !lengths.is_empty() {
        io.say(format_args!(""))?;
    }
    for line in lengths {
        io.say(format_args!("{line}"))?;
    }

    if !report.waits.is_empty() {
        io.say(format_args!(""))?;
        io.say(format_args!("waited:"))?;
        for (reason, times, millis) in &report.waits {
            io.say(format_args!(
                "  {reason}: {}, {} in all",
                plural(*times, "time", "times"),
                took(*millis)
            ))?;
        }
    }
    if report.halts > 0 {
        io.say(format_args!(""))?;
        io.say(format_args!(
            "the engine halted the campaign {}; the last time: {}",
            plural(report.halts, "time", "times"),
            chronicle
                .halts
                .iter()
                .rev()
                .find(|(_, reason)| !matches!(reason, HaltReason::Operator { .. }))
                .map_or_else(String::new, |(_, reason)| describe_halt(reason))
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(minutes: i64) -> Timestamp {
        Timestamp::from_micros(1_800_000_000_000_000 + minutes * 60_000_000).unwrap()
    }

    fn charge(iter: u64, phase: Phase, cost_micros: u64, tokens_in: u64) -> Event {
        Event::BudgetCharged {
            iter: Some(iter),
            phase: Some(phase),
            usage: Usage {
                wall_clock_ms: 60_000,
                tokens_in,
                cost_micros,
                agent_runs: 1,
                ..Usage::ZERO
            },
            estimated: false,
            source: "plan.agent".into(),
        }
    }

    /// Iteration 1 is merged after 30 minutes; iteration 2 fails its build
    /// after 10; iteration 3 is open.
    fn chronicle() -> Chronicle {
        let mut told = Chronicle::default();
        let mut tell = |minutes: i64, event: Event| told.take(at(minutes), &event);
        tell(
            0,
            Event::CampaignCreated {
                name: "demo".into(),
                mission: "m".into(),
            },
        );
        tell(1, Event::IterationStarted { iter: 1 });
        tell(
            1,
            Event::PhaseStarted {
                iter: 1,
                phase: Phase::Plan,
                attempt: 1,
            },
        );
        tell(2, charge(1, Phase::Plan, 250_000, 12_000));
        tell(
            3,
            Event::StepDone {
                iter: 1,
                key: PLAN_STEP.into(),
                result: json!({"item": "T-1", "title": "Add a parser"}),
            },
        );
        tell(
            5,
            Event::PhaseFinished {
                iter: 1,
                phase: Phase::Plan,
                outcome: PhaseOutcome::Passed,
            },
        );
        tell(
            5,
            Event::PhaseStarted {
                iter: 1,
                phase: Phase::Build,
                attempt: 1,
            },
        );
        tell(
            9,
            Event::PhaseResumed {
                iter: 1,
                phase: Phase::Build,
                attempt: 2,
                cause: "the engine was gone".into(),
            },
        );
        tell(
            25,
            Event::PhaseFinished {
                iter: 1,
                phase: Phase::Build,
                outcome: PhaseOutcome::Passed,
            },
        );
        tell(
            30,
            Event::ChangeDisposed {
                iter: 1,
                disposition: Disposition::Merged,
            },
        );
        tell(
            31,
            Event::IterationFinished {
                iter: 1,
                outcome: IterationOutcome::Merged,
            },
        );
        tell(
            32,
            Event::WaitSet {
                until: Some(at(52)),
                reason: "rate_limited".into(),
                iter: None,
            },
        );
        tell(
            40,
            Event::WaitSet {
                until: Some(at(52)),
                reason: "rate_limited".into(),
                iter: None,
            },
        );
        tell(
            52,
            Event::WaitCleared {
                iter: None,
                change: None,
            },
        );
        tell(60, Event::IterationStarted { iter: 2 });
        tell(
            60,
            Event::PhaseStarted {
                iter: 2,
                phase: Phase::Build,
                attempt: 1,
            },
        );
        tell(65, charge(2, Phase::Build, 500_000, 3_000));
        tell(
            70,
            Event::PhaseFinished {
                iter: 2,
                phase: Phase::Build,
                outcome: PhaseOutcome::Failed {
                    reason: FailureKind::GateFailed,
                    detail: "the gate `test` failed\nsecond line".into(),
                },
            },
        );
        tell(
            70,
            Event::IterationFinished {
                iter: 2,
                outcome: IterationOutcome::Rejected,
            },
        );
        tell(
            71,
            Event::CampaignHalted {
                reason: HaltReason::Breaker {
                    consecutive_failures: 1,
                },
            },
        );
        tell(80, Event::IterationStarted { iter: 3 });
        tell(
            80,
            Event::PhaseStarted {
                iter: 3,
                phase: Phase::Plan,
                attempt: 1,
            },
        );
        told
    }

    #[test]
    fn a_wait_for_a_person_without_a_number_ends_with_and_without_one() {
        // An engine that knew one lane wrote its beginning. Its end is that
        // engine's or, after an upgrade, that of one that says whose it is.
        for cleared in [None, Some(3)] {
            let mut told = Chronicle::default();
            told.take(at(0), &Event::IterationStarted { iter: 3 });
            told.take(
                at(5),
                &Event::WaitSet {
                    until: None,
                    reason: WAIT_REVIEW.to_owned(),
                    iter: None,
                },
            );
            told.take(
                at(9),
                &Event::WaitCleared {
                    iter: cleared,
                    change: None,
                },
            );
            assert_eq!(told.waits.len(), 1);
            assert_eq!(told.waits[0].iter, Some(3));
            assert_eq!(told.waits[0].ended_at, Some(at(9)), "{cleared:?}");
        }
    }

    #[test]
    fn iterations_that_wait_at_the_same_time_are_told_apart() {
        let mut told = Chronicle::default();
        let set = |iter: u64, reason: &str| Event::WaitSet {
            until: None,
            reason: reason.to_owned(),
            iter: Some(iter),
        };
        told.take(at(0), &set(1, "human_review"));
        told.take(at(5), &set(2, "rate_limit"));
        told.take(at(6), &set(1, "human_review"));
        told.take(
            at(15),
            &Event::WaitCleared {
                iter: Some(2),
                change: None,
            },
        );
        told.take(
            at(20),
            &Event::WaitCleared {
                iter: Some(1),
                change: None,
            },
        );
        let waits: Vec<_> = told
            .waits
            .iter()
            .map(|wait| (wait.iter, wait.since, wait.ended_at))
            .collect();
        assert_eq!(
            waits,
            [
                (Some(1), at(0), Some(at(20))),
                (Some(2), at(5), Some(at(15)))
            ]
        );
    }

    #[test]
    fn a_row_says_when_how_long_how_it_ended_and_what_it_cost() {
        let told = chronicle();
        assert_eq!(told.campaign.as_deref(), Some("demo"));
        let rows = &told.rows;
        assert_eq!(rows.len(), 3);

        assert_eq!(rows[0].outcome, Some(IterationOutcome::Merged));
        assert_eq!(rows[0].took_ms, Some(30 * 60_000));
        assert_eq!(rows[0].change, Some(Disposition::Merged));
        assert_eq!(what(&rows[0]), "T-1: Add a parser");
        assert_eq!(rows[0].spent.cost_micros, 250_000);
        assert_eq!(rows[0].phases.len(), 2);
        assert_eq!(rows[0].phases[0].took_ms, Some(4 * 60_000));
        assert_eq!(rows[0].phases[0].spent.tokens_in, 12_000);
        assert_eq!(rows[0].phases[1].resumed, 1);
        // The attempt is the one the phase was taken up again as.
        assert_eq!(
            (rows[0].phases[0].attempt, rows[0].phases[1].attempt),
            (1, 2)
        );
        assert_eq!(rows[0].phases[1].took_ms, Some(20 * 60_000));
        assert_eq!(why(&rows[0]), None);
        assert_eq!(
            spent(&rows[0].spent, false),
            "$0.25, 12k tokens, 1 agent run"
        );

        assert_eq!(ended(&rows[1]), "rejected");
        assert_eq!(
            why(&rows[1]).as_deref(),
            Some("build failed, gate_failed: the gate `test` failed")
        );
        assert_eq!(what(&rows[1]), "(nothing was planned)");

        assert_eq!(ended(&rows[2]), "open, in plan");
        assert_eq!(rows[2].took_ms, None);
        assert_eq!(spent(&rows[2].spent, false), "-");
    }

    #[test]
    fn a_failed_phase_does_not_explain_an_iteration_that_was_merged_after_all() {
        let mut told = chronicle();
        told.rows[0].failure = Some(Failure {
            phase: Phase::Experiment,
            reason: FailureKind::Regression,
            detail: String::new(),
        });
        assert_eq!(why(&told.rows[0]), None);
        let report = Report::of(&told, None, at(100));
        assert_eq!(
            report.failures,
            vec![(Phase::Build, FailureKind::GateFailed, 1)]
        );
    }

    #[test]
    fn a_wait_set_again_for_the_same_thing_is_one_wait() {
        let told = chronicle();
        assert_eq!(
            told.waits,
            vec![Wait {
                iter: None,
                reason: "rate_limited".into(),
                since: at(32),
                ended_at: Some(at(52)),
            }]
        );
    }

    #[test]
    fn a_report_counts_what_finished_and_was_charged_in_its_period() {
        let told = chronicle();

        let all = Report::of(&told, None, at(100));
        assert_eq!(all.finished, 2);
        assert_eq!(all.open, 1);
        assert_eq!(all.outcomes.get("merged"), Some(&1));
        assert_eq!(all.outcomes.get("rejected"), Some(&1));
        assert_eq!(all.outcomes.get("abandoned"), None);
        assert_eq!(all.spent.cost_micros, 750_000);
        assert_eq!(all.spent.agent_runs, 2);
        assert_eq!(all.spent_by_phase["plan"].cost_micros, 250_000);
        assert_eq!(all.spent_by_phase["build"].cost_micros, 500_000);
        assert_eq!(all.waits, vec![("rate_limited".to_owned(), 1, 20 * 60_000)]);
        assert_eq!(all.halts, 1);
        let spread = all.iteration_took.unwrap();
        assert_eq!(
            (spread.count, spread.shortest_ms, spread.longest_ms),
            (2, 10 * 60_000, 30 * 60_000)
        );
        assert_eq!(all.phase_took["build"].count, 2);

        // From minute 45 on: only the second iteration, only its charge,
        // and only the part of the wait that falls in the period.
        let late = Report::of(&told, Some(at(45)), at(100));
        assert_eq!(late.finished, 1);
        assert_eq!(late.outcomes.get("merged"), None);
        assert_eq!(late.spent.cost_micros, 500_000);
        assert_eq!(late.spent_by_phase.get("plan"), None);
        assert_eq!(late.waits, vec![("rate_limited".to_owned(), 1, 7 * 60_000)]);
        assert_eq!(late.phase_took["build"].count, 1);

        // Up to minute 50: the second iteration has not started, the first
        // is done, the wait still runs.
        let early = Report::of(&told, None, at(50));
        assert_eq!((early.finished, early.open, early.halts), (1, 0, 0));
        assert_eq!(
            early.waits,
            vec![("rate_limited".to_owned(), 1, 18 * 60_000)]
        );
    }

    #[test]
    fn phases_are_timed_also_when_no_iteration_finished_in_the_period() {
        let told = chronicle();
        // Minutes 2 to 28: both phases of the first iteration finish, the
        // iteration itself does not.
        let report = Report::of(&told, Some(at(2)), at(28));
        assert_eq!((report.finished, report.iteration_took), (0, None));
        let lines = took_lines(&report);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert_eq!(lines[0], "how long a phase took (no iteration finished):");
        assert!(
            lines[1].starts_with("  build      median 20m, "),
            "{lines:?}"
        );
        assert!(
            lines[2].starts_with("  plan       median 4m, "),
            "{lines:?}"
        );

        let lines = took_lines(&Report::of(&told, None, at(100)));
        assert!(
            lines[0].starts_with("how long an iteration took, start to finish: median 10m, "),
            "{lines:?}"
        );
        assert_eq!(lines.len(), 3, "{lines:?}");
        // Nothing finished at all: nothing is said.
        assert!(took_lines(&Report::of(&told, None, at(1))).is_empty());
    }

    #[test]
    fn a_halt_an_operator_asked_for_is_not_counted_as_the_engine_s() {
        let mut told = chronicle();
        told.take(
            at(90),
            &Event::CampaignHalted {
                reason: HaltReason::Operator {
                    note: "enough".into(),
                },
            },
        );
        assert_eq!(Report::of(&told, None, at(100)).halts, 1);
    }

    #[test]
    fn a_spread_is_made_of_values_that_were_measured() {
        assert_eq!(Spread::of(Vec::new()), None);
        assert_eq!(
            Spread::of(vec![7]),
            Some(Spread {
                count: 1,
                shortest_ms: 7,
                median_ms: 7,
                p90_ms: 7,
                longest_ms: 7,
            })
        );
        let ten = Spread::of((1..=10).rev().collect()).unwrap();
        assert_eq!(
            (ten.shortest_ms, ten.median_ms, ten.p90_ms, ten.longest_ms),
            (1, 5, 9, 10)
        );
        let eleven = Spread::of((1..=11).collect()).unwrap();
        assert_eq!((eleven.median_ms, eleven.p90_ms), (6, 10));
    }

    #[test]
    fn counts_and_minutes_read_short() {
        assert_eq!(count(980), "980");
        for (value, short) in [
            (1_240, "1.2k"),
            (1_250, "1.3k"),
            (9_949, "9.9k"),
            (9_950, "10k"),
            (15_900, "16k"),
            (999_499, "999k"),
            (999_500, "1.0M"),
            (1_072_447, "1.1M"),
        ] {
            assert_eq!(count(value), short, "{value}");
        }
        for (millis, near, bound) in [
            (400, "0s", "1s"),
            (59_600, "1m", "1m"),
            (61_000, "1m", "2m"),
            (833_000, "14m", "14m"),
            (3_600_000, "1h", "1h"),
            (86_399_000, "1d", "1d"),
            (88_000_000, "1d", "1d 1h"),
        ] {
            assert_eq!(took(millis), near, "{millis}");
            assert_eq!(took_at_most(millis), bound, "{millis}");
        }
        let free = Usage {
            tokens_in: 5,
            ..Usage::ZERO
        };
        assert_eq!(cost(&free, 0), "no cost reported");
        assert_eq!(cost(&Usage::ZERO, 0), "$0.00");
        assert_eq!(minute(at(0)), "2027-01-15 08:00");
    }

    #[test]
    fn a_record_about_an_iteration_that_never_started_is_passed_over() {
        let mut told = Chronicle::default();
        told.take(
            at(0),
            &Event::IterationFinished {
                iter: 9,
                outcome: IterationOutcome::Merged,
            },
        );
        told.take(at(1), &charge(9, Phase::Plan, 5, 5));
        assert!(told.rows.is_empty());
        // The spending still happened.
        assert_eq!(Report::of(&told, None, at(2)).spent.cost_micros, 5);
    }
}
