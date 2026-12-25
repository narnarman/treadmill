//! One tick at work: the state it carries and the moves every phase uses.
//!
//! # Steps
//!
//! Everything a phase does to the world is a *step* with a name of its own
//! in the iteration: `build.commit`, `feedback.merge.1`. A step goes
//! through three records. `step.intent` is written before anything is
//! touched, `step.done` with the result once the effect is in place, and
//! `step.failed` when the world refused.
//!
//! [`Run::step`] is the only way a phase performs one, and it makes the
//! rule that the rest of the engine leans on: **a step whose `step.done`
//! is on record is never performed again; its recorded result is returned
//! instead.** A phase runner is therefore written as if it always ran from
//! the top. After a crash it does run from the top, and every step that had
//! finished answers from the ledger, until the runner arrives at the step
//! the dead engine was working on. That step is performed again, which is
//! why the action of every step has to be safe to repeat: it looks at the
//! world first and does only what is still missing.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use treadmill_agent::{AgentRequest, AgentStatus, Rendered};
use treadmill_core::{
    CampaignState, Config, Event, ExecutorConfig, FailureKind, GateConfig, IterationState, Phase,
    PhaseOutcome, SandboxConfig, StepState, Timestamp, Usage, WAIT_ERROR, WAIT_RATE_LIMIT,
};
use treadmill_failpoint::failpoint;
use treadmill_forge::ForgeError;
use treadmill_git::Oid;
use treadmill_proc::Sandbox;

use crate::error::EngineError;
use crate::experiments::{ExperimentReport, ExperimentRun};
use crate::floor::Held;
use crate::gates::{GateError, GateReport, GateRun};
use crate::names;
use crate::outgoing::Masked;
use crate::ports::{PortError, RecordError};
use crate::prompts::Prompts;
use crate::steering::Steering;
use crate::tick::{Outside, TickOptions};

/// The failpoint between the effect of a step and its `step.done` record.
/// With a count (`step.effect@3`) it names the third step this process
/// performs.
pub const STEP_EFFECT_FAILPOINT: &str = "step.effect";

/// How often a step may fail for a reason outside the work before the phase
/// is given up.
pub const MAX_STEP_FAILURES: u32 = 5;

/// How long the engine waits for an agent's usage limit when the agent does
/// not say when it resets.
pub const DEFAULT_RATE_LIMIT_WAIT: Duration = Duration::from_secs(15 * 60);

/// How long the engine waits before it asks a model server again that gave
/// no answer at all.
pub const UNAVAILABLE_WAIT: Duration = Duration::from_secs(5 * 60);

/// The longest wait for a usage limit the engine takes an agent's word for.
pub const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long the engine leaves a forge alone that takes no more requests
/// and does not say for how long.
pub const DEFAULT_FORGE_LIMIT_WAIT: Duration = Duration::from_secs(2 * 60);

/// Added to the moment a forge names for taking requests again, so that
/// the next request is not the one that arrives a moment too early.
const FORGE_LIMIT_SLACK: Duration = Duration::from_secs(5);

/// Longest text of an error or a summary that goes into a ledger record, in
/// bytes.
pub(crate) const MAX_NOTE_BYTES: usize = 600;

/// The wait before the next try of a step that has failed `failures` times:
/// one minute, then double each time.
pub(crate) fn retry_delay(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(5);
    Duration::from_secs(60 << doublings)
}

/// Cuts `text` to at most `max` bytes at a character boundary.
pub(crate) fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max.saturating_sub(3);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Why a phase runner returned without an outcome.
#[derive(Debug)]
pub(crate) enum Flow {
    /// The phase ends here, with this outcome.
    Finished(PhaseOutcome),
    /// Somebody asked the engine to stop. Nothing failed.
    Interrupted(String),
    /// The phase has to wait and goes on afterwards.
    Wait {
        until: Option<Timestamp>,
        reason: &'static str,
        note: String,
    },
    /// The forge takes no more requests for now. Nothing failed: it becomes
    /// a wait, and what was being done is done again afterwards.
    Limited {
        retry_after: Option<Duration>,
        reset_at: Option<u64>,
    },
    /// Something outside the work failed. Becomes a failed step and a wait,
    /// or the end of the phase when it has happened too often.
    Trouble { kind: FailureKind, error: String },
    /// The engine cannot go on at all.
    Fatal(EngineError),
}

impl Flow {
    /// The phase failed.
    pub(crate) fn failed(reason: FailureKind, detail: impl AsRef<str>) -> Self {
        Self::Finished(PhaseOutcome::Failed {
            reason,
            detail: clip(detail.as_ref(), MAX_NOTE_BYTES),
        })
    }

    fn trouble(error: impl AsRef<str>) -> Self {
        Self::Trouble {
            kind: FailureKind::Internal,
            error: clip(error.as_ref(), MAX_NOTE_BYTES),
        }
    }
}

impl From<EngineError> for Flow {
    fn from(error: EngineError) -> Self {
        Self::Fatal(error)
    }
}

impl From<PortError> for Flow {
    fn from(error: PortError) -> Self {
        if error.interrupted {
            Self::Interrupted("the engine was asked to stop".to_owned())
        } else {
            Self::trouble(error.message)
        }
    }
}

impl From<ForgeError> for Flow {
    fn from(error: ForgeError) -> Self {
        if error.is_interruption() {
            return Self::Interrupted("the engine was asked to stop".to_owned());
        }
        match error {
            ForgeError::RateLimited {
                retry_after,
                reset_at,
            } => Self::Limited {
                retry_after,
                reset_at,
            },
            other => Self::trouble(PortError::from_error(&other).message),
        }
    }
}

impl From<GateError> for Flow {
    fn from(error: GateError) -> Self {
        Self::trouble(PortError::from_error(&error).message)
    }
}

/// What a tick has read from the repository: the configuration and what
/// belongs to it, all from one commit of the base branch.
#[derive(Debug)]
pub(crate) struct Loaded {
    /// The commit everything here was read from.
    pub(crate) base: Oid,
    pub(crate) config: Config,
    pub(crate) prompts: Prompts,
    pub(crate) mission: String,
    pub(crate) campaign: String,
    /// Values of the engine's own environment that must not show up in a
    /// change.
    pub(crate) secrets: Vec<Vec<u8>>,
}

/// A tick at work, or one lane of it. `'f` is how long the floor is there
/// (see [`crate::floor`]), `'a` the world around the tick.
pub(crate) struct Run<'f, 'a> {
    pub(crate) world: Outside<'a>,
    /// What the lanes have in common, the ledger above all.
    pub(crate) floor: Held<'f, 'a>,
    pub(crate) options: TickOptions,
    pub(crate) started: Timestamp,
    /// The iteration this is about. `None` between the iterations.
    pub(crate) iter: Option<u64>,
    /// The configuration that iteration works by. For the tick itself, the
    /// one of the oldest open iteration, or of the next to start.
    pub(crate) loaded: Option<Arc<Loaded>>,
    /// The configurations of the open iterations, as far as this tick has
    /// read them.
    pub(crate) configs: BTreeMap<u64, Arc<Loaded>>,
    /// When this tick last looked at the changes that lie with a person.
    pub(crate) looked: BTreeMap<u64, Timestamp>,
    pub(crate) iterations: u64,
    /// How far this tick has got with the copy of the journal at the
    /// remote.
    pub(crate) mirror: MirrorProgress,
    /// What this tick knows about the place the campaign is steered from
    /// at its forge.
    pub(crate) steering: Steering,
}

/// What a tick knows about the copy of the journal at the remote.
#[derive(Debug, Default)]
pub(crate) struct MirrorProgress {
    /// The branch the copy is kept on, from the configuration that was
    /// read last. `None` when the campaign keeps no copy.
    pub(crate) branch: Option<String>,
    /// Whether this tick has held the copy against the journal yet.
    pub(crate) seen: bool,
    /// How many records this tick had written when it last set out to
    /// bring the copy up to date.
    pub(crate) records: u64,
    /// The copy was found to belong to another history. Nothing more is
    /// asked of it in this tick.
    pub(crate) diverged: bool,
    /// Where among the warnings of the tick the one about the copy is, once
    /// there is one. A tick says it once, as it stood last.
    pub(crate) warned: Option<usize>,
}

impl<'a> Run<'_, 'a> {
    /// The forge the configuration of this iteration asks for.
    ///
    /// What the engine writes there goes through [`Masked`] and has no
    /// credential in it that the engine can tell.
    pub(crate) fn forge(&self) -> Result<Masked<'a>, Flow> {
        let loaded = self.loaded()?;
        let forge = self
            .world
            .forges
            .select(&loaded.config.forge)
            .map_err(|error| Flow::Fatal(EngineError::Port(error)))?;
        Ok(Masked::new(forge, &loaded.secrets))
    }
}

impl Run<'_, '_> {
    pub(crate) fn now(&self) -> Timestamp {
        self.world.host.now()
    }

    /// Turns a forge that takes no more requests into the wait it asks
    /// for. Every other way of leaving a phase stays what it is.
    pub(crate) fn settled(&self, flow: Flow) -> Flow {
        let Flow::Limited {
            retry_after,
            reset_at,
        } = flow
        else {
            return flow;
        };
        Flow::Wait {
            until: Some(self.forge_limit_ends(retry_after, reset_at)),
            reason: WAIT_RATE_LIMIT,
            note: "the forge takes no more requests for now".to_owned(),
        }
    }

    /// When a forge that takes no more requests is asked again: after the
    /// time it named and a little more, after
    /// [`DEFAULT_FORGE_LIMIT_WAIT`] when it named none, and within
    /// [`MAX_RATE_LIMIT_WAIT`] whatever it named.
    pub(crate) fn forge_limit_ends(
        &self,
        retry_after: Option<Duration>,
        reset_at: Option<u64>,
    ) -> Timestamp {
        let now = self.now();
        let latest = now
            .checked_add(MAX_RATE_LIMIT_WAIT)
            .unwrap_or(Timestamp::MAX);
        let named = match (retry_after, reset_at) {
            (Some(wait), _) => now.checked_add(wait),
            (None, Some(seconds)) => i64::try_from(seconds)
                .ok()
                .and_then(|seconds| seconds.checked_mul(1_000_000))
                .and_then(Timestamp::from_micros),
            (None, None) => None,
        };
        named
            .filter(|until| *until > now)
            .and_then(|until| until.checked_add(FORGE_LIMIT_SLACK))
            .or_else(|| now.checked_add(DEFAULT_FORGE_LIMIT_WAIT))
            .map_or(latest, |until| until.min(latest))
    }

    pub(crate) fn state(&self) -> &CampaignState {
        self.floor.ledger.state()
    }

    pub(crate) fn iteration(&self) -> Option<&IterationState> {
        self.state().iteration(self.iter?)
    }

    /// Records one event.
    ///
    /// A text in it that holds something shaped like a credential, or a
    /// value the engine was trusted with, is replaced first: the journal is
    /// read by people and may be copied to the remote, and what an agent or
    /// a tool printed when it failed must not travel that way.
    pub(crate) fn record(&mut self, event: &Event) -> Result<(), EngineError> {
        let now = self.now();
        let scrubbed = {
            // The values of every configuration read so far: a record made
            // between two iterations is looked through with them too.
            let known: Vec<&[u8]> = self.floor.secrets.iter().map(Vec::as_slice).collect();
            // An event that cannot be written without the text is not
            // written with it.
            event
                .scrubbed(&known)
                .map_err(|error| RecordError::Refused {
                    kind: event.kind(),
                    reason: format!(
                        "it holds something shaped like a credential and cannot be recorded \
                         without it: {error}"
                    ),
                })?
        };
        let floor = &mut *self.floor;
        floor
            .ledger
            .record(now, scrubbed.as_ref().unwrap_or(event))?;
        floor.records += 1;
        Ok(())
    }

    /// The confinement for the commands of this campaign: what the
    /// configuration asks for, with the home directory of the engine's
    /// user and the engine's state hidden.
    pub(crate) fn sandbox(&self, config: &SandboxConfig) -> Sandbox {
        use std::os::unix::ffi::OsStringExt as _;

        let home = self
            .world
            .host
            .env_var("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(OsString::from_vec(home)))
            .filter(|home| home.is_absolute());
        let state = self.world.host.run_dir("");
        crate::sandbox::sandbox_of(config, home.as_deref(), &[&state])
    }

    /// The confinement for what `executor` runs.
    pub(crate) fn sandbox_of_executor(
        &self,
        config: &SandboxConfig,
        executor: &ExecutorConfig,
    ) -> Sandbox {
        use std::os::unix::ffi::OsStringExt as _;

        let home = self
            .world
            .host
            .env_var("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(OsString::from_vec(home)))
            .filter(|home| home.is_absolute());
        let state = self.world.host.run_dir("");
        crate::sandbox::sandbox_of_executor(config, executor, home.as_deref(), &[&state])
    }

    /// What the tick read from the repository. A phase never runs before
    /// that has happened.
    pub(crate) fn loaded(&self) -> Result<&Arc<Loaded>, Flow> {
        self.loaded.as_ref().ok_or_else(|| {
            Flow::failed(
                FailureKind::Internal,
                "the configuration was not loaded before the phase",
            )
        })
    }

    pub(crate) fn step_state(&self, key: &str) -> Option<&StepState> {
        self.iteration()?.steps.get(key)
    }

    /// The recorded result of a step, when it is done.
    pub(crate) fn done(&self, key: &str) -> Option<&Value> {
        match self.step_state(key)? {
            StepState::Done { result } => Some(result),
            _ => None,
        }
    }

    /// A text field of the recorded result of a step.
    pub(crate) fn done_text(&self, key: &str, field: &str) -> Option<&str> {
        self.done(key)?.get(field)?.as_str()
    }

    /// An object id in the recorded result of a step.
    pub(crate) fn done_oid(&self, key: &str, field: &str) -> Option<Oid> {
        self.done_text(key, field)?.parse().ok()
    }

    /// Whether the tick has used up its time. It has not before it took one
    /// step to its end: where getting ready alone takes longer than the
    /// limit, tick after tick would end without having come any further.
    pub(crate) fn out_of_time(&self) -> bool {
        if self.floor.steps == 0 {
            return false;
        }
        let Some(limit) = self.options.time_limit else {
            return false;
        };
        self.started
            .checked_add(limit)
            .is_some_and(|deadline| self.now() >= deadline)
    }

    /// Stops the phase at a place where stopping costs nothing: before a
    /// step begins.
    pub(crate) fn checkpoint(&self) -> Result<(), Flow> {
        if self.world.cancel.is_cancelled() {
            return Err(Flow::Interrupted("the engine was asked to stop".to_owned()));
        }
        if let Some(request) = self.world.host.stop_request() {
            return Err(Flow::Interrupted(format!(
                "operator request: {}",
                clip(&request.reason, 200)
            )));
        }
        if self.floor.ending {
            return Err(Flow::Interrupted(
                "the tick ends because of something in another lane".to_owned(),
            ));
        }
        if self.out_of_time() {
            return Err(Flow::Interrupted(
                "the time limit of the tick was reached".to_owned(),
            ));
        }
        Ok(())
    }

    /// Performs a step, or returns its recorded result when it is done
    /// already. See the module documentation.
    pub(crate) fn step(
        &mut self,
        iter: u64,
        key: &str,
        detail: Value,
        act: impl FnOnce(&mut Self) -> Result<Value, Flow>,
    ) -> Result<Value, Flow> {
        if let Some(result) = self.done(key) {
            return Ok(result.clone());
        }
        self.checkpoint()?;
        // A step found announced was announced by an engine that died; the
        // record of the takeover says so, and one announcement is enough.
        if !matches!(self.step_state(key), Some(StepState::Intent)) {
            self.record(&Event::StepIntent {
                iter,
                key: key.to_owned(),
                detail,
            })?;
        }
        let acted = act(self).map_err(|flow| self.settled(flow));
        match acted {
            Ok(result) => {
                failpoint(STEP_EFFECT_FAILPOINT);
                self.record(&Event::StepDone {
                    iter,
                    key: key.to_owned(),
                    result: result.clone(),
                })?;
                self.floor.steps += 1;
                // This engine goes on with what is on record, as every
                // engine after it will.
                Ok(self.done(key).cloned().unwrap_or(result))
            }
            Err(Flow::Trouble { kind, error }) => {
                self.record(&Event::StepFailed {
                    iter,
                    key: key.to_owned(),
                    error: error.clone(),
                })?;
                self.floor.steps += 1;
                let failures = self
                    .iteration()
                    .and_then(|iteration| iteration.step_failures.get(key).copied())
                    .unwrap_or(1);
                if failures >= MAX_STEP_FAILURES {
                    Err(Flow::failed(
                        kind,
                        // Without the number: an engine that died right after
                        // the last of them tries once more.
                        format!("the step {key} kept failing, last with: {error}"),
                    ))
                } else {
                    let until = self
                        .now()
                        .checked_add(retry_delay(failures))
                        .unwrap_or(Timestamp::MAX);
                    Err(Flow::Wait {
                        until: Some(until),
                        reason: WAIT_ERROR,
                        note: clip(&format!("the step {key} failed: {error}"), MAX_NOTE_BYTES),
                    })
                }
            }
            Err(flow) => Err(flow),
        }
    }

    /// Records what a step spent.
    pub(crate) fn charge(
        &mut self,
        iter: u64,
        phase: Phase,
        usage: Usage,
        estimated: bool,
        source: &str,
    ) -> Result<(), Flow> {
        if usage.is_zero() {
            return Ok(());
        }
        self.record(&Event::BudgetCharged {
            iter: Some(iter),
            phase: Some(phase),
            usage,
            estimated,
            source: source.to_owned(),
        })?;
        Ok(())
    }

    /// Fails the phase when a budget that covers its next step is used up.
    pub(crate) fn require_budget(&self, iter: u64, phase: Phase) -> Result<(), Flow> {
        let budget = &self.loaded()?.config.policy.budget;
        match budget.check(self.state(), self.now(), iter, phase) {
            Some(exhausted) => Err(Flow::failed(
                FailureKind::BudgetExhausted,
                exhausted.to_string(),
            )),
            None => Ok(()),
        }
    }

    /// Calls the agent of a phase once and records what the call spent.
    /// This is the action of an agent step; the result says how the call
    /// ended.
    ///
    /// A call that ran into a usage limit, or was cut short because the
    /// engine was asked to stop, is not a result: the step stays open and
    /// the same call is made again later.
    pub(crate) fn call_agent(
        &mut self,
        iter: u64,
        phase: Phase,
        attempt: u32,
        key: &str,
        prompt: &Rendered,
    ) -> Result<Value, Flow> {
        let loaded = Arc::clone(self.loaded()?);
        let Some(executor) = loaded.config.executor_for(phase) else {
            return Err(Flow::failed(
                FailureKind::ExecutorError,
                format!("the configuration names no executor for the {phase} phase"),
            ));
        };
        // Another lane may have as many calls under way as this executor
        // takes.
        let mut waited = false;
        while !self.floor.may_call(&executor.name, executor.max_concurrent) {
            self.checkpoint()?;
            self.floor.pause();
            waited = true;
        }
        // The calls that were waited for have cost something, and somebody
        // may have asked the engine to stop.
        if waited {
            self.checkpoint()?;
            self.require_budget(iter, phase)?;
        }
        let time_left =
            loaded
                .config
                .policy
                .budget
                .remaining_wall_clock(self.state(), self.now(), iter, phase);
        let out_dir = self
            .world
            .host
            .run_dir(&names::run_dir(iter, phase.as_str()));
        let workdir = self.world.workspace.tree_dir(iter);
        let sandbox = self.sandbox_of_executor(&loaded.config.sandbox, executor);
        let request = AgentRequest {
            iter,
            phase,
            attempt,
            prompt: &prompt.text,
            workdir: &workdir,
            out_dir: &out_dir,
            time_left,
            sandbox: &sandbox,
        };
        let name = executor.name.clone();
        let (runner, cancel) = (self.world.runner, self.world.cancel);
        let outcome = self
            .floor
            .call(&name, || runner.agent(executor, &request, cancel))
            .map_err(|error| Flow::Trouble {
                kind: FailureKind::ExecutorError,
                error: clip(&PortError::from_error(&error).message, MAX_NOTE_BYTES),
            })?;

        let (usage, estimated) = outcome.usage.charge(outcome.duration);
        self.charge(iter, phase, usage, estimated, key)?;

        let mut result = json!({
            "status": outcome.status.name(),
            "executor": name,
            "prompt": prompt.fingerprint.to_string(),
            "template": prompt.template.to_string(),
        });
        match outcome.status {
            AgentStatus::Cancelled => Err(Flow::Interrupted(
                "the agent was stopped because the engine was asked to stop".to_owned(),
            )),
            AgentStatus::RateLimited { until } => {
                let now = self.now();
                let latest = now
                    .checked_add(MAX_RATE_LIMIT_WAIT)
                    .unwrap_or(Timestamp::MAX);
                let until = until
                    .filter(|until| *until > now)
                    .or_else(|| now.checked_add(DEFAULT_RATE_LIMIT_WAIT))
                    .map_or(latest, |until| until.min(latest));
                Err(Flow::Wait {
                    until: Some(until),
                    reason: WAIT_RATE_LIMIT,
                    note: format!("the executor {name} reached its usage limit"),
                })
            }
            // Nothing was done, so nothing is counted: not an attempt at
            // the work, and not a failure of the step. A server can be away
            // for a night, and the campaign goes on when it is back.
            AgentStatus::Unavailable {
                reason,
                answered: false,
            } => Err(Flow::Wait {
                until: self.now().checked_add(UNAVAILABLE_WAIT),
                reason: WAIT_ERROR,
                note: clip(
                    &format!("the executor {name} cannot work: {reason}"),
                    MAX_NOTE_BYTES,
                ),
            }),
            // It broke off in the middle. That is tried again a limited
            // number of times: the conversation itself may be the cause.
            AgentStatus::Unavailable {
                reason,
                answered: true,
            } => Err(Flow::Trouble {
                kind: FailureKind::ExecutorError,
                error: clip(
                    &format!("the executor {name} broke off: {reason}"),
                    MAX_NOTE_BYTES,
                ),
            }),
            AgentStatus::Failed { reason } => {
                result["reason"] = Value::String(clip(&reason, 200));
                Ok(result)
            }
            AgentStatus::Completed | AgentStatus::TimedOut | AgentStatus::Stalled => Ok(result),
        }
    }

    /// Runs gates in the iteration's working tree and records the time
    /// they took. `part` names the directory of the output files below the
    /// iteration's run directory.
    pub(crate) fn run_gates(
        &mut self,
        iter: u64,
        phase: Phase,
        part: &str,
        gates: &[GateConfig],
        keep_going: bool,
        source: &str,
    ) -> Result<GateReport, Flow> {
        let loaded = Arc::clone(self.loaded()?);
        let time_limit =
            loaded
                .config
                .policy
                .budget
                .remaining_wall_clock(self.state(), self.now(), iter, phase);
        let out_dir = self.world.host.run_dir(&names::run_dir(iter, part));
        let workdir = self.world.workspace.tree_dir(iter);
        let sandbox = self.sandbox(&loaded.config.sandbox);
        let run = GateRun {
            env_allow: &loaded.config.sandbox.env_allow,
            time_limit,
            keep_going,
            sandbox: &sandbox,
            ..GateRun::new(gates, &workdir, &out_dir)
        };
        let (runner, cancel) = (self.world.runner, self.world.cancel);
        let report = self.floor.apart(|| runner.gates(&run, cancel))?;
        self.charge(
            iter,
            phase,
            Usage::from_wall_clock(Duration::from_millis(report.duration_ms)),
            false,
            source,
        )?;
        if report.cancelled {
            return Err(Flow::Interrupted(
                "the gates were stopped because the engine was asked to stop".to_owned(),
            ));
        }
        // The whole report is kept next to the output of the gates.
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            let path = format!("{}/gates.json", names::run_dir(iter, part));
            let _ = self.world.host.write_record(&path, &bytes);
        }
        Ok(report)
    }

    /// Runs the campaign's experiments in the iteration's working tree and
    /// records the time they took. `part` names the directory of the output
    /// files below the iteration's run directory.
    ///
    /// A run that was cut short says nothing about the tree, and is not a
    /// result: stopped on request, the step stays open; out of the time the
    /// phase had left, the phase fails for that.
    pub(crate) fn run_experiments(
        &mut self,
        iter: u64,
        phase: Phase,
        part: &str,
        source: &str,
    ) -> Result<ExperimentReport, Flow> {
        let loaded = Arc::clone(self.loaded()?);
        let time_limit =
            loaded
                .config
                .policy
                .budget
                .remaining_wall_clock(self.state(), self.now(), iter, phase);
        let out_dir = self.world.host.run_dir(&names::run_dir(iter, part));
        let workdir = self.world.workspace.tree_dir(iter);
        // An experiment no metric reads is not run.
        let experiments = loaded.config.measured_experiments();
        let sandbox = self.sandbox(&loaded.config.sandbox);
        let run = ExperimentRun {
            env_allow: &loaded.config.sandbox.env_allow,
            time_limit,
            sandbox: &sandbox,
            ..ExperimentRun::new(&experiments, &workdir, &out_dir)
        };
        let (runner, cancel) = (self.world.runner, self.world.cancel);
        let report = self.floor.apart(|| runner.experiments(&run, cancel))?;
        self.charge(
            iter,
            phase,
            Usage::from_wall_clock(Duration::from_millis(report.duration_ms)),
            false,
            source,
        )?;
        if report.cancelled {
            return Err(Flow::Interrupted(
                "the experiments were stopped because the engine was asked to stop".to_owned(),
            ));
        }
        if report.out_of_time {
            return Err(Flow::failed(
                FailureKind::BudgetExhausted,
                "the time the phase had left ran out before every experiment had run",
            ));
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_are_spaced_out_and_the_spacing_has_a_ceiling() {
        let minutes: Vec<u64> = (1..=8)
            .map(|failures| retry_delay(failures).as_secs() / 60)
            .collect();
        assert_eq!(minutes, [1, 2, 4, 8, 16, 32, 32, 32]);
        assert_eq!(retry_delay(0), Duration::from_secs(60));
    }

    #[test]
    fn long_text_is_cut_at_a_character_boundary() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("0123456789", 10), "0123456789");
        assert_eq!(clip("0123456789a", 10), "0123456...");
        // Three bytes per character: the cut may not land inside one.
        let cut = clip(&"가".repeat(10), 10);
        assert_eq!(cut, "가가...");
        assert!(cut.len() <= 10);
    }
}
