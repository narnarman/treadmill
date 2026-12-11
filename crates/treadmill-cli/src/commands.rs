//! What each command does.

use std::io::Write;

use serde::Serialize;
use serde_json::json;
use treadmill_core::{
    Action, CampaignState, CampaignStatus, Event, HaltReason, IdleReason, Phase, PhaseOutcome,
    PhaseState, Policy, StepState, Timestamp, decide,
};
use treadmill_ledger::{Error as LedgerError, Head, RunLock, ScanReport, scan_anchored};

use crate::campaign::{AnchorPolicy, Campaign, Layout, OpenNotes, read_anchor, replay_read_only};
use crate::checks;
use crate::cli::{Cli, Command, ConfigCommand, GateCommand, LedgerCommand};
use crate::error::CliError;
use crate::paths::{Env, resolve_state_dir, validate_campaign_name};

/// Longest accepted mission, in bytes. A mission is a sentence or a
/// paragraph; anything longer belongs in the repository.
const MAX_MISSION_BYTES: usize = 16 * 1024;

/// Standard output and standard error, passed in so tests can capture them.
pub(crate) struct Io<'a> {
    pub(crate) out: &'a mut dyn Write,
    pub(crate) err: &'a mut dyn Write,
}

impl Io<'_> {
    pub(crate) fn say(&mut self, text: std::fmt::Arguments<'_>) -> Result<(), CliError> {
        writeln!(self.out, "{text}").map_err(CliError::Output)
    }

    pub(crate) fn note(&mut self, text: std::fmt::Arguments<'_>) {
        // A failure to print a notice must not fail the command.
        let _ = writeln!(self.err, "treadmill: {text}");
    }

    pub(crate) fn json(&mut self, value: &impl Serialize) -> Result<(), CliError> {
        let text = serde_json::to_string_pretty(value)
            .map_err(|error| CliError::Internal(error.to_string()))?;
        self.say(format_args!("{text}"))
    }
}

/// Runs one parsed command line.
pub(crate) fn run(cli: &Cli, env: &Env, now: Timestamp, io: &mut Io<'_>) -> Result<(), CliError> {
    let campaign = cli
        .location
        .campaign
        .as_deref()
        .filter(|name| !name.is_empty());
    // Only the commands that work on a campaign need its state directory;
    // the others must not fail for lack of one.
    let layout =
        || resolve_state_dir(cli.location.state_dir.as_deref(), campaign, env).map(Layout::new);

    match &cli.command {
        Command::Init { mission } => init(&layout()?, campaign, mission, now, io),
        Command::Status { json } => status(&layout()?, campaign, *json, now, io),
        Command::Pause { reason } => pause(&layout()?, campaign, reason, now, io),
        Command::Resume => resume(&layout()?, campaign, now, io),
        Command::Ledger { command } => match command {
            LedgerCommand::Verify { json } => verify(&layout()?, *json, io),
            LedgerCommand::AcceptLoss { confirm } => accept_loss(&layout()?, *confirm, now, io),
        },
        Command::Config {
            command: ConfigCommand::Check { file },
        } => checks::config_check(&file.config, io),
        Command::Gate { command } => match command {
            GateCommand::List { file, json } => checks::gate_list(&file.config, *json, io),
            GateCommand::Run(args) => checks::gate_run(args, now, io),
        },
    }
}

fn report_open_notes(notes: &OpenNotes, io: &mut Io<'_>) {
    if let Some(repair) = &notes.repaired {
        io.note(format_args!(
            "cut {} bytes of an unfinished record off the journal; they are kept in {}",
            repair.dropped_bytes,
            repair.backup.display()
        ));
    }
}

/// Fails when `--campaign` names another campaign than the one on disk.
fn check_name(state: &CampaignState, expected: Option<&str>) -> Result<(), CliError> {
    match (&state.campaign, expected) {
        (Some(info), Some(expected)) if info.name != expected => Err(CliError::Usage(format!(
            "the state directory belongs to campaign {:?}, not {expected:?}",
            info.name
        ))),
        _ => Ok(()),
    }
}

fn open_existing(
    layout: &Layout,
    expected: Option<&str>,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<Campaign, CliError> {
    let (campaign, notes) = Campaign::open(layout, now, false, AnchorPolicy::Enforce)?;
    report_open_notes(&notes, io);
    if campaign.state().campaign.is_none() {
        return Err(CliError::NotAllowed(format!(
            "no campaign has been created in {}; create one with `treadmill init`",
            layout.root().display()
        )));
    }
    check_name(campaign.state(), expected)?;
    Ok(campaign)
}

fn init(
    layout: &Layout,
    name: Option<&str>,
    mission: &str,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let Some(name) = name else {
        return Err(CliError::Usage(
            "a new campaign needs a name: give --campaign <NAME>".to_owned(),
        ));
    };
    validate_campaign_name(name)?;
    let mission = mission.trim();
    if mission.is_empty() {
        return Err(CliError::Usage("the mission must not be empty".to_owned()));
    }
    if mission.len() > MAX_MISSION_BYTES {
        return Err(CliError::Usage(format!(
            "the mission is {} bytes long; the limit is {MAX_MISSION_BYTES}",
            mission.len()
        )));
    }

    let (mut campaign, notes) = Campaign::open(layout, now, true, AnchorPolicy::Enforce)?;
    report_open_notes(&notes, io);
    if let Some(existing) = &campaign.state().campaign {
        return Err(CliError::NotAllowed(format!(
            "{} already holds campaign {:?}; a campaign is created once",
            layout.root().display(),
            existing.name
        )));
    }
    campaign.record(
        now,
        &Event::CampaignCreated {
            name: name.to_owned(),
            mission: mission.to_owned(),
        },
    )?;
    io.say(format_args!(
        "created campaign {name} in {}",
        layout.root().display()
    ))
}

fn pause(
    layout: &Layout,
    expected: Option<&str>,
    reason: &str,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(CliError::Usage("the reason must not be empty".to_owned()));
    }
    let mut campaign = open_existing(layout, expected, now, io)?;
    match &campaign.state().status {
        CampaignStatus::Paused { reason, since } => {
            io.say(format_args!("already paused since {since}: {reason}"))
        }
        CampaignStatus::Halted { reason, .. } => Err(CliError::NotAllowed(format!(
            "the campaign is halted ({}); there is nothing to pause. `treadmill resume` restarts it",
            describe_halt(reason)
        ))),
        CampaignStatus::Active => {
            campaign.record(
                now,
                &Event::CampaignPaused {
                    reason: reason.to_owned(),
                },
            )?;
            io.say(format_args!("paused: {reason}"))
        }
    }
}

fn resume(
    layout: &Layout,
    expected: Option<&str>,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let mut campaign = open_existing(layout, expected, now, io)?;
    let was = match &campaign.state().status {
        CampaignStatus::Active => return io.say(format_args!("already active")),
        CampaignStatus::Paused { reason, .. } => format!("was paused: {reason}"),
        CampaignStatus::Halted { reason, .. } => format!("was halted: {}", describe_halt(reason)),
    };
    campaign.record(now, &Event::CampaignResumed {})?;
    io.say(format_args!("resumed ({was})"))?;
    if campaign.state().breaker.probation {
        io.say(format_args!(
            "the circuit breaker is on probation: one more failed iteration halts the campaign again"
        ))?;
    }
    Ok(())
}

/// Whether an engine process holds the run lock right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Engine {
    Running,
    NotRunning,
    Unknown,
}

/// Probes the run lock by taking it for an instant.
///
/// A tick that starts in that instant finds the lock busy and leaves the
/// work to the next tick, which is harmless. The heartbeat file will replace
/// this probe.
fn probe_engine(layout: &Layout) -> (Engine, Option<u32>) {
    match RunLock::try_acquire(layout.root()) {
        Ok(Some(_released_at_once)) => (Engine::NotRunning, None),
        Ok(None) => (Engine::Running, RunLock::holder_hint(layout.root())),
        // For example a state directory we may read but not write.
        Err(_) => (Engine::Unknown, None),
    }
}

/// Compares what the snapshot acknowledged with what the journal holds.
fn loss_warning(
    anchor: Option<Head>,
    report: &ScanReport,
    hash_at_anchor: Option<treadmill_ledger::ChainHash>,
) -> Option<String> {
    let anchor = anchor?;
    let found = report.head.map_or(0, |head| head.seq);
    if found < anchor.seq {
        Some(format!(
            "the journal ends at record {found}, but record {} was acknowledged earlier: records \
             were lost. Commands that write will refuse until the ledger is restored or \
             `treadmill ledger accept-loss` is run",
            anchor.seq
        ))
    } else if hash_at_anchor != Some(anchor.hash) {
        Some(format!(
            "record {} is not the record that was acknowledged earlier: the journal was replaced. \
             Commands that write will refuse until the ledger is restored or \
             `treadmill ledger accept-loss` is run",
            anchor.seq
        ))
    } else {
        None
    }
}

fn status(
    layout: &Layout,
    expected: Option<&str>,
    as_json: bool,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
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
    let (state, report, hash_at_anchor) =
        replay_read_only(layout, anchor.map(|anchor| anchor.seq))?;
    if state.campaign.is_none() {
        let found = report.head.map_or(0, |head| head.seq);
        return Err(match anchor {
            // Not "no campaign": there was one, and its record is gone.
            Some(anchor) if found < anchor.seq => LedgerError::Regressed {
                known: anchor.seq,
                found,
            }
            .into(),
            _ => CliError::NotAllowed(format!(
                "no campaign has been created in {}; create one with `treadmill init`",
                layout.root().display()
            )),
        });
    }
    check_name(&state, expected)?;

    let (engine, engine_pid) = probe_engine(layout);
    warnings.extend(loss_warning(anchor, &report, hash_at_anchor));
    if let Some(tail) = &report.torn_tail {
        warnings.push(if engine == Engine::Running {
            format!(
                "{} bytes at the end of the journal are an append in flight",
                tail.bytes
            )
        } else {
            format!(
                "{} bytes at the end of the journal belong to an unfinished record; the next \
                 command that writes cuts them off and keeps a copy",
                tail.bytes
            )
        });
    }
    let next = decide(&state, now, &Policy::default());

    if as_json {
        return io.json(&json!({
            "state_dir": layout.root(),
            "engine": engine,
            "engine_pid": engine_pid,
            "ledger": {
                "records": report.records,
                "segments": report.segments,
                "head": report.head,
                "torn_tail_bytes": report.torn_tail.as_ref().map_or(0, |tail| tail.bytes),
            },
            "state": state,
            "next": next,
            "warnings": warnings,
        }));
    }

    for line in render_status(&state, &report, engine, engine_pid, &next) {
        io.say(format_args!("{line}"))?;
    }
    for warning in &warnings {
        io.note(format_args!("warning: {warning}"));
    }
    Ok(())
}

fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn short_head(head: Option<Head>) -> String {
    head.map_or_else(
        || "empty".to_owned(),
        |head| format!("head {}:{:.12}", head.seq, head.hash.to_string()),
    )
}

/// Lowercase name of a unit-like serializable value, such as `gate_failed`.
fn snake(value: &impl Serialize) -> String {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(name)) => name,
        _ => "unknown".to_owned(),
    }
}

fn describe_halt(reason: &HaltReason) -> String {
    match reason {
        HaltReason::Breaker {
            consecutive_failures,
        } => format!(
            "circuit breaker, after {}",
            plural(
                u64::from(*consecutive_failures),
                "failed iteration in a row",
                "failed iterations in a row"
            )
        ),
        HaltReason::Operator { note } => format!("stopped by an operator: {note}"),
        HaltReason::Fatal { detail } => format!("fatal error: {detail}"),
    }
}

fn describe_phase(state: &PhaseState) -> String {
    match state {
        PhaseState::Pending => "pending".to_owned(),
        PhaseState::Running {
            attempt,
            started_at,
            suspended: None,
        } => {
            format!("running, attempt {attempt}, since {started_at}")
        }
        PhaseState::Running {
            attempt,
            started_at,
            suspended: Some(reason),
        } => {
            format!("suspended ({reason}), attempt {attempt}, since {started_at}")
        }
        PhaseState::Finished { outcome, attempts } => {
            let attempts = plural(u64::from(*attempts), "attempt", "attempts");
            match outcome {
                PhaseOutcome::Passed => format!("passed after {attempts}"),
                PhaseOutcome::Failed { reason, detail } if detail.is_empty() => {
                    format!("failed after {attempts}: {}", snake(reason))
                }
                PhaseOutcome::Failed { reason, detail } => {
                    format!("failed after {attempts}: {} ({detail})", snake(reason))
                }
            }
        }
        PhaseState::Skipped { reason } => format!("skipped: {reason}"),
    }
}

fn describe_next(action: &Action) -> String {
    match action {
        Action::Idle { reason } => match reason {
            IdleReason::NotCreated => "nothing: there is no campaign".to_owned(),
            IdleReason::Paused => {
                "nothing until `treadmill resume`: the campaign is paused".to_owned()
            }
            IdleReason::Halted => {
                "nothing until `treadmill resume`: the campaign is halted".to_owned()
            }
        },
        Action::Wait {
            until: Some(until),
            reason,
        } => format!("wait until {until} ({reason})"),
        Action::Wait {
            until: None,
            reason,
        } => format!("wait for {reason}"),
        Action::ClearWait => "end the wait: its deadline has passed".to_owned(),
        Action::StartWait { until, reason } => format!("wait until {until} ({reason})"),
        Action::Pause { reason } => format!("pause the campaign: {reason}"),
        Action::Halt { reason } => format!("halt ({})", describe_halt(reason)),
        Action::StartIteration { iter } => format!("start iteration {iter}"),
        Action::StartPhase { iter, phase } => format!("start {phase} of iteration {iter}"),
        Action::ResumePhase {
            iter,
            phase,
            attempt,
            continued: false,
        } => {
            format!("take over {phase} of iteration {iter} (attempt {attempt})")
        }
        Action::ResumePhase {
            iter,
            phase,
            continued: true,
            ..
        } => format!("go on with {phase} of iteration {iter}"),
        Action::FailPhase {
            iter,
            phase,
            reason,
        } => {
            format!(
                "close {phase} of iteration {iter} as failed ({})",
                snake(reason)
            )
        }
        Action::SkipPhase { iter, phase } => format!("skip {phase} of iteration {iter}"),
        Action::FinishIteration { iter, outcome } => {
            format!("finish iteration {iter} as {}", outcome.as_str())
        }
    }
}

fn render_status(
    state: &CampaignState,
    report: &ScanReport,
    engine: Engine,
    engine_pid: Option<u32>,
    next: &Action,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut row = |key: &str, value: String| lines.push(format!("{key:<11} {value}"));

    if let Some(info) = &state.campaign {
        row("campaign", info.name.clone());
        row("mission", info.mission.clone());
    }
    row(
        "status",
        match &state.status {
            CampaignStatus::Active => "active".to_owned(),
            CampaignStatus::Paused { reason, since } => format!("paused since {since}: {reason}"),
            CampaignStatus::Halted { reason, since } => {
                format!("halted since {since}: {}", describe_halt(reason))
            }
        },
    );
    row(
        "engine",
        match (engine, engine_pid) {
            (Engine::Running, Some(pid)) => format!("running (process {pid})"),
            (Engine::Running, None) => "running".to_owned(),
            (Engine::NotRunning, _) => "not running".to_owned(),
            (Engine::Unknown, _) => "unknown (the lock cannot be probed)".to_owned(),
        },
    );
    if let Some(info) = &state.campaign {
        row("created", info.created_at.to_string());
    }
    if let Some(at) = state.last_event_at {
        row("last event", at.to_string());
    }
    row(
        "ledger",
        format!(
            "{} in {}, {}",
            plural(report.records, "record", "records"),
            plural(report.segments as u64, "segment", "segments"),
            short_head(report.head)
        ),
    );
    if let Some(wait) = &state.wait {
        row(
            "waiting",
            match wait.until {
                Some(until) => format!("until {until}: {}", wait.reason),
                None => format!("for {}", wait.reason),
            },
        );
    }
    match &state.current {
        None => row(
            "iteration",
            format!("none open; the next is {}", state.next_iter),
        ),
        Some(iteration) => {
            row(
                "iteration",
                format!("{}, started {}", iteration.iter, iteration.started_at),
            );
            for phase in Phase::ALL {
                row(
                    &format!("  {phase}"),
                    describe_phase(iteration.phase(phase)),
                );
            }
            let count = |wanted: fn(&StepState) -> bool| {
                iteration.steps.values().filter(|step| wanted(step)).count()
            };
            if !iteration.steps.is_empty() {
                row(
                    "  steps",
                    format!(
                        "{} done, {} unconfirmed, {} failed",
                        count(|step| matches!(step, StepState::Done { .. })),
                        count(|step| matches!(step, StepState::Intent)),
                        count(|step| matches!(step, StepState::Failed { .. })),
                    ),
                );
            }
        }
    }
    let totals = state.totals;
    row(
        "finished",
        format!(
            "{}: {} merged, {} rejected, {} abandoned, {} escalated",
            plural(totals.iterations, "iteration", "iterations"),
            totals.merged,
            totals.rejected,
            totals.abandoned,
            totals.escalated
        ),
    );
    row(
        "breaker",
        format!(
            "{}{}",
            plural(
                u64::from(state.breaker.consecutive_failures),
                "failed iteration in a row",
                "failed iterations in a row"
            ),
            if state.breaker.probation {
                ", on probation"
            } else {
                ""
            }
        ),
    );
    row("next", describe_next(next));
    lines
}

fn verify(layout: &Layout, as_json: bool, io: &mut Io<'_>) -> Result<(), CliError> {
    layout.require_existing()?;
    let anchor = read_anchor(&layout.snapshot_path())?;
    let ledger_dir = layout.ledger_dir();
    let report = match anchor {
        Some(anchor) => scan_anchored(&ledger_dir, anchor, |_| Ok(()))?,
        None => treadmill_ledger::verify(&ledger_dir)?,
    };
    let torn_tail_bytes = report.torn_tail.as_ref().map_or(0, |tail| tail.bytes);

    if as_json {
        return io.json(&json!({
            "ok": true,
            "records": report.records,
            "segments": report.segments,
            "head": report.head,
            "torn_tail_bytes": torn_tail_bytes,
            "anchored": anchor.is_some(),
        }));
    }
    io.say(format_args!(
        "ok: {} in {}, {}",
        plural(report.records, "record", "records"),
        plural(report.segments as u64, "segment", "segments"),
        short_head(report.head)
    ))?;
    if anchor.is_none() {
        io.note(format_args!(
            "there is no snapshot, so records lost from the end of the journal cannot be noticed"
        ));
    }
    if torn_tail_bytes > 0 {
        io.note(format_args!(
            "{torn_tail_bytes} bytes at the end of the journal belong to an unfinished record; \
             the next command that writes cuts them off and keeps a copy"
        ));
    }
    Ok(())
}

fn accept_loss(
    layout: &Layout,
    confirm: bool,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    layout.require_existing()?;
    if !confirm {
        // Look, do not touch.
        let Some(anchor) = read_anchor(&layout.snapshot_path())? else {
            return io.say(format_args!(
                "nothing to accept: there is no snapshot to compare with"
            ));
        };
        return match scan_anchored(&layout.ledger_dir(), anchor, |_| Ok(())) {
            Ok(_) => io.say(format_args!(
                "nothing to accept: the journal contains record {}, the last one acknowledged",
                anchor.seq
            )),
            Err(error @ (LedgerError::Regressed { .. } | LedgerError::Diverged { .. })) => {
                Err(CliError::Usage(format!(
                    "{error}. Accepting this gives up the missing records for good; the engine \
                     then re-checks every unfinished step against the outside world. \
                     Run again with --confirm to accept"
                )))
            }
            Err(error) => Err(error.into()),
        };
    }

    let (campaign, notes) = Campaign::open(layout, now, false, AnchorPolicy::AcceptLoss)?;
    report_open_notes(&notes, io);
    match notes.rewound {
        None => io.say(format_args!(
            "nothing to accept: no acknowledged record is missing"
        )),
        Some((known, head_seq)) => io.say(format_args!(
            "accepted: record {} is given up; the journal continued from record {head_seq} and \
             now ends at record {}",
            known.seq,
            campaign.head().map_or(0, |head| head.seq)
        )),
    }
}
