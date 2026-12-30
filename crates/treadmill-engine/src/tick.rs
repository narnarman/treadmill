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
//! # Several iterations at a time
//!
//! With `loop.lanes` above one, every phase runs in a thread of its own, and
//! the tick itself only gives out the work: it asks
//! [`decide_each`] what each open iteration
//! needs, starts what can be started, and waits for the lanes to come back.
//! How the lanes share the ledger and the repository is in `floor.rs`. A
//! wait is then the affair of the iteration that waits: the tick ends only
//! when nothing beside it can go on. When the tick has to end, each lane
//! lets go of its phase at the next step, and the tick waits for that.
//!
//! # Being asked to rest
//!
//! Before the tick starts an iteration or a phase, it looks whether a
//! person asked through the forge that the campaign rest. What it does
//! about the answer is in [`crate::steering`].

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::thread::{self, Scope};
use std::time::Duration;

use serde::Serialize;
use treadmill_core::{
    Action, CampaignState, CampaignStatus, Config, DEFAULT_FORGE_TOKEN_ENV, Disposition, Event,
    ForgeConfig, HaltReason, IdleReason, Phase, PhaseOutcome, Policy, SURFACE_FILE, StepState,
    Timestamp, WAIT_ERROR, WAIT_RATE_LIMIT, WAIT_REVERT, WAIT_REVIEW, WAIT_STOP, decide_each, rest,
    waits_for_a_person,
};
use treadmill_forge::{ChangeState, Forge, ForgeError};
use treadmill_git::Oid;
use treadmill_proc::Cancel;

use crate::error::EngineError;
use crate::floor::{FOREMAN, Floor, Held, Left};
use crate::names::{self, CONFIG_FILE};
use crate::outgoing::Masked;
use crate::phases::{holds_the_line, landing, merge_was_asked_for};
use crate::ports::{
    Forges, Host, JournalMirror, Ledger, MirrorState, Runner, StopRequest, Workspace,
};
use crate::prompts::Prompts;
use crate::report::Summary;
use crate::run::{Flow, Loaded, MAX_NOTE_BYTES, MirrorProgress, Run, clip};
use crate::steering::Steering;

/// How long a change that lies with a person is left alone before a tick
/// that has other work to do looks at it again.
const LOOK_AT_CHANGES: Duration = Duration::from_secs(2 * 60);

/// How long a campaign with several lanes may go on without a moment in
/// which no iteration is open, when it keeps a copy of its journal at the
/// remote. The copy is only written in such a moment.
const COPY_AT_LEAST_EVERY: Duration = Duration::from_secs(60 * 60);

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

/// The world without the ledger: what every lane has at hand.
#[derive(Clone, Copy)]
pub(crate) struct Outside<'a> {
    pub(crate) host: &'a dyn Host,
    pub(crate) workspace: &'a dyn Workspace,
    pub(crate) runner: &'a dyn Runner,
    pub(crate) forges: &'a dyn Forges,
    pub(crate) mirror: &'a dyn JournalMirror,
    pub(crate) cancel: &'a Cancel,
}

/// Limits of one tick.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TickOptions {
    /// Time after which the tick starts no further step. A step that is
    /// running is not cut short by it, and one step is taken however short
    /// the time is. `None` means no limit.
    pub time_limit: Option<Duration>,
    /// Iterations after which the tick ends. `None` means no limit.
    pub max_iterations: Option<u64>,
    /// For simulations, which have to do the same thing twice in the same
    /// way: the lanes take turns in an order that is drawn from this
    /// number, and only one thing happens at a time. `None` lets the lanes
    /// work at the same time.
    pub turns: Option<u64>,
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
    let World {
        host,
        ledger,
        workspace,
        runner,
        forges,
        mirror,
        cancel,
    } = world;
    let world = Outside {
        host,
        workspace,
        runner,
        forges,
        mirror,
        cancel,
    };
    let floor = Floor::new(ledger, options.turns);
    let worked = thread::scope(|scope| {
        // The lanes are threads of this scope, and the scope waits for
        // them. Should the tick itself panic, they have to be told.
        let worked = catch_unwind(AssertUnwindSafe(|| {
            let mut run = Run::new(world, floor.take(FOREMAN), options.clone(), started);
            let mut end = run.work(scope)?;
            // What the tick wrote after its last iteration, such as a wait
            // or a pause, reaches the copy at the remote before the engine
            // rests.
            if run.mirror_at_rest()? {
                end = TickEnd::Idle {
                    reason: IdleReason::Halted,
                };
            }
            Ok::<_, EngineError>((end, run.iterations))
        }));
        if worked.is_err() {
            floor.abandon();
        }
        worked
    });
    let (end, iterations) = worked.unwrap_or_else(|panic| resume_unwind(panic))?;
    let common = floor.into_common();
    Ok(TickReport {
        end,
        iterations,
        records: common.records,
        trouble: common.trouble,
        warnings: common.warnings,
    })
}

/// Runs a phase in a lane of its own, whose start is on record.
fn lane<'a>(
    floor: &Floor<'a>,
    world: Outside<'a>,
    options: TickOptions,
    started: Timestamp,
    loaded: Arc<Loaded>,
    iter: u64,
    phase: Phase,
) {
    let left = catch_unwind(AssertUnwindSafe(|| {
        let mut run = Run::new(world, floor.take(iter), options, started);
        run.iter = Some(iter);
        run.loaded = Some(loaded);
        run.run_phase(iter, phase)
    }));
    floor.leave(
        iter,
        match left {
            Ok(Ok(None)) => Left::Settled,
            Ok(Ok(Some(end))) => Left::Ends(end),
            Ok(Err(error)) => Left::Failed(error),
            Err(panic) => Left::Panicked(panic),
        },
    );
}

/// What [`Run::ready`] found.
#[derive(PartialEq, Eq)]
enum Readied {
    /// The configuration is there.
    Yes,
    /// The configuration was read, and the look at the copy of the journal
    /// that follows the first reading halted the campaign.
    Halted,
}

/// What [`Run::review_is_over`] found.
enum Review {
    /// The change still waits for a person.
    Open,
    /// Nobody has to decide any more, and this is what was decided, where
    /// that is known.
    Over(Option<Disposition>),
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

impl<'f, 'a> Run<'f, 'a> {
    fn new(
        world: Outside<'a>,
        floor: Held<'f, 'a>,
        options: TickOptions,
        started: Timestamp,
    ) -> Self {
        Self {
            world,
            floor,
            options,
            started,
            iter: None,
            loaded: None,
            configs: BTreeMap::new(),
            looked: BTreeMap::new(),
            iterations: 0,
            mirror: MirrorProgress::default(),
            steering: Steering::default(),
        }
    }

    /// Does what there is to do until the campaign comes to rest, and waits
    /// for the lanes before it says so.
    fn work<'scope>(&mut self, scope: &'scope Scope<'scope, '_>) -> Result<TickEnd, EngineError>
    where
        'f: 'scope,
        'a: 'scope,
    {
        let mut end = loop {
            match self.next(scope) {
                Ok(None) => {}
                Ok(Some(end)) => break Ok(end),
                Err(error) => break Err(error),
            }
        };
        self.floor.ending = true;
        while !self.floor.running.is_empty() {
            self.floor.pause();
        }
        for left in std::mem::take(&mut self.floor.left) {
            match left {
                Left::Panicked(panic) => resume_unwind(panic),
                Left::Failed(error) if end.is_ok() => end = Err(error),
                Left::Failed(_) | Left::Ends(_) | Left::Settled => {}
            }
        }
        if matches!(end, Ok(TickEnd::Interrupted | TickEnd::TimeLimit))
            && let Some(request) = self.world.host.stop_request()
        {
            return self.honour(&request);
        }
        end
    }

    /// Does the next thing there is to do, or waits a moment for the lanes
    /// when there is nothing. Returns the end of the tick when it has come.
    fn next<'scope>(
        &mut self,
        scope: &'scope Scope<'scope, '_>,
    ) -> Result<Option<TickEnd>, EngineError>
    where
        'f: 'scope,
        'a: 'scope,
    {
        while let Some(left) = self.floor.left.pop() {
            match left {
                Left::Settled => {}
                Left::Ends(end) => return Ok(Some(end)),
                Left::Failed(error) => return Err(error),
                Left::Panicked(panic) => {
                    self.floor.left.push(Left::Panicked(panic));
                    return Ok(Some(TickEnd::Interrupted));
                }
            }
        }
        if self.world.host.stop_request().is_some() || self.world.cancel.is_cancelled() {
            return Ok(Some(TickEnd::Interrupted));
        }
        let mut rested = rest(self.state(), self.now());
        match rested {
            Some(Action::ClearWait { iter }) => {
                self.clear_wait(iter)?;
                return Ok(None);
            }
            // The campaign rests as soon as the lanes have come to an end
            // with what they are doing.
            Some(Action::Idle { .. }) if self.is_busy() => {
                self.floor.pause();
                return Ok(None);
            }
            Some(Action::Idle { reason }) => return Ok(Some(TickEnd::Idle { reason })),
            _ => {}
        }
        if self.state().wait.is_some() {
            if self.is_busy() {
                self.floor.pause();
                return Ok(None);
            }
            if let Some(Action::Wait {
                until: None,
                reason,
            }) = &rested
                && reason == WAIT_STOP
                && !self.still_asked_to_rest()?
            {
                return Ok(None);
            }
        } else if self.look_at_the_changes()? {
            // How many lanes there are is known by now, and there may be
            // one that has nothing to wait for.
            rested = rest(self.state(), self.now());
        }
        match rested {
            Some(Action::Wait { until, reason }) => {
                return Ok(Some(TickEnd::Waiting { until, reason }));
            }
            Some(_) => return Ok(None),
            None => {}
        }
        if self.out_of_time() {
            return Ok(Some(TickEnd::TimeLimit));
        }
        // The next look finds the halt and ends the tick.
        if self.ready()? == Readied::Halted {
            return Ok(None);
        }
        self.note_a_stall()?;
        // What is an iteration's alone goes by the configuration it
        // started with.
        let open: Vec<u64> = self.state().open.keys().copied().collect();
        let mut own = BTreeMap::new();
        for iter in open {
            own.insert(iter, self.config_of(iter)?.config.policy);
        }
        let Some(loaded) = &self.loaded else {
            return Ok(None);
        };
        // The number of lanes is the one read last: it is the campaign's,
        // while its other limits are those of the oldest iteration at work.
        let policy = Policy {
            lanes: self.state().lanes,
            ..loaded.config.policy
        };
        for action in decide_each(self.state(), self.now(), &policy, &own) {
            if self.may_be_done_now(&action) {
                return self.carry_out(&action, scope);
            }
        }
        if self.is_busy() {
            self.floor.pause();
            return Ok(None);
        }
        // What is left stands back for an iteration that waits.
        Ok(Some(match self.state().nearest_wait() {
            Some((_, wait)) => TickEnd::Waiting {
                until: wait.until,
                reason: wait.reason.clone(),
            },
            None => TickEnd::Interrupted,
        }))
    }

    /// Whether a phase runs in a lane of its own right now.
    fn is_busy(&self) -> bool {
        !self.floor.running.is_empty()
    }

    /// Whether something the core says comes next can be begun beside what
    /// the lanes are doing.
    ///
    /// Two of the four phases run in one lane at a time. Of two planners at
    /// work at the same time neither knows what the other will choose, and
    /// one would have planned in vain. And of two iterations that merge at
    /// the same time, neither could answer for what the base branch holds
    /// afterwards: the feedback phase ends with a look at that, and with
    /// the undoing of the merge when it broke something. Until an iteration
    /// that asked for its merge has said that the base branch is sound, or
    /// has ended, no other begins its feedback, not even while the first one
    /// waits. No other begins to plan either: a plan starts from the base
    /// branch, and work that starts from a broken one is turned down for
    /// what somebody else did. And none is opened: it takes the commit it
    /// starts from and its configuration along when it is.
    ///
    /// An iteration that was overtaken on its way to the base branch goes
    /// next: see [`holds_the_line`].
    fn may_be_done_now(&self, action: &Action) -> bool {
        let running = |phase: Phase| self.floor.running.values().any(|other| *other == phase);
        match action {
            Action::StartPhase { iter, phase } | Action::ResumePhase { iter, phase, .. } => {
                !self.floor.running.contains_key(iter)
                    && match phase {
                        Phase::Plan => {
                            !running(*phase)
                                && landing(self.state()).is_none_or(|landing| landing == *iter)
                        }
                        Phase::Feedback => {
                            !running(*phase)
                                && holds_the_line(self.state()).is_none_or(|first| first == *iter)
                        }
                        Phase::Build | Phase::Experiment => true,
                    }
            }
            Action::FailPhase { iter, .. }
            | Action::SkipPhase { iter, .. }
            | Action::FinishIteration { iter, .. } => !self.floor.running.contains_key(iter),
            // What the last iterations of the tick lead to is written down
            // once they are all over.
            Action::StartIteration { .. } => {
                self.state().open.is_empty()
                    || !(landing(self.state()).is_some() || self.enough() || self.copy_is_overdue())
            }
            Action::Wait { .. } => !self.is_busy(),
            _ => true,
        }
    }

    /// Whether the lanes should come to an end together, so that the copy of
    /// the journal can move on. An iteration that waits may do so for
    /// hours, and nobody stands idle for it.
    fn copy_is_overdue(&self) -> bool {
        self.mirror.branch.is_some()
            && !self.mirror.diverged
            && self.state().waits.is_empty()
            && self
                .state()
                .open_since
                .and_then(|since| since.checked_add(COPY_AT_LEAST_EVERY))
                .is_some_and(|due| self.now() >= due)
    }

    /// Whether the tick has done, or has begun, as many iterations as it
    /// may.
    fn enough(&self) -> bool {
        let open = u64::try_from(self.state().open.len()).unwrap_or(u64::MAX);
        self.options
            .max_iterations
            .is_some_and(|max| self.iterations.saturating_add(open) >= max)
    }

    /// Does one of the things the core says come next.
    fn carry_out<'scope>(
        &mut self,
        action: &Action,
        scope: &'scope Scope<'scope, '_>,
    ) -> Result<Option<TickEnd>, EngineError>
    where
        'f: 'scope,
        'a: 'scope,
    {
        match action {
            // `rest` has the first word on these.
            Action::Idle { .. } | Action::ClearWait { .. } => {}
            Action::Wait { until, reason } => {
                return Ok(Some(TickEnd::Waiting {
                    until: *until,
                    reason: reason.clone(),
                }));
            }
            Action::StartIteration { iter } => return self.start_iteration(*iter),
            Action::StartPhase { iter, phase } | Action::ResumePhase { iter, phase, .. } => {
                // What follows a merge of the engine's own goes on whoever
                // asks the campaign to rest: the base branch is looked at,
                // and the merge undone when it broke it.
                let past_the_merge = *phase == Phase::Feedback
                    && self
                        .state()
                        .iteration(*iter)
                        .is_some_and(merge_was_asked_for);
                if !past_the_merge && self.held_back()? {
                    return Ok(None);
                }
                // A plan starts from the base branch, and the feedback
                // merges into it.
                if !past_the_merge
                    && matches!(phase, Phase::Plan | Phase::Feedback)
                    && self.ask_about_the_ended()?
                {
                    return Ok(None);
                }
                let loaded = self.config_of(*iter)?;
                if let Some(event) = action.event() {
                    self.record(&event)?;
                }
                // A phase takes its time: whatever is started after it is
                // started after another look at whether the campaign was
                // asked to rest.
                self.steering.clear = false;
                if self.state().lanes <= 1 && !self.is_busy() {
                    self.iter = Some(*iter);
                    let mine = self.loaded.replace(loaded);
                    let left = self.run_phase(*iter, *phase);
                    self.loaded = mine;
                    self.iter = None;
                    return left;
                }
                let floor = self.floor.floor();
                Floor::enter(&mut self.floor, *iter, *phase);
                let (world, options, started) = (self.world, self.options.clone(), self.started);
                let (iter, phase) = (*iter, *phase);
                scope.spawn(move || lane(floor, world, options, started, loaded, iter, phase));
            }
            Action::FinishIteration { iter, .. } => {
                if let Some(event) = action.event() {
                    self.record(&event)?;
                }
                self.iterations += 1;
                // The next iteration reads the configuration afresh.
                self.configs.remove(iter);
                self.loaded = None;
                // An iteration is whole: this is where the copy of the
                // journal moves on, unless another one is open. A copy that
                // turns out to be another history halts the campaign before
                // the next one starts.
                if self.state().open.is_empty() {
                    self.sync_mirror()?;
                }
            }
            Action::FailPhase { iter, phase, .. } => {
                if *phase == Phase::Feedback {
                    self.iter = Some(*iter);
                    let disposed = self.dispose_of_a_merge(*iter);
                    self.iter = None;
                    disposed?;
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
        Ok(None)
    }

    /// Starts an iteration, unless something turns up that comes first: a
    /// request to rest, or a change of an earlier iteration that lies with
    /// a person.
    fn start_iteration(&mut self, iter: u64) -> Result<Option<TickEnd>, EngineError> {
        // The limit is on iterations. What the last one leads to, a halt or
        // a wait, is still put on record: whoever looks at the campaign
        // next sees where it stands.
        let enough = self.enough();
        // The next look finds the wait and ends the tick.
        if !enough && self.held_back()? {
            return Ok(None);
        }
        if self.ask_about_the_ended()? {
            // That took a lane, or the forge takes no more requests.
            // Whether there is something else to do is for the core to say.
            return Ok(None);
        }
        if iter <= 1 {
            // Nothing came before. The forge is asked all the same, about
            // the branch this iteration will use: a campaign whose forge
            // cannot be reached, or does not accept its token, finds that
            // out here and not after its first agent has done its work.
            let asked = self
                .forge_between()
                .and_then(|forge| Ok(forge.find_change(&names::branch(iter))?));
            if let Asked::LimitedUntil(until) = self.unless_limited(asked)? {
                self.wait_for_the_forge(until)?;
                return Ok(None);
            }
        }
        if enough {
            return Ok(Some(TickEnd::IterationLimit));
        }
        // The configuration at hand is that of the oldest open iteration.
        // Without one, it was read for this one.
        let loaded = match &self.loaded {
            Some(loaded) if self.state().open.is_empty() => Arc::clone(loaded),
            _ => {
                let loaded = self.load(None)?;
                let lanes = self.state().lanes;
                self.note_lanes(&loaded)?;
                if self.state().lanes < lanes {
                    // There may be no room for it any more.
                    return Ok(None);
                }
                loaded
            }
        };
        self.record(&Event::IterationStarted { iter })?;
        self.configs.insert(iter, loaded);
        Ok(None)
    }

    /// Asks about the changes of the iterations that have ended and left
    /// them to a person, and puts the wait for each on record that is still
    /// open. Until then nobody knows whether the merge of such an iteration
    /// is to be undone, and with it whether the base branch is sound.
    /// Returns true when there is a wait on record that was not there.
    fn ask_about_the_ended(&mut self) -> Result<bool, EngineError> {
        let ended: Vec<u64> = self
            .state()
            .undecided
            .keys()
            .copied()
            .filter(|ended| !self.state().waits.contains_key(ended))
            .collect();
        let mut one_is_open = false;
        for ended in ended {
            match self.unless_limited(self.lies_with_a_person(ended))? {
                Asked::Answer(None) => {}
                Asked::Answer(Some(reason)) => {
                    one_is_open = true;
                    self.record(&Event::WaitSet {
                        until: None,
                        reason: reason.to_owned(),
                        iter: Some(ended),
                    })?;
                }
                Asked::LimitedUntil(until) => {
                    self.wait_for_the_forge(until)?;
                    return Ok(true);
                }
            }
        }
        Ok(one_is_open)
    }

    /// Nothing goes on before the forge takes requests again.
    fn wait_for_the_forge(&mut self, until: Timestamp) -> Result<(), EngineError> {
        self.record(&Event::WaitSet {
            until: Some(until),
            reason: WAIT_RATE_LIMIT.to_owned(),
            iter: None,
        })
    }

    /// Records that a wait is over whose time has passed.
    fn clear_wait(&mut self, iter: Option<u64>) -> Result<(), EngineError> {
        // Time has passed; the base branch may have moved, and somebody may
        // have asked the campaign to rest.
        self.loaded = None;
        self.steering.clear = false;
        if let Some(iter) = &iter {
            self.configs.remove(iter);
            self.looked.remove(iter);
        }
        let wait = match &iter {
            Some(iter) => self.state().waits.get(iter),
            None => self.state().wait.as_ref(),
        };
        let for_a_person = wait
            .map(|wait| wait.reason.clone())
            .filter(|reason| waits_for_a_person(reason));
        self.record(&match for_a_person {
            // It still waits for a person. What ran out is the time the
            // forge asked to be left alone for, so the look at the change
            // is due again.
            Some(reason) => Event::WaitSet {
                until: None,
                reason,
                iter,
            },
            None => Event::WaitCleared { iter, change: None },
        })
    }

    /// Looks again for a campaign that rests because it was asked to.
    /// Returns true when it still does and the tick is over, and false when
    /// the state has changed.
    fn still_asked_to_rest(&mut self) -> Result<bool, EngineError> {
        // Which forge to ask is in the configuration.
        if self.ready()? == Readied::Halted {
            return Ok(false);
        }
        let lifted = self.stop_is_lifted();
        match self.unless_limited(lifted)? {
            Asked::Answer(true) => {
                self.record(&Event::WaitCleared {
                    iter: None,
                    change: None,
                })?;
                self.loaded = None;
                Ok(false)
            }
            Asked::Answer(false) => Ok(true),
            Asked::LimitedUntil(until) => {
                self.record(&Event::WaitSet {
                    until: Some(until),
                    reason: WAIT_STOP.to_owned(),
                    iter: None,
                })?;
                Ok(false)
            }
        }
    }

    /// Looks at the changes that lie with a person, those it has not looked
    /// at for a while. Returns true when it looked at one.
    fn look_at_the_changes(&mut self) -> Result<bool, EngineError> {
        let now = self.now();
        let due: Vec<(u64, String)> = self
            .state()
            .waits
            .iter()
            .filter(|(_, wait)| wait.until.is_none() && waits_for_a_person(&wait.reason))
            .filter(|(iter, _)| {
                self.looked.get(iter).is_none_or(|at| {
                    at.checked_add(LOOK_AT_CHANGES)
                        .is_some_and(|due| now >= due)
                })
            })
            .map(|(iter, wait)| (*iter, wait.reason.clone()))
            .collect();
        if due.is_empty() {
            return Ok(false);
        }
        if self.ready()? == Readied::Halted {
            return Ok(true);
        }
        let mut one_is_open = false;
        let mut one_is_over = false;
        for (iter, reason) in due {
            self.looked.insert(iter, now);
            match self.unless_limited(self.review_is_over(iter))? {
                Asked::Answer(Review::Over(change)) => {
                    // Before the record: once that is there, nobody comes
                    // back to this change.
                    if let Some(change) = change {
                        self.note_the_decision(iter, change);
                    }
                    self.record(&Event::WaitCleared {
                        iter: Some(iter),
                        change,
                    })?;
                    one_is_over = true;
                    self.steering.clear = false;
                }
                Asked::Answer(Review::Open) => one_is_open = true,
                // The wait is for the person still, and it now says when
                // the forge may be asked again. A wait for the limit alone
                // would forget that there is a change to clear away once
                // the person has decided.
                Asked::LimitedUntil(until) => self.record(&Event::WaitSet {
                    until: Some(until),
                    reason,
                    iter: Some(iter),
                })?,
            }
        }
        // Whoever asks the campaign to rest while it waits for somebody
        // else reads that they were heard.
        if one_is_open && self.loaded.is_some() && rest(self.state(), now).is_some() {
            self.glance_at_the_signals();
        }
        // The base branch may have the change now.
        if one_is_over && self.state().open.is_empty() {
            self.loaded = None;
        }
        Ok(true)
    }

    /// Reads the configuration when the tick does not have it. The first
    /// time in a tick, the copy of the journal at the remote is held
    /// against the journal right after: an engine whose campaign has been
    /// taken up somewhere else finds that out before it starts anything.
    fn ready(&mut self) -> Result<Readied, EngineError> {
        if self.loaded.is_some() {
            return Ok(Readied::Yes);
        }
        let oldest = self.state().open.keys().next().copied();
        let loaded = match oldest {
            Some(oldest) => self.config_of(oldest)?,
            None => self.load(None)?,
        };
        self.mirror.branch = loaded.config.ledger.mirror_branch.clone();
        if oldest.is_none() {
            self.note_lanes(&loaded)?;
        }
        self.loaded = Some(loaded);
        if !self.mirror.seen {
            self.mirror.seen = true;
            if self.sync_mirror()? {
                return Ok(Readied::Halted);
            }
        }
        // A forge that cannot be set up is found out now, and not after an
        // agent has worked for an hour.
        self.forge_between()?;
        Ok(Readied::Yes)
    }

    /// The configuration the open iteration `iter` works by.
    fn config_of(&mut self, iter: u64) -> Result<Arc<Loaded>, EngineError> {
        if let Some(loaded) = self.configs.get(&iter) {
            return Ok(Arc::clone(loaded));
        }
        let loaded = self.load(Some(iter))?;
        self.configs.insert(iter, Arc::clone(&loaded));
        Ok(loaded)
    }

    /// Puts on record how many lanes the campaign has by a configuration
    /// that was just read from the base branch.
    fn note_lanes(&mut self, loaded: &Loaded) -> Result<(), EngineError> {
        let lanes = loaded.config.policy.lanes.max(1);
        if lanes == self.state().lanes.max(1) {
            return Ok(());
        }
        self.record(&Event::LanesSet { lanes })
    }

    /// Puts on record, once, that the campaign merges changes and none of
    /// them moves a metric it ratchets. It goes on: what a program can say
    /// is that the numbers stand still, and whether that is a loop that
    /// runs in place or a mission that is fulfilled is for a person to
    /// say, who hears of it through this record.
    fn note_a_stall(&mut self) -> Result<(), EngineError> {
        let Some(loaded) = &self.loaded else {
            return Ok(());
        };
        let work = &self.state().work;
        let told = work.headway.as_ref().is_some_and(|headway| headway.told);
        match loaded.config.selection_in_force().stalled(work) {
            Some(merged) if !told => self.record(&Event::CampaignStalled { merged }),
            _ => Ok(()),
        }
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
            self.mirror.records = self.floor.records;
            let known: Vec<&[u8]> = self.floor.secrets.iter().map(Vec::as_slice).collect();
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
                let said = self
                    .mirror
                    .warned
                    .and_then(|at| self.floor.warnings.get_mut(at));
                if let Some(said) = said {
                    *said = warning;
                } else {
                    self.mirror.warned = Some(self.floor.warnings.len());
                    self.floor.warnings.push(warning);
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
            || self.floor.records == self.mirror.records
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
                self.floor.trouble = Some(error.clone());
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
                    // Whoever asks for rest asks it of the campaign. The
                    // rest is this iteration's own affair.
                    iter: (reason != WAIT_STOP).then_some(iter),
                })?;
                if reason == WAIT_ERROR {
                    self.floor.trouble = Some(note.clone());
                }
                self.record(&Event::PhaseSuspended {
                    iter,
                    phase,
                    reason: note,
                })?;
                // The tick ends once there is nothing beside it to do.
                Ok(None)
            }
            Err(Flow::Interrupted(reason)) => {
                self.record(&Event::PhaseSuspended {
                    iter,
                    phase,
                    reason,
                })?;
                // A request to stop is honoured when every lane has let go.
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

    /// Whether a change of the iteration `ended` still waits for a person,
    /// as the reason of the wait for it: [`WAIT_REVIEW`] for the change
    /// with its work, [`WAIT_REVERT`] for the change that undoes its merge.
    /// What is decided about it changes the base branch, so it holds the
    /// lane of the iteration.
    fn lies_with_a_person(&self, ended: u64) -> Result<Option<&'static str>, EngineError> {
        let forge = self.forge_between()?;
        let change = forge.find_change(&names::branch(ended))?;
        // A person may have been quicker than this look. The wait goes on
        // record all the same: the look that ends it says what they
        // decided, and clears the branches away.
        let unheard = self.state().left_to_a_person.contains(&ended);
        match change.map(|change| change.state) {
            Some(ChangeState::Open) => Ok(Some(WAIT_REVIEW)),
            // A merge the engine wanted undone waits as well, in the change
            // that undoes it.
            Some(ChangeState::Merged { .. }) => {
                Ok(match forge.find_change(&names::revert_branch(ended))? {
                    Some(undoing) if undoing.state == ChangeState::Open || unheard => {
                        Some(WAIT_REVERT)
                    }
                    None if unheard => Some(WAIT_REVIEW),
                    _ => None,
                })
            }
            Some(ChangeState::Closed { .. }) => Ok(unheard.then_some(WAIT_REVIEW)),
            None => Ok(None),
        }
    }

    /// Adds to the summary of the iteration `ended` what a person made of
    /// its change, so that the next planners do not read that it is still
    /// open. The ledger has the decision; this is only told again, so what
    /// goes wrong here is let go.
    fn note_the_decision(&self, ended: u64, change: Disposition) {
        let host = self.world.host;
        let path = names::summary_file(ended);
        let Ok(Some(bytes)) = host.read_record(&path) else {
            return;
        };
        if let Ok(mut summary) = serde_json::from_slice::<Summary>(&bytes)
            && summary.decided_by_a_person(change)
            && let Ok(bytes) = serde_json::to_vec_pretty(&summary)
        {
            let _ = host.write_record(&path, &bytes);
        }
    }

    /// Looks at the change of the iteration `ended` that waits for a person
    /// to decide, and clears away its branches when the person has decided.
    /// After a merge the engine could not undo by itself, that change is
    /// the one that undoes the merge.
    fn review_is_over(&self, ended: u64) -> Result<Review, EngineError> {
        let forge = self.forge_between()?;
        let Some(change) = forge.find_change(&names::branch(ended))? else {
            return Ok(Review::Over(None));
        };
        match change.state {
            ChangeState::Open => Ok(Review::Open),
            ChangeState::Merged { .. } => {
                // What waits may be the change that undoes this merge. Its
                // branch goes once a person has merged or closed it.
                let undoing = forge.find_change(&names::revert_branch(ended))?;
                let decided = match undoing.map(|undoing| undoing.state) {
                    Some(ChangeState::Open) => return Ok(Review::Open),
                    Some(ChangeState::Merged { .. }) => Some(Disposition::Reverted),
                    // Without the change that undoes it, the merge stays.
                    Some(ChangeState::Closed { .. }) | None => Some(Disposition::Merged),
                };
                // An iteration whose last phase failed for good did not get
                // to clear its working tree away, and a branch that is
                // checked out cannot be deleted.
                self.world.workspace.discard_tree(ended)?;
                self.world.workspace.drop_revert_branch(ended)?;
                self.world.workspace.drop_remote_branch(ended)?;
                self.world.workspace.drop_local_branch(ended)?;
                Ok(Review::Over(decided))
            }
            ChangeState::Closed { .. } => {
                // The local branch stays: the work was not taken, and
                // somebody may still want to look at it.
                self.world.workspace.discard_tree(ended)?;
                self.world.workspace.drop_remote_branch(ended)?;
                Ok(Review::Over(Some(Disposition::Closed)))
            }
        }
    }

    /// Reads the configuration: the one the open iteration `iter` started
    /// with, or the one the next iteration will.
    fn load(&mut self, iter: Option<u64>) -> Result<Arc<Loaded>, EngineError> {
        let loaded = load(self.state(), iter, self.world.host, self.world.workspace)?;
        for secret in &loaded.secrets {
            if !self.floor.secrets.contains(secret) {
                self.floor.secrets.push(secret.clone());
            }
        }
        Ok(Arc::new(loaded))
    }
}

impl<'a> Run<'_, 'a> {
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
    let oldest = state.current().map(|iteration| iteration.iter);
    load(state, oldest, host, workspace).map(|loaded| (loaded.base, loaded.config))
}

/// Reads the configuration and what belongs to it from the base branch.
///
/// An iteration keeps the configuration it started with: once its working
/// tree exists, the commit that tree started from is the one that is read,
/// whatever has been merged since.
fn load(
    state: &CampaignState,
    iter: Option<u64>,
    host: &dyn Host,
    workspace: &dyn Workspace,
) -> Result<Loaded, EngineError> {
    let config_error = |text: String| EngineError::Config(text);
    let Some(info) = &state.campaign else {
        return Err(config_error("there is no campaign".to_owned()));
    };
    let source = info.source.as_ref().ok_or(EngineError::NotAttached)?;

    let pinned = iter
        .and_then(|iter| state.iteration(iter))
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
    let surface = workspace
        .file_at(&base, SURFACE_FILE)?
        .map(String::from_utf8)
        .transpose()
        .map_err(|_| {
            config_error(format!(
                "{SURFACE_FILE} at commit {} is not UTF-8 text",
                base.short(12)
            ))
        })?;
    let config = Config::from_files(&text, surface.as_deref())
        .map_err(|error| config_error(format!("{at}:\n{error}")))?;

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
