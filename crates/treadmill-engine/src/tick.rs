//! The tick: one waking of the engine.
//!
//! A tick asks [`decide`](treadmill_core::decide()) what comes next, does
//! it, records it, and asks again, until the campaign has to rest: it is
//! paused or halted, it waits for something, the tick has used up its time,
//! or somebody asked it to stop. Whatever state the tick leaves behind, the
//! next one picks up from the ledger alone. Nothing is kept in memory from
//! one tick to the next, and a tick that is killed is as good as one that
//! ended.
//!
//! # Letting go of a phase
//!
//! A phase can take hours, and a tick does not always get to finish it.
//! When the engine lets go of a phase on purpose it records
//! `phase.suspended` with the reason. Taking the phase up again is then not
//! a new attempt. Only a phase that is found open *without* that record
//! counts as one, because then an engine died, and a phase that keeps
//! killing the engine has to be given up at some point.
//!
//! There are three reasons to let go:
//!
//! * **Somebody asked.** A signal, `treadmill stop`, `treadmill pause`, or
//!   the time limit of the tick.
//! * **A wait.** The agent ran into its usage limit. The wait is recorded
//!   with its deadline, and the same call is made again afterwards.
//! * **Trouble.** A step failed for a reason outside the work: the remote
//!   cannot be reached, the disk is full. The failure is recorded, a wait
//!   spaces out the retries, and after
//!   [`MAX_STEP_FAILURES`](crate::run::MAX_STEP_FAILURES) of them the phase
//!   is failed, so that the circuit breaker gets to see a world that stays
//!   broken.
//!
//! # Being asked to rest
//!
//! Before the tick starts an iteration or a phase, it looks whether a
//! person asked through the forge that the campaign rest. What it does
//! about the answer is in [`crate::steering`].

use std::time::Duration;

use serde::Serialize;
use treadmill_core::{
    Action, CampaignState, CampaignStatus, Config, DEFAULT_FORGE_TOKEN_ENV, Event, ForgeConfig,
    HaltReason, IdleReason, Phase, PhaseOutcome, StepState, Timestamp, WAIT_ERROR, WAIT_RATE_LIMIT,
    WAIT_REVERT, WAIT_REVIEW, WAIT_STOP, decide, rest, waits_for_a_person,
};
use treadmill_forge::{ChangeState, Forge, ForgeError};
use treadmill_git::Oid;
use treadmill_proc::Cancel;

use crate::error::EngineError;
use crate::names::{self, CONFIG_FILE};
use crate::outgoing::Masked;
use crate::ports::{
    Forges, Host, JournalMirror, Ledger, MirrorState, Runner, StopRequest, Workspace,
};
use crate::prompts::Prompts;
use crate::run::{Flow, Loaded, MAX_NOTE_BYTES, MirrorProgress, Run, clip};
use crate::steering::Steering;

/// Largest mission text that goes into a prompt, in bytes.
pub const MAX_MISSION_BYTES: usize = 16 * 1024;

/// Everything outside the engine that a tick touches.
pub struct World<'a> {
    /// The clock, the environment and the state directory.
    pub host: &'a dyn Host,
    /// The campaign's ledger. The caller holds the run lock.
    pub ledger: &'a mut dyn Ledger,
    /// The repository.
    pub workspace: &'a dyn Workspace,
    /// The gates and the agents.
    pub runner: &'a dyn Runner,
    /// Where changes are proposed and merged, for every kind of forge a
    /// configuration can ask for.
    pub forges: &'a dyn Forges,
    /// The copy of the journal at the remote. It is asked for only when
    /// the configuration says the campaign keeps one.
    pub mirror: &'a dyn JournalMirror,
    /// Set from outside to make the tick end what it is running and stop.
    pub cancel: &'a Cancel,
}

/// Limits of one tick.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickOptions {
    /// Time after which the tick starts no further step. A step that is
    /// running is not cut short by it. `None` means no limit.
    pub time_limit: Option<Duration>,
    /// Iterations after which the tick ends. `None` means no limit.
    pub max_iterations: Option<u64>,
}

/// Why a tick ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "end", rename_all = "snake_case")]
pub enum TickEnd {
    /// Nothing can happen until a person acts.
    Idle {
        /// Why.
        reason: IdleReason,
    },
    /// The campaign waits.
    Waiting {
        /// When the wait ends by itself. `None` when the engine has to look
        /// at something outside, such as a change a person has to decide
        /// about.
        until: Option<Timestamp>,
        /// What it waits for.
        reason: String,
    },
    /// An operator's request to pause or stop was honoured.
    Paused {
        /// The operator's reason.
        reason: String,
    },
    /// The engine was told to stop by a signal.
    Interrupted,
    /// The tick used up its time.
    TimeLimit,
    /// The tick finished as many iterations as it was allowed.
    IterationLimit,
}

/// What a tick did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TickReport {
    /// Why it ended.
    pub end: TickEnd,
    /// Iterations finished in this tick.
    pub iterations: u64,
    /// Events recorded in this tick.
    pub records: u64,
    /// The last thing that went wrong outside the work, when a step failed
    /// and is waiting to be tried again. A scheduler should hear of this.
    pub trouble: Option<String>,
    /// What did not work and did not hold the campaign up, such as a copy
    /// of the journal that could not be pushed. A person should hear of
    /// these; the next tick tries again by itself.
    pub warnings: Vec<String>,
}

/// Runs one tick.
///
/// The caller must hold the campaign's run lock for the whole call.
///
/// # Errors
///
/// Returns [`EngineError`] when the tick cannot say where the campaign
/// stands: the campaign has no repository, the configuration cannot be
/// used, something failed between two phases, or the ledger cannot be
/// written. Everything recorded up to that point stays recorded, and the
/// next tick goes on from it.
pub fn tick(world: World<'_>, options: &TickOptions) -> Result<TickReport, EngineError> {
    let started = world.host.now();
    let mut run = Run {
        world,
        options: options.clone(),
        started,
        loaded: None,
        iterations: 0,
        records: 0,
        trouble: None,
        warnings: Vec::new(),
        mirror: MirrorProgress::default(),
        steering: Steering::default(),
    };
    let mut end = run.work()?;
    // What the tick wrote after its last iteration, such as a wait or a
    // pause, reaches the copy at the remote before the engine rests.
    if run.mirror_at_rest()? {
        end = TickEnd::Idle {
            reason: IdleReason::Halted,
        };
    }
    Ok(TickReport {
        end,
        iterations: run.iterations,
        records: run.records,
        trouble: run.trouble,
        warnings: run.warnings,
    })
}

/// What [`Run::ready`] found.
enum Readied {
    /// The tick had the configuration already.
    Already,
    /// The configuration was read now.
    Loaded,
    /// The configuration was read, and the look at the copy of the journal
    /// that follows the first reading halted the campaign.
    Halted,
}

/// The variables that hold credentials: those an agent or a gate gets to
/// see and whose names say so, and those the engine itself uses.
fn secret_variables(config: &Config) -> Vec<&str> {
    const MARKS: [&str; 6] = ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"];
    let mut names: Vec<&str> = config
        .executors
        .iter()
        .flat_map(|executor| executor.env_allow.iter())
        .chain(&config.sandbox.env_allow)
        .map(String::as_str)
        .filter(|name| {
            let upper = name.to_ascii_uppercase();
            MARKS.iter().any(|mark| upper.contains(mark))
        })
        .collect();
    // The forge's token is the engine's own, and no agent or gate is given
    // it; a change that holds it all the same has no business being pushed.
    names.push(DEFAULT_FORGE_TOKEN_ENV);
    // So are the keys of the model servers it asks itself.
    names.extend(
        config
            .executors
            .iter()
            .filter_map(|executor| executor.api.as_ref()?.api_key_env.as_deref()),
    );
    if let ForgeConfig::Github(github) = &config.forge {
        names.push(&github.token_env);
    }
    names.sort_unstable();
    names.dedup();
    names
}

/// The values of these variables in the engine's environment.
fn known_secrets(config: &Config, host: &dyn Host) -> Vec<Vec<u8>> {
    secret_variables(config)
        .into_iter()
        .filter_map(|name| host.env_var(name))
        .filter(|value| value.len() >= treadmill_core::MIN_KNOWN_SECRET_LEN)
        .collect()
}

/// What a look at the forge between two phases came to.
pub(crate) enum Asked<T> {
    /// The forge answered.
    Answer(T),
    /// The forge takes no more requests before this time.
    LimitedUntil(Timestamp),
}

impl Run<'_> {
    fn work(&mut self) -> Result<TickEnd, EngineError> {
        loop {
            if let Some(request) = self.world.host.stop_request() {
                return self.honour(&request);
            }
            if self.world.cancel.is_cancelled() {
                return Ok(TickEnd::Interrupted);
            }
            match rest(self.state(), self.now()) {
                Some(Action::Idle { reason }) => return Ok(TickEnd::Idle { reason }),
                Some(Action::ClearWait) => {
                    let for_a_person = self
                        .state()
                        .wait
                        .as_ref()
                        .map(|wait| wait.reason.clone())
                        .filter(|reason| waits_for_a_person(reason));
                    if let Some(reason) = for_a_person {
                        // The campaign still waits for a person. What ran
                        // out is the time the forge asked to be left alone
                        // for, so the look at the change is due again.
                        self.record(&Event::WaitSet {
                            until: None,
                            reason,
                            iter: None,
                        })?;
                    } else {
                        self.record(&Event::WaitCleared { iter: None })?;
                    }
                    // Time has passed; the base branch may have moved, and
                    // somebody may have asked the campaign to rest.
                    self.loaded = None;
                    self.steering.clear = false;
                    continue;
                }
                Some(Action::Wait {
                    until: None,
                    reason,
                }) if waits_for_a_person(&reason) => {
                    // Which forge to ask is in the configuration.
                    if matches!(self.ready()?, Readied::Halted) {
                        continue;
                    }
                    let over = if reason == WAIT_STOP {
                        self.stop_is_lifted()
                    } else {
                        self.review_is_over()
                    };
                    match self.unless_limited(over)? {
                        Asked::Answer(true) => {
                            self.record(&Event::WaitCleared { iter: None })?;
                            self.loaded = None;
                        }
                        Asked::Answer(false) => {
                            // Whoever asks the campaign to rest while it
                            // waits for somebody else reads that they
                            // were heard.
                            if reason != WAIT_STOP {
                                self.glance_at_the_signals();
                            }
                            return Ok(TickEnd::Waiting {
                                until: None,
                                reason,
                            });
                        }
                        // The wait is for the person still, and it now says
                        // when the forge may be asked again. A wait for the
                        // limit alone would forget that there is a change
                        // to clear away once the person has decided.
                        Asked::LimitedUntil(until) => self.record(&Event::WaitSet {
                            until: Some(until),
                            reason,
                            iter: None,
                        })?,
                    }
                    continue;
                }
                Some(Action::Wait { until, reason }) => {
                    return Ok(TickEnd::Waiting { until, reason });
                }
                _ => {}
            }
            if self.out_of_time() {
                return Ok(TickEnd::TimeLimit);
            }
            match self.ready()? {
                Readied::Already => {}
                // A forge that cannot be set up is found out now, and not
                // after an agent has worked for an hour.
                Readied::Loaded => {
                    self.forge_between()?;
                }
                // The top of the loop finds the halt and ends the tick.
                Readied::Halted => continue,
            }
            let policy = match &self.loaded {
                Some(loaded) => loaded.config.policy,
                None => continue,
            };
            let action = decide(self.state(), self.now(), &policy);
            match &action {
                // `rest` has the first word on these at the top of the loop.
                Action::Idle { .. } | Action::Wait { .. } | Action::ClearWait => {}
                Action::StartIteration { iter } => {
                    // The limit is on iterations. What the last one leads
                    // to, a halt or a wait, is still put on record: whoever
                    // looks at the campaign next sees where it stands.
                    let enough = self
                        .options
                        .max_iterations
                        .is_some_and(|max| self.iterations >= max);
                    // The top of the loop finds the wait and ends the tick.
                    if !enough && self.held_back()? {
                        continue;
                    }
                    match self.unless_limited(self.previous_change_is_open(*iter))? {
                        Asked::Answer(Some(reason)) => self.record(&Event::WaitSet {
                            until: None,
                            reason: reason.to_owned(),
                            iter: None,
                        })?,
                        Asked::Answer(None) if enough => return Ok(TickEnd::IterationLimit),
                        Asked::Answer(None) => {
                            self.record(&Event::IterationStarted { iter: *iter })?;
                        }
                        // The top of the loop finds the wait and ends the
                        // tick; the iteration starts after it.
                        Asked::LimitedUntil(until) => self.record(&Event::WaitSet {
                            until: Some(until),
                            reason: WAIT_RATE_LIMIT.to_owned(),
                            iter: None,
                        })?,
                    }
                }
                Action::StartPhase { iter, phase } | Action::ResumePhase { iter, phase, .. } => {
                    // What follows a merge of the engine's own goes on
                    // whoever asks the campaign to rest: the base branch
                    // is looked at, and the merge undone when it broke it.
                    let past_the_merge = *phase == Phase::Feedback && self.merge_was_asked_for();
                    if !past_the_merge && self.held_back()? {
                        continue;
                    }
                    if let Some(event) = action.event() {
                        self.record(&event)?;
                    }
                    if let Some(end) = self.run_phase(*iter, *phase)? {
                        return Ok(end);
                    }
                }
                Action::FinishIteration { .. } => {
                    if let Some(event) = action.event() {
                        self.record(&event)?;
                    }
                    self.iterations += 1;
                    // The next iteration reads the configuration afresh.
                    self.loaded = None;
                    // An iteration is whole: this is where the copy of the
                    // journal moves on. A copy that turns out to be another
                    // history halts the campaign before the next one starts.
                    self.sync_mirror()?;
                }
                Action::FailPhase { iter, phase, .. } => {
                    if *phase == Phase::Feedback {
                        self.dispose_of_a_merge(*iter)?;
                    }
                    if let Some(event) = action.event() {
                        self.record(&event)?;
                    }
                }
                Action::StartWait { .. }
                | Action::Pause { .. }
                | Action::Halt { .. }
                | Action::SkipPhase { .. } => {
                    if let Some(event) = action.event() {
                        self.record(&event)?;
                    }
                }
            }
        }
    }

    /// Reads the configuration when the tick does not have it. The first
    /// time in a tick, the copy of the journal at the remote is held
    /// against the journal right after: an engine whose campaign has been
    /// taken up somewhere else finds that out before it starts anything.
    fn ready(&mut self) -> Result<Readied, EngineError> {
        if self.loaded.is_some() {
            return Ok(Readied::Already);
        }
        let loaded = self.load()?;
        self.mirror.branch = loaded.config.ledger.mirror_branch.clone();
        self.mirror.secrets.clone_from(&loaded.secrets);
        self.loaded = Some(loaded);
        if !self.mirror.seen {
            self.mirror.seen = true;
            if self.sync_mirror()? {
                return Ok(Readied::Halted);
            }
        }
        Ok(Readied::Loaded)
    }

    /// Brings the copy of the journal at the remote up to the end of the
    /// journal. While an iteration is open the copy is only looked at: it
    /// moves from one finished iteration to the next, so that a journal
    /// that is read back from it never ends in the middle of one.
    ///
    /// Returns true when the copy holds another history than the journal
    /// and the campaign was halted for it. A copy that cannot be reached
    /// or written is a warning and nothing more: the journal on this disk
    /// is the truth, and the next tick tries again.
    fn sync_mirror(&mut self) -> Result<bool, EngineError> {
        if self.mirror.diverged {
            return Ok(false);
        }
        let Some(branch) = self.mirror.branch.clone() else {
            return Ok(false);
        };
        let found = if self.state().current().is_some() {
            self.world.mirror.look(&branch)
        } else {
            // Whether or not this works, it is not tried again in this
            // tick before there is more to copy.
            self.mirror.records = self.records;
            let known: Vec<&[u8]> = self.mirror.secrets.iter().map(Vec::as_slice).collect();
            self.world.mirror.publish(&branch, &known)
        };
        match found {
            Ok(MirrorState::Follows { .. }) => Ok(false),
            Ok(MirrorState::Diverged { detail }) => {
                self.mirror.diverged = true;
                if matches!(self.state().status, CampaignStatus::Halted { .. }) {
                    return Ok(false);
                }
                let detail = clip(
                    &format!(
                        "{detail}. Nothing was written to that branch. When the campaign runs \
                         from another state directory now, this one is to be retired. When the \
                         branch belongs to another campaign, name another one in [ledger] \
                         mirror_branch"
                    ),
                    MAX_NOTE_BYTES,
                );
                self.record(&Event::CampaignHalted {
                    reason: HaltReason::Fatal { detail },
                })?;
                Ok(true)
            }
            // The engine was asked to stop in the middle of it.
            Err(error) if error.interrupted => Ok(false),
            Err(error) => {
                let warning = clip(
                    &format!(
                        "the journal could not be copied to the branch {branch} at the remote: \
                         {}",
                        error.message
                    ),
                    MAX_NOTE_BYTES,
                );
                let said = self.mirror.warned.and_then(|at| self.warnings.get_mut(at));
                if let Some(said) = said {
                    *said = warning;
                } else {
                    self.mirror.warned = Some(self.warnings.len());
                    self.warnings.push(warning);
                }
                Ok(false)
            }
        }
    }

    /// The last look after the tick has come to rest: when no iteration is
    /// open and the tick has written records since it last set out to bring
    /// the copy up to date, it does so once more. Returns true when that
    /// halted the campaign.
    pub(crate) fn mirror_at_rest(&mut self) -> Result<bool, EngineError> {
        if self.world.cancel.is_cancelled()
            || self.state().current().is_some()
            || self.records == self.mirror.records
        {
            return Ok(false);
        }
        self.sync_mirror()
    }

    /// Does what an operator asked a busy engine to do: pause the campaign.
    fn honour(&mut self, request: &StopRequest) -> Result<TickEnd, EngineError> {
        let reason = clip(request.reason.trim(), 500);
        if matches!(self.state().status, CampaignStatus::Active) && self.state().campaign.is_some()
        {
            self.record(&Event::CampaignPaused {
                reason: reason.clone(),
            })?;
        }
        self.world.host.clear_stop_request()?;
        Ok(TickEnd::Paused { reason })
    }

    /// Says what became of a merge of the engine's own, before the feedback
    /// phase of `iter` is closed as failed without having said it.
    ///
    /// An iteration that ends without a disposition counts as one that
    /// left the base branch alone, and the next one starts. After a merge
    /// that is wrong, whichever way the phase came to fail: a step that
    /// failed for good outside what follows a merge, or an engine that died
    /// in the phase as often as a phase may be taken over.
    fn dispose_of_a_merge(&mut self, iter: u64) -> Result<(), EngineError> {
        let said = self
            .iteration()
            .is_none_or(|iteration| iteration.disposition.is_some());
        if !said && let Some(disposition) = self.left_by_merge() {
            self.record(&Event::ChangeDisposed { iter, disposition })?;
        }
        Ok(())
    }

    /// Runs a phase whose start record was just written, and records how it
    /// ended or why the engine let go of it. Returns the end of the tick
    /// when the tick ends here.
    fn run_phase(&mut self, iter: u64, phase: Phase) -> Result<Option<TickEnd>, EngineError> {
        // A phase takes its time: whatever is started after it is started
        // after another look at whether the campaign was asked to rest.
        self.steering.clear = false;
        let result = match phase {
            Phase::Plan => self.plan(iter),
            Phase::Build => self.build(iter),
            Phase::Experiment => self.experiment(iter),
            Phase::Feedback => self.feedback(iter),
        };
        match result.map_err(|flow| self.settled(flow)) {
            Ok(outcome) | Err(Flow::Finished(outcome)) => {
                if phase == Phase::Feedback && matches!(outcome, PhaseOutcome::Failed { .. }) {
                    self.dispose_of_a_merge(iter)?;
                }
                self.record(&Event::PhaseFinished {
                    iter,
                    phase,
                    outcome,
                })?;
                Ok(None)
            }
            Err(Flow::Fatal(error)) => Err(error),
            // `settled` has turned this into a wait.
            Err(Flow::Limited { .. }) => Ok(None),
            Err(Flow::Trouble { error, .. }) => {
                // Trouble outside a step: nothing to count, so it is only
                // written down, and the next tick tries again.
                self.trouble = Some(error.clone());
                self.record(&Event::PhaseSuspended {
                    iter,
                    phase,
                    reason: error,
                })?;
                Ok(Some(TickEnd::Interrupted))
            }
            Err(Flow::Wait {
                until,
                reason,
                note,
            }) => {
                self.record(&Event::WaitSet {
                    until,
                    reason: reason.to_owned(),
                    iter: None,
                })?;
                if reason == WAIT_ERROR {
                    self.trouble = Some(note.clone());
                }
                self.record(&Event::PhaseSuspended {
                    iter,
                    phase,
                    reason: note,
                })?;
                // The top of the loop finds the wait and ends the tick.
                Ok(None)
            }
            Err(Flow::Interrupted(reason)) => {
                self.record(&Event::PhaseSuspended {
                    iter,
                    phase,
                    reason,
                })?;
                if let Some(request) = self.world.host.stop_request() {
                    return self.honour(&request).map(Some);
                }
                Ok(Some(if self.world.cancel.is_cancelled() {
                    TickEnd::Interrupted
                } else if self.out_of_time() {
                    TickEnd::TimeLimit
                } else {
                    TickEnd::Interrupted
                }))
            }
        }
    }

    /// Tells a forge that takes no more requests from every other way a look
    /// at the forge between two phases can go. A limit is not a failure of
    /// the tick: the caller puts it on record as a wait, so that a tick a
    /// timer starts does not ask again before the forge said it may.
    pub(crate) fn unless_limited<T>(
        &self,
        asked: Result<T, EngineError>,
    ) -> Result<Asked<T>, EngineError> {
        match asked {
            Ok(answer) => Ok(Asked::Answer(answer)),
            Err(EngineError::Forge(ForgeError::RateLimited {
                retry_after,
                reset_at,
            })) => Ok(Asked::LimitedUntil(
                self.forge_limit_ends(retry_after, reset_at),
            )),
            Err(other) => Err(other),
        }
    }

    /// Whether a change of the iteration before `iter` still waits for a
    /// person, as the reason of the wait for it: [`WAIT_REVIEW`] for the
    /// change with its work, [`WAIT_REVERT`] for the change that undoes
    /// its merge. The next iteration would build on a base that is about
    /// to change, so it does not start.
    fn previous_change_is_open(&self, iter: u64) -> Result<Option<&'static str>, EngineError> {
        if iter <= 1 {
            // Nothing came before. The forge is asked all the same, about
            // the branch this iteration will use: a campaign whose forge
            // cannot be reached, or does not accept its token, finds that
            // out here and not after its first agent has done its work.
            self.forge_between()?.find_change(&names::branch(iter))?;
            return Ok(None);
        }
        let forge = self.forge_between()?;
        let change = forge.find_change(&names::branch(iter - 1))?;
        match change.map(|change| change.state) {
            Some(ChangeState::Open) => Ok(Some(WAIT_REVIEW)),
            // A merge the engine wanted undone waits as well, in the change
            // that undoes it.
            Some(ChangeState::Merged { .. }) => Ok(forge
                .find_change(&names::revert_branch(iter - 1))?
                .filter(|undoing| undoing.state == ChangeState::Open)
                .map(|_| WAIT_REVERT)),
            Some(ChangeState::Closed { .. }) | None => Ok(None),
        }
    }

    /// Looks at the change the campaign waits for a person to decide, and
    /// clears away its branches when the person has decided. After a merge
    /// the engine could not undo by itself, that change is the one that
    /// undoes the merge.
    fn review_is_over(&self) -> Result<bool, EngineError> {
        let previous = self.state().next_iter.saturating_sub(1);
        if previous == 0 {
            return Ok(true);
        }
        let forge = self.forge_between()?;
        let Some(change) = forge.find_change(&names::branch(previous))? else {
            return Ok(true);
        };
        match change.state {
            ChangeState::Open => Ok(false),
            ChangeState::Merged { .. } => {
                // What waits may be the change that undoes this merge. Its
                // branch goes once a person has merged or closed it.
                let undoing = forge.find_change(&names::revert_branch(previous))?;
                if undoing.is_some_and(|undoing| undoing.state == ChangeState::Open) {
                    return Ok(false);
                }
                self.world.workspace.drop_revert_branch(previous)?;
                self.world.workspace.drop_remote_branch(previous)?;
                self.world.workspace.drop_local_branch(previous)?;
                Ok(true)
            }
            ChangeState::Closed { .. } => {
                // The local branch stays: the work was not taken, and
                // somebody may still want to look at it.
                self.world.workspace.drop_remote_branch(previous)?;
                Ok(true)
            }
        }
    }

    fn load(&self) -> Result<Loaded, EngineError> {
        load(self.state(), self.world.host, self.world.workspace)
    }
}

impl<'a> Run<'a> {
    /// The forge of the configuration that is loaded, for what the tick
    /// does between two phases.
    pub(crate) fn forge_between(&self) -> Result<Masked<'a>, EngineError> {
        let loaded = self.loaded.as_ref().ok_or_else(|| {
            EngineError::Config("the configuration was not loaded before the forge".to_owned())
        })?;
        let forge = self.world.forges.select(&loaded.config.forge)?;
        Ok(Masked::new(forge, &loaded.secrets))
    }
}

/// Reads the configuration a tick would work with right now, and the commit
/// of the base branch it comes from, without doing anything else. This is
/// what `treadmill doctor` shows.
///
/// # Errors
///
/// Returns what a tick would fail with: the campaign has no repository,
/// the remote cannot be reached, or the configuration cannot be used.
pub fn read_configuration(
    state: &CampaignState,
    host: &dyn Host,
    workspace: &dyn Workspace,
) -> Result<(Oid, Config), EngineError> {
    load(state, host, workspace).map(|loaded| (loaded.base, loaded.config))
}

/// Reads the configuration and what belongs to it from the base branch.
///
/// An iteration keeps the configuration it started with: once its working
/// tree exists, the commit that tree started from is the one that is read,
/// whatever has been merged since.
fn load(
    state: &CampaignState,
    host: &dyn Host,
    workspace: &dyn Workspace,
) -> Result<Loaded, EngineError> {
    let config_error = |text: String| EngineError::Config(text);
    let Some(info) = &state.campaign else {
        return Err(config_error("there is no campaign".to_owned()));
    };
    let source = info.source.as_ref().ok_or(EngineError::NotAttached)?;

    let pinned = state
        .current()
        .and_then(|iteration| match iteration.steps.get("plan.tree") {
            Some(StepState::Done { result }) => result.get("base")?.as_str()?.parse().ok(),
            _ => None,
        });
    let base: Oid = match pinned {
        Some(pinned) => pinned,
        None => workspace.fetch_base()?.ok_or_else(|| {
            config_error(format!(
                "the repository {} has no branch {:?}",
                source.repo, source.base
            ))
        })?,
    };
    let at = format!(
        "{CONFIG_FILE} at commit {} of {}",
        base.short(12),
        source.base
    );

    let bytes = workspace
        .file_at(&base, CONFIG_FILE)?
        .ok_or_else(|| config_error(format!("there is no {at}")))?;
    let text =
        String::from_utf8(bytes).map_err(|_| config_error(format!("{at} is not UTF-8 text")))?;
    let config =
        Config::from_toml_str(&text).map_err(|error| config_error(format!("{at}:\n{error}")))?;

    let mut problems = Vec::new();
    if config.campaign.name != info.name {
        problems.push(format!(
            "campaign.name: the file is for the campaign {:?}, and this is {:?}",
            config.campaign.name, info.name
        ));
    }
    if config.campaign.base_branch != source.base {
        problems.push(format!(
            "campaign.base_branch: the file says {:?}, and the campaign is attached to {:?}",
            config.campaign.base_branch, source.base
        ));
    }
    if config.phases.is_none() {
        problems.push(
            "executor: no executor is defined, so nothing can plan or build; add an \
             [executor.<name>] table"
                .to_owned(),
        );
    }
    if !problems.is_empty() {
        return Err(config_error(format!("{at}:\n{}", problems.join("\n"))));
    }

    let prompts = Prompts::load(|path| {
        workspace
            .file_at(&base, path)
            .map_err(|error| error.message)
    })
    .map_err(|error| config_error(format!("at commit {}: {error}", base.short(12))))?;

    let mission = workspace
        .file_at(&base, &config.campaign.mission_file)?
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .map_or_else(
            || info.mission.clone(),
            |text| clip(&text, MAX_MISSION_BYTES),
        );

    Ok(Loaded {
        secrets: known_secrets(&config, host),
        campaign: info.name.clone(),
        base,
        config,
        prompts,
        mission,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code")]

    use super::*;

    #[test]
    fn the_keys_of_model_servers_are_among_the_known_secrets() {
        let config = Config::from_toml_str(
            "version = 1\n[campaign]\nname = \"t\"\n\
             [executor.local]\nkind = \"openai-compat\"\n\
             base_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
             api_key_env = \"MODEL_SERVER\"\n\
             [executor.cloud]\nkind = \"command\"\nargv = [\"agent\"]\n\
             env_allow = [\"CLOUD_API_KEY\", \"EDITOR\"]\n\
             [phase.plan]\nexecutor = \"cloud\"\n\
             [phase.build]\nexecutor = \"local\"\n\
             [phase.feedback]\nexecutor = \"cloud\"\n",
        )
        .unwrap();
        assert_eq!(
            secret_variables(&config),
            ["CLOUD_API_KEY", "MODEL_SERVER", DEFAULT_FORGE_TOKEN_ENV]
        );
    }
}
