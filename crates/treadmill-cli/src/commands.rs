//! What each command does.

use std::io::Write;
use std::time::{Duration, Instant};

use clap::CommandFactory as _;
use serde::Serialize;
use serde_json::json;
use treadmill_core::{
    Action, CampaignState, CampaignStatus, Event, HaltReason, IdleReason, Phase, PhaseOutcome,
    PhaseState, Policy, StepState, Timestamp, decide,
};
use treadmill_core::{Source, WAIT_REVERT, WAIT_REVIEW, WAIT_STOP, Wait};
use treadmill_engine::control;
use treadmill_engine::names;
use treadmill_engine::ports::{StopAction, StopRequest};
use treadmill_ledger::{Error as LedgerError, Head, RunLock, ScanReport, scan_anchored};

use crate::budget::{self, Used};
use crate::campaign::{
    AnchorPolicy, Campaign, Layout, OpenNotes, read_anchor, read_snapshot, replay_into,
    replay_read_only,
};
use crate::checks;
use crate::cli::{
    BacklogCommand, Cli, Command, ConfigCommand, ExperimentCommand, GateCommand, LedgerCommand,
};
use crate::engine;
use crate::error::CliError;
use crate::heartbeat::{self, Beat};
use crate::history::decided_since;
use crate::journal::Level;
use crate::paths::{Env, resolve_state_dir, validate_campaign_name};

/// Longest accepted mission, in bytes. A mission is a sentence or a
/// paragraph; anything longer belongs in the repository.
const MAX_MISSION_BYTES: usize = 16 * 1024;

/// Standard output and standard error, passed in so tests can capture them.
pub(crate) struct Io<'a> {
    pub(crate) out: &'a mut dyn Write,
    pub(crate) err: &'a mut dyn Write,
    /// True when standard error is the system journal's stream, and each
    /// message on it starts with its level.
    pub(crate) leveled: bool,
}

impl Io<'_> {
    pub(crate) fn say(&mut self, text: std::fmt::Arguments<'_>) -> Result<(), CliError> {
        writeln!(self.out, "{text}").map_err(CliError::Output)
    }

    pub(crate) fn note(&mut self, text: std::fmt::Arguments<'_>) {
        // A failure to print a notice must not fail the command.
        let text = text.to_string();
        let level = Level::of_notice(&text).prefix(self.leveled);
        let _ = writeln!(self.err, "{level}treadmill: {text}");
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
        Command::Init {
            mission,
            repo,
            base,
        } => init(
            &layout()?,
            campaign,
            mission,
            repo.as_deref().map(|repo| (repo, base.as_str())),
            now,
            io,
        ),
        Command::Attach { repo, base } => engine::attach(&layout()?, campaign, repo, base, now, io),
        Command::Tick(args) => engine::tick(&layout()?, campaign, args, now, io),
        Command::Run(args) if args.all || !args.campaigns.is_empty() => {
            if campaign.is_some() || cli.location.state_dir.is_some() {
                return Err(CliError::Usage(
                    "`run` was given campaigns in two ways: name them, or use --all, without \
                     --campaign, --state-dir and the variables that stand for them"
                        .to_owned(),
                ));
            }
            crate::several::run(env, args, io)
        }
        Command::Run(args) => crate::daemon::run(&layout()?, campaign, args, io),
        Command::Doctor { json } => engine::doctor(&layout()?, campaign, *json, now, io),
        Command::Status { json } => status(&layout()?, campaign, *json, now, io),
        Command::Pause { reason } => hold(&layout()?, campaign, StopAction::Pause, reason, now, io),
        Command::Stop { reason } => hold(&layout()?, campaign, StopAction::Stop, reason, now, io),
        Command::Resume => resume(&layout()?, campaign, now, io),
        Command::Watchdog {
            no_progress,
            max_wait,
            notify,
            json,
        } => crate::watchdog::watchdog(&layout()?, no_progress, max_wait, *json, *notify, now, io),
        Command::History { last, iter, json } => {
            crate::history::history(&layout()?, campaign, *last, *iter, *json, io)
        }
        Command::Report { since, json } => {
            crate::history::report(&layout()?, campaign, since.as_deref(), *json, now, io)
        }
        Command::Backlog {
            command: BacklogCommand::Release { item },
        } => release(&layout()?, campaign, item, now, io),
        Command::Ledger { command } => match command {
            LedgerCommand::Verify { json } => verify(&layout()?, *json, io),
            LedgerCommand::AcceptLoss { confirm } => accept_loss(&layout()?, *confirm, now, io),
            LedgerCommand::Restore { repo, branch } => {
                engine::restore(&layout()?, campaign, repo, branch, now, io)
            }
        },
        Command::Completions { shell } => {
            // Into memory first: a reader that goes away is no reason to
            // panic, which is what the generator does on a failed write.
            let mut script = Vec::new();
            clap_complete::generate(*shell, &mut Cli::command(), "treadmill", &mut script);
            io.out.write_all(&script).map_err(CliError::Output)
        }
        Command::ManPages { dir } => clap_mangen::generate_to(Cli::command(), dir)
            .map_err(CliError::io(format!("cannot write to {}", dir.display()))),
        Command::Config {
            command: ConfigCommand::Check { file },
        } => checks::config_check(&file.config, io),
        Command::Gate { command } => match command {
            GateCommand::List { file, json } => checks::gate_list(&file.config, *json, io),
            GateCommand::Run(args) => checks::gate_run(args, now, io),
        },
        Command::Experiment {
            command: ExperimentCommand::Run(args),
        } => checks::experiment_run(args, now, io),
    }
}

pub(crate) fn report_open_notes(notes: &OpenNotes, io: &mut Io<'_>) {
    if let Some(repair) = &notes.repaired {
        io.note(format_args!(
            "cut {} bytes of an unfinished record off the journal; they are kept in {}",
            repair.dropped_bytes,
            repair.backup.display()
        ));
    }
}

/// Fails when `--campaign` names another campaign than the one on disk.
pub(crate) fn check_name(state: &CampaignState, expected: Option<&str>) -> Result<(), CliError> {
    match (&state.campaign, expected) {
        (Some(info), Some(expected)) if info.name != expected => Err(CliError::Usage(format!(
            "the state directory belongs to campaign {:?}, not {expected:?}",
            info.name
        ))),
        _ => Ok(()),
    }
}

/// How long a command that needs the campaign for a moment waits for an
/// engine to let go of it.
///
/// An engine that stays (`treadmill run`) looks at a campaign that is
/// held at every poll, and holds the lock for an instant each time. A
/// command that meets it there has not met an engine at work, and waits
/// it out. An engine at work holds the lock for as long as its step
/// takes; the command then ends as busy, a little later than at once.
const BUSY_PATIENCE: Duration = Duration::from_secs(3);

/// How often the lock is tried again within [`BUSY_PATIENCE`].
const BUSY_RETRY: Duration = Duration::from_millis(50);

/// [`open_existing`], waiting out an engine that only looks in.
fn open_patiently(
    layout: &Layout,
    expected: Option<&str>,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<Campaign, CliError> {
    let started = Instant::now();
    loop {
        match open_existing(layout, expected, now, io) {
            Err(CliError::Busy { .. }) if started.elapsed() < BUSY_PATIENCE => {
                std::thread::sleep(BUSY_RETRY);
            }
            other => return other,
        }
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
    source: Option<(&str, &str)>,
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
    // Checked before anything is written: a campaign must not be left
    // half made by a mistyped path.
    let attached = source
        .map(|(repo, base)| engine::attachment(repo, base))
        .transpose()?;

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
    ))?;
    match attached {
        Some(event) => {
            campaign.record(now, &event)?;
            if let Event::CampaignAttached { repo, base } = &event {
                io.say(format_args!("attached to {repo}, branch {base}"))?;
            }
            Ok(())
        }
        None => io.say(format_args!(
            "it has no repository yet: `treadmill attach --repo <URL|DIR>` gives it one"
        )),
    }
}

/// `pause` and `stop`.
///
/// With no engine at work the two are the same thing, a record in the
/// ledger. With an engine at work the ledger is not ours to write, so the
/// engine is asked, and the two differ in what it does with the step it is
/// running.
fn hold(
    layout: &Layout,
    expected: Option<&str>,
    action: StopAction,
    reason: &str,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(CliError::Usage("the reason must not be empty".to_owned()));
    }
    let mut campaign = match open_existing(layout, expected, now, io) {
        Err(CliError::Busy { .. }) => {
            return engine::ask_running_engine(layout, action, reason, now, io);
        }
        other => other?,
    };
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
            // The record says it now; a request left for an engine that is
            // gone would only pause the campaign a second time.
            withdraw_request(layout)?;
            io.say(format_args!("paused: {reason}"))
        }
    }
}

/// Removes a request that was left for a running engine.
fn withdraw_request(layout: &Layout) -> Result<bool, CliError> {
    let waiting = control::read_request(layout.root()).is_some();
    control::clear_request(layout.root()).map_err(CliError::io(format!(
        "cannot remove {}",
        control::request_path(layout.root()).display()
    )))?;
    Ok(waiting)
}

fn release(
    layout: &Layout,
    expected: Option<&str>,
    item: &str,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let mut campaign = open_patiently(layout, expected, now, io)?;
    let failures = campaign.state().work.failures_of(item);
    if failures == 0 {
        return io.say(format_args!(
            "nothing is held against {item}: no iteration that planned it has failed since it \
             was last merged or released"
        ));
    }
    campaign.record(
        now,
        &Event::ItemReleased {
            item: item.to_owned(),
        },
    )?;
    io.say(format_args!(
        "released {item} ({} forgotten); it can be planned again",
        plural(u64::from(failures), "failed iteration", "failed iterations")
    ))
}

fn resume(
    layout: &Layout,
    expected: Option<&str>,
    now: Timestamp,
    io: &mut Io<'_>,
) -> Result<(), CliError> {
    let mut campaign = match open_existing(layout, expected, now, io) {
        // The ledger is the running engine's, but a request it has not
        // read yet can still be taken back.
        Err(CliError::Busy { .. }) if withdraw_request(layout)? => {
            return io.say(format_args!(
                "an engine is at work on the campaign. The request that was waiting for it is \
                 withdrawn; if the engine had read it already, the campaign is paused, and \
                 `treadmill status` says so"
            ));
        }
        // Nothing was waiting, so the campaign may be held already and
        // the engine only looking in.
        Err(CliError::Busy { .. }) => open_patiently(layout, expected, now, io)?,
        other => other?,
    };
    // Resuming is the operator's last word: a request to pause that no
    // engine has read yet is withdrawn with it.
    let withdrawn = withdraw_request(layout)?;
    let was = match &campaign.state().status {
        CampaignStatus::Active if withdrawn => {
            return io.say(format_args!(
                "already active; the request to pause that was waiting is withdrawn"
            ));
        }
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

/// Asks whether an engine holds the run lock. Nothing is written: a
/// command that only reads leaves the state directory as it was.
///
/// A tick that starts in the instant of the question finds the lock busy
/// and leaves the work to the next tick, which is harmless.
fn probe_engine(layout: &Layout) -> (Engine, Option<u32>) {
    match RunLock::is_held(layout.root()) {
        Ok(false) => (Engine::NotRunning, None),
        Ok(true) => (Engine::Running, RunLock::holder_hint(layout.root())),
        // For example a lock file we may not read.
        Err(_) => (Engine::Unknown, None),
    }
}

/// Compares what the snapshot acknowledged with what the journal holds.
pub(crate) fn loss_warning(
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
    let policy = match engine::policy_on_disk(layout, &state) {
        Ok(policy) => policy.unwrap_or_default(),
        Err(why) => {
            warnings.push(format!(
                "the configuration cannot be read ({why}); `next` goes by the standard limits"
            ));
            Policy::default()
        }
    };
    let next = decide(&state, now, &policy);
    let request = control::read_request(layout.root());
    let used = budget::used(&state, &policy.budget, now);

    if as_json {
        return io.json(&json!({
            "state_dir": layout.root(),
            "engine": engine,
            "engine_pid": engine_pid,
            "request": request.as_ref().map(|request| json!({
                "action": request_name(request.action),
                "reason": request.reason,
            })),
            "ledger": {
                "records": report.records,
                "segments": report.segments,
                "head": report.head,
                "torn_tail_bytes": report.torn_tail.as_ref().map_or(0, |tail| tail.bytes),
            },
            "state": state,
            "budget": used,
            "heartbeat": heartbeat::read(layout.root()),
            "next": next,
            "warnings": warnings,
        }));
    }

    let beat = heartbeat::read(layout.root());
    let seen = Seen {
        engine,
        engine_pid,
        request: request.as_ref(),
        beat: beat.as_ref(),
        used: &used,
    };
    for line in render_status(&state, &report, &seen, &next) {
        io.say(format_args!("{line}"))?;
    }
    for warning in &warnings {
        io.note(format_args!("warning: {warning}"));
    }
    Ok(())
}

fn request_name(action: StopAction) -> &'static str {
    match action {
        StopAction::Pause => "pause",
        StopAction::Stop => "stop",
    }
}

/// What `status` saw outside the ledger.
struct Seen<'a> {
    engine: Engine,
    engine_pid: Option<u32>,
    request: Option<&'a StopRequest>,
    beat: Option<&'a Beat>,
    used: &'a [Used],
}

pub(crate) fn plural(count: u64, one: &str, many: &str) -> String {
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

pub(crate) fn describe_halt(reason: &HaltReason) -> String {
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

/// The two ways an iteration can end after its change was merged, for the
/// line that counts how iterations ended. They are rare, and the line says
/// nothing about them until one has happened.
fn after_merge_totals(reverted: u64, broken: u64) -> String {
    let mut text = String::new();
    if reverted > 0 {
        text.push_str(&format!(", {reverted} merged and undone"));
    }
    if broken > 0 {
        text.push_str(&format!(", {broken} merged and left broken"));
    }
    text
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
        } if reason == WAIT_REVIEW || reason == WAIT_REVERT => {
            "look whether a person has decided the change that is waiting".to_owned()
        }
        Action::Wait {
            until: None,
            reason,
        } if reason == WAIT_STOP => {
            "look whether the request to rest is still at the forge, and go on when it is not"
                .to_owned()
        }
        Action::Wait {
            until: None,
            reason,
        } => format!("wait for {reason}"),
        Action::ClearWait { iter: None } => "end the wait: its deadline has passed".to_owned(),
        Action::ClearWait { iter: Some(iter) } => {
            format!("end the wait of iteration {iter}: its deadline has passed")
        }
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

/// What the campaign waits for, or the iteration `iter` of it.
fn describe_wait(iter: Option<u64>, wait: &Wait) -> String {
    match (wait.until, iter) {
        (None, Some(iter)) if wait.reason == WAIT_REVIEW => format!(
            "for a person to decide the change of iteration {iter} (branch {})",
            names::branch(iter)
        ),
        (None, Some(iter)) if wait.reason == WAIT_REVERT => format!(
            "for a person to decide the change that undoes the merge of iteration {iter} \
             (branch {})",
            names::revert_branch(iter)
        ),
        (None, _) if wait.reason == WAIT_STOP => "for the stop signal to be taken off the place \
                                                  the campaign is steered from ([forge] \
                                                  control_issue); a person asked it to rest there"
            .to_owned(),
        (until, iter) => format!(
            "{}{}{}",
            until.map_or_else(|| "for ".to_owned(), |until| format!("until {until}: ")),
            wait.reason,
            iter.map_or_else(String::new, |iter| format!(" (iteration {iter})"))
        ),
    }
}

fn render_status(
    state: &CampaignState,
    report: &ScanReport,
    seen: &Seen<'_>,
    next: &Action,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut row = |key: &str, value: String| lines.push(format!("{key:<11} {value}"));

    if let Some(info) = &state.campaign {
        row("campaign", info.name.clone());
        row("mission", info.mission.clone());
        row(
            "repository",
            match &info.source {
                Some(Source { repo, base }) => format!("{repo}, branch {base}"),
                None => "none yet; `treadmill attach` gives the campaign one".to_owned(),
            },
        );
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
        match (seen.engine, seen.engine_pid) {
            (Engine::Running, Some(pid)) => format!("running (process {pid})"),
            (Engine::Running, None) => "running".to_owned(),
            (Engine::NotRunning, _) => "not running".to_owned(),
            (Engine::Unknown, _) => "unknown (the lock cannot be probed)".to_owned(),
        },
    );
    // What a running engine says about itself. Left out when none runs:
    // the file of an engine that is gone says nothing about now.
    if let (Engine::Running, Some(beat)) = (seen.engine, seen.beat) {
        row(
            "heartbeat",
            format!(
                "{}{}{}",
                beat.beat_at,
                match beat.steps() {
                    steps if steps.is_empty() => steps,
                    steps => format!("; in the step {steps}"),
                },
                beat.last_progress_at
                    .map_or_else(String::new, |at| format!("; last record at {at}"))
            ),
        );
    }
    if let Some(request) = seen.request {
        row(
            "request",
            format!(
                "to {}, not yet read by an engine: {}",
                request_name(request.action),
                request.reason
            ),
        );
    }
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
        row("waiting", describe_wait(None, wait));
    }
    for (iter, wait) in &state.waits {
        row("waiting", describe_wait(Some(*iter), wait));
    }
    if state.lanes > 1 {
        row(
            "lanes",
            format!("{} of {} in use", state.lanes_in_use(), state.lanes),
        );
    }
    if state.open.is_empty() {
        row(
            "iteration",
            format!("none open; the next is {}", state.next_iter),
        );
    }
    for iteration in state.open.values() {
        row(
            "iteration",
            format!("{}, started {}", iteration.iter, iteration.started_at),
        );
        for phase in Phase::ALL {
            let mut said = describe_phase(iteration.phase(phase));
            // Ready to be merged, and another one goes first.
            if phase == Phase::Feedback
                && iteration.current_phase() == Some(phase)
                && let Some(first) =
                    treadmill_engine::holds_the_line(state).filter(|first| *first != iteration.iter)
            {
                said.push_str(&format!("; iteration {first} is merged first"));
            }
            row(&format!("  {phase}"), said);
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
    for (item, failures) in &state.work.item_failures {
        row(
            "failing",
            format!(
                "{item}: {} since it was last merged or released",
                plural(
                    u64::from(*failures),
                    "failed iteration",
                    "failed iterations"
                )
            ),
        );
    }
    if !state.work.item_failures.is_empty() {
        row(
            "",
            "an item is set aside at loop.item_max_attempts failures (2 unless the \
             configuration says otherwise); `treadmill backlog release <item>` forgets them"
                .to_owned(),
        );
    }
    if let Some(headway) = &state.work.headway
        && headway.still > 0
    {
        row(
            "headway",
            format!(
                "{} in a row moved no ratcheted metric{}",
                plural(
                    u64::from(headway.still),
                    "merged iteration",
                    "merged iterations"
                ),
                if headway.told {
                    " (loop.stall_after is reached; the campaign goes on)"
                } else {
                    ""
                }
            ),
        );
    }
    for (at, budget) in seen.used.iter().enumerate() {
        row(if at == 0 { "budget" } else { "" }, budget.line());
    }
    let totals = state.totals;
    row(
        "finished",
        format!(
            "{}: {} merged, {} rejected, {} abandoned, {} escalated{}{}",
            plural(totals.iterations, "iteration", "iterations"),
            totals.merged,
            totals.rejected,
            totals.abandoned,
            totals.escalated,
            decided_since(
                totals.escalated_merged,
                totals.escalated_closed,
                totals.escalated_reverted
            ),
            after_merge_totals(totals.reverted, totals.broken)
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
    let (anchor, kept) = read_snapshot(&layout.snapshot_path())?;
    let ledger_dir = layout.ledger_dir();
    // The records are replayed as well, to hold what they amount to
    // against the state the snapshot keeps. Whether they replay at all is
    // not this command's question (`status` answers it): a record that
    // does not only ends the comparison.
    let mut state = CampaignState::new();
    let mut replays = true;
    let report = {
        let mut replay = replay_into(&mut state);
        let visit = |record: &treadmill_ledger::Record| {
            if replays && replay(record).is_err() {
                replays = false;
            }
            Ok(())
        };
        match anchor {
            Some(anchor) => scan_anchored(&ledger_dir, anchor, visit)?,
            None => treadmill_ledger::scan(&ledger_dir, visit)?,
        }
    };
    let torn_tail_bytes = report.torn_tail.as_ref().map_or(0, |tail| tail.bytes);
    // An engine goes on from the kept state in place of replaying. If the
    // two differ, it has been working from something the journal does not
    // say.
    let kept_state = match &kept {
        None => "none",
        Some(_) if anchor != report.head => "behind",
        Some(_) if !replays => "unchecked",
        Some(kept) if kept.state == state => "agrees",
        Some(_) => {
            return Err(CliError::Snapshot {
                path: layout.snapshot_path(),
                reason: format!(
                    "the state it keeps for record {} is not what the journal's records amount \
                     to",
                    report.head.map_or(0, |head| head.seq)
                ),
            });
        }
    };

    if as_json {
        return io.json(&json!({
            "ok": true,
            "records": report.records,
            "segments": report.segments,
            "head": report.head,
            "torn_tail_bytes": torn_tail_bytes,
            "anchored": anchor.is_some(),
            "kept_state": kept_state,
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
