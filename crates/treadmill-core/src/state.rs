//! The campaign state, projected from the ledger.
//!
//! [`CampaignState::apply`] folds one event into the state and checks the
//! transition rules while doing so. The engine applies an event to a copy of
//! the state before writing it, so a ledger never contains an illegal
//! transition, and replaying a ledger always succeeds.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::budget::{BudgetState, Scope, Usage};
use crate::event::{
    Disposition, Event, FailureKind, HaltReason, IterationOutcome, PhaseOutcome, WAIT_BACKOFF,
    WAIT_REVERT, WAIT_REVIEW,
};
use crate::headway::Headway;
use crate::phase::Phase;
use crate::plan::WorkKind;
use crate::time::Timestamp;

/// Longest accepted step key, in bytes.
pub const MAX_STEP_KEY_LEN: usize = 128;

/// The version of what a serialised [`CampaignState`] means.
///
/// A state that was written down can be read back and continued from, in
/// place of replaying the records it was folded from. That is only right
/// while [`CampaignState::apply`] would still fold those records into the
/// same state. **Raise this number with every change to `apply` or to the
/// state's fields that makes it fold old records differently**, so that
/// states written before the change are replayed and not trusted.
pub const STATE_VERSION: u32 = 7;

/// For how many backlog items the state remembers that they failed. Most
/// items that fail once are never heard of again, because the iteration
/// that wrote them was turned down with them, and a campaign goes on for as
/// long as it is left alone.
pub const MAX_FAILED_ITEMS: usize = 256;

/// Everything the engine knows about a campaign.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignState {
    /// Set by the first event; `None` for an empty ledger.
    pub campaign: Option<CampaignInfo>,
    /// Whether the campaign may start new work.
    pub status: CampaignStatus,
    /// Number the next iteration will get: one more than the last that
    /// started.
    pub next_iter: u64,
    /// The iterations in progress, by number. A campaign that works on one
    /// thing at a time has at most one; one with several lanes has at most
    /// one for each lane. Whoever starts iterations sees to that
    /// ([`crate::decide()`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub open: BTreeMap<u64, IterationState>,
    /// What the whole campaign is waiting for, if anything. Nothing
    /// starts in any lane meanwhile.
    pub wait: Option<Wait>,
    /// What single iterations wait for, by number. The others go on.
    ///
    /// An iteration in here is open, or it has ended and a person still
    /// has to decide about its change. Either way it holds its lane.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub waits: BTreeMap<u64, Wait>,
    /// Iterations that have ended and about whose change nobody has made
    /// sure yet that it needs no decision, with the backlog item each had
    /// planned. The start of an iteration says that all of them were
    /// looked at: from then on only those that wait are in here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub undecided: BTreeMap<u64, Option<String>>,
    /// Those of [`undecided`](Self::undecided) that ended as
    /// [`IterationOutcome::Escalated`]: a person has their change, and what
    /// the person made of it is not on record yet.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub left_to_a_person: BTreeSet<u64>,
    /// Since when there has always been an open iteration. `None` while
    /// none is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_since: Option<Timestamp>,
    /// How many iterations the campaign works on at a time, as far as the
    /// ledger says. The configuration is what decides.
    #[serde(default = "one_lane", skip_serializing_if = "is_one_lane")]
    pub lanes: u32,
    /// Failure streak used by the circuit breaker.
    pub breaker: Breaker,
    /// Counts of finished iterations by outcome.
    pub totals: Totals,
    /// What the campaign has spent in total and in the last 24 hours.
    pub budget: BudgetState,
    /// The iteration whose merge left the base branch failing the gates,
    /// or not looked at, without the engine being able to undo it. While
    /// this is set no iteration starts: the campaign pauses, and an
    /// operator who resumes it says by that that the base branch has been
    /// looked after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broken_base: Option<u64>,
    /// What the finished iterations say about the backlog: which items
    /// keep failing, and what kind of work was merged lately.
    #[serde(default, skip_serializing_if = "WorkHistory::is_empty")]
    pub work: WorkHistory,
    /// Time of the last applied event.
    pub last_event_at: Option<Timestamp>,
}

const fn one_lane() -> u32 {
    1
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde hands the field over by reference"
)]
const fn is_one_lane(lanes: &u32) -> bool {
    *lanes == 1
}

#[allow(clippy::trivially_copy_pass_by_ref, reason = "serde asks for this")]
const fn is_zero(count: &u64) -> bool {
    *count == 0
}

/// The key of the step whose result is the plan an iteration was judged
/// by. Its result names the backlog item under `item` and the kind of the
/// work under `kind`; [`WorkHistory`] is kept from those two.
pub const PLAN_ACCEPT_STEP: &str = "plan.accept";

/// What the keys of the steps begin with that ask for the merge of a
/// change. The result of the one that merged it says `merged` under
/// `result`; [`Headway`] is kept from what else is in there.
pub const MERGE_STEP_PREFIX: &str = "feedback.merge.";

/// The key of the step that closes the change of an iteration. Its result
/// has `outrun` set to true when the work had passed its experiment, and
/// what turned it down is what has reached the base branch since.
pub const CLOSE_STEP: &str = "feedback.close";

/// What the finished iterations say about the work that is chosen.
///
/// Both parts are counted from the ledger and from nothing else. A failed
/// iteration closes its change, so nothing it could write into the
/// repository would ever reach the base branch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkHistory {
    /// For each backlog item, how many iterations that had it in their
    /// accepted plan failed since the item was last merged or released.
    /// An item that is not here has not failed.
    ///
    /// Only failures that say something about the item count: see
    /// [`CampaignState::apply`] on `iteration.finished`. There are never
    /// more than [`MAX_FAILED_ITEMS`]: whichever failed least often is
    /// forgotten for one that failed now.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub item_failures: BTreeMap<String, u32>,
    /// The kind of work of the last merged iteration, and how many merged
    /// iterations in a row had it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind_streak: Option<KindStreak>,
    /// How long it has been since a merged iteration moved a metric the
    /// campaign ratchets. `None` until one was merged that measured any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headway: Option<Headway>,
}

impl WorkHistory {
    /// Whether nothing is on record.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.item_failures.is_empty() && self.kind_streak.is_none() && self.headway.is_none()
    }

    /// How often the item failed since it was last merged or released.
    #[must_use]
    pub fn failures_of(&self, item: &str) -> u32 {
        self.item_failures.get(item).copied().unwrap_or(0)
    }
}

/// Merged iterations in a row whose work was of one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KindStreak {
    /// The kind.
    pub kind: WorkKind,
    /// How many merged iterations in a row had it. At least 1.
    pub merged: u32,
}

/// Identity of a campaign.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignInfo {
    /// Campaign name.
    pub name: String,
    /// The one-sentence task.
    pub mission: String,
    /// When the campaign was created.
    pub created_at: Timestamp,
    /// The repository the campaign works on, once it was attached to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
}

/// The repository a campaign works on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// Where the repository is: a URL or an absolute path.
    pub repo: String,
    /// The branch the work is merged into.
    pub base: String,
}

/// Whether the campaign may start new work.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CampaignStatus {
    /// New phases and iterations may start.
    #[default]
    Active,
    /// An operator paused the campaign.
    Paused {
        /// The operator's reason.
        reason: String,
        /// When the pause began.
        since: Timestamp,
    },
    /// The engine stopped the campaign.
    Halted {
        /// Why it stopped.
        reason: HaltReason,
        /// When the halt began.
        since: Timestamp,
    },
}

impl CampaignStatus {
    /// The lowercase name of the status.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused { .. } => "paused",
            Self::Halted { .. } => "halted",
        }
    }
}

/// A recorded wait.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    /// When the wait ends by itself; `None` waits for an external condition.
    pub until: Option<Timestamp>,
    /// What the campaign is waiting for.
    pub reason: String,
    /// When the wait began.
    pub since: Timestamp,
}

/// Circuit breaker bookkeeping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Breaker {
    /// Iterations in a row that ended as rejected or abandoned.
    pub consecutive_failures: u32,
    /// Set after a human resumes a breaker halt. While set, a single failure
    /// trips the breaker again. Cleared by the next merge.
    pub probation: bool,
    /// Set when an iteration ends in failure: the next iteration should not
    /// start before a pause. Cleared when that pause is recorded, when an
    /// iteration starts anyway, by a merge, and when a human lifts a halt.
    pub backoff_due: bool,
}

/// Counts of finished iterations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    /// All finished iterations.
    pub iterations: u64,
    /// Iterations that ended as [`IterationOutcome::Merged`].
    pub merged: u64,
    /// Iterations that ended as [`IterationOutcome::Rejected`].
    pub rejected: u64,
    /// Iterations that ended as [`IterationOutcome::Abandoned`].
    pub abandoned: u64,
    /// Iterations that ended as [`IterationOutcome::Escalated`], whatever a
    /// person made of their change afterwards.
    pub escalated: u64,
    /// Those of `escalated` whose change a person has merged.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub escalated_merged: u64,
    /// Those of `escalated` whose change a person has closed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub escalated_closed: u64,
    /// Those of `escalated` whose merge a person has undone, by merging the
    /// change that the engine had prepared for it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub escalated_reverted: u64,
    /// Iterations that ended as [`IterationOutcome::Reverted`].
    pub reverted: u64,
    /// Iterations that ended as [`IterationOutcome::Broken`].
    pub broken: u64,
}

/// An iteration that has started and not yet finished.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IterationState {
    /// Iteration number.
    pub iter: u64,
    /// When the iteration started.
    pub started_at: Timestamp,
    /// State of each phase, indexed by [`Phase::index`].
    pub phases: [PhaseState; 4],
    /// Side-effect steps recorded so far, by key.
    pub steps: BTreeMap<String, StepState>,
    /// How often each step has failed since it last succeeded, by key. This
    /// is what bounds the retries of a step that keeps failing for a reason
    /// outside the work.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub step_failures: BTreeMap<String, u32>,
    /// What happened to the change, once feedback has decided.
    pub disposition: Option<Disposition>,
    /// What the iteration has spent.
    pub usage: Usage,
    /// What each phase has spent, indexed by [`Phase::index`].
    pub phase_usage: [Usage; 4],
    /// Backlog items that other iterations finished with while this one was
    /// open, with the iteration that had each. The base branch as this
    /// iteration knows it may still have them open; they are not its to
    /// plan.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settled_elsewhere: BTreeMap<String, u64>,
    /// The last iteration that was merged while this one was open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overtaken_by: Option<u64>,
}

impl WorkHistory {
    /// Takes in the end of an iteration that had `item` in its accepted
    /// plan.
    fn note(&mut self, item: &str, kind: WorkKind, outcome: IterationOutcome, blamed: bool) {
        match outcome {
            IterationOutcome::Merged => {
                self.item_failures.remove(item);
                self.kind_streak = Some(match self.kind_streak {
                    Some(streak) if streak.kind == kind => KindStreak {
                        kind,
                        merged: streak.merged.saturating_add(1),
                    },
                    _ => KindStreak { kind, merged: 1 },
                });
            }
            // A person has the change. Whatever they decide, the engine
            // has no verdict on the item.
            IterationOutcome::Escalated => {}
            IterationOutcome::Rejected
            | IterationOutcome::Abandoned
            | IterationOutcome::Reverted
            | IterationOutcome::Broken => {
                if blamed {
                    let count = self.item_failures.entry(item.to_owned()).or_insert(0);
                    *count = count.saturating_add(1);
                    self.forget_what_failed_least(item);
                }
            }
        }
    }

    /// Keeps the number of failed items in bounds. `item` stays.
    fn forget_what_failed_least(&mut self, item: &str) {
        while self.item_failures.len() > MAX_FAILED_ITEMS {
            let least = self
                .item_failures
                .iter()
                .filter(|(other, _)| other.as_str() != item)
                .min_by_key(|(_, failures)| **failures)
                .map(|(other, _)| other.clone());
            let Some(least) = least else {
                return;
            };
            self.item_failures.remove(&least);
        }
    }
}

/// The backlog item the result of an accepted plan names.
fn accepted_item(result: &Value) -> Option<&str> {
    result.get("item")?.as_str()
}

impl IterationState {
    /// The backlog item of the accepted plan, when there is one on record.
    #[must_use]
    pub fn item(&self) -> Option<&str> {
        match self.steps.get(PLAN_ACCEPT_STEP) {
            Some(StepState::Done { result }) => accepted_item(result),
            _ => None,
        }
    }

    /// The backlog item and the kind of work of the accepted plan, when
    /// there is one on record.
    #[must_use]
    pub fn planned(&self) -> Option<(String, WorkKind)> {
        let Some(StepState::Done { result }) = self.steps.get(PLAN_ACCEPT_STEP) else {
            return None;
        };
        let item = result.get("item")?.as_str()?;
        let kind = WorkKind::parse(result.get("kind")?.as_str()?)?;
        Some((item.to_owned(), kind))
    }

    /// The result of the step that merged the change, when the engine did.
    fn merge_result(&self) -> Option<&Value> {
        self.steps
            .iter()
            .filter(|(key, _)| key.starts_with(MERGE_STEP_PREFIX))
            .find_map(|(_, step)| match step {
                StepState::Done { result }
                    if result.get("result").and_then(Value::as_str) == Some("merged") =>
                {
                    Some(result)
                }
                _ => None,
            })
    }

    /// Whether the way this iteration failed says something about the
    /// item it worked on. A phase that failed because the agent program
    /// could not be run, because the engine itself kept dying, or because
    /// of a fault inside the engine or its surroundings says nothing about
    /// the item: the same item may well go through the next time.
    ///
    /// An iteration none of whose phases failed, and which still did not
    /// end merged, was turned down or undone after its phases: that is
    /// about the item.
    fn failure_blames_the_item(&self) -> bool {
        let first_failure = self.phases.iter().find_map(|phase| match phase {
            PhaseState::Finished {
                outcome: PhaseOutcome::Failed { reason, .. },
                ..
            } => Some(*reason),
            _ => None,
        });
        !matches!(
            first_failure,
            Some(FailureKind::ExecutorError | FailureKind::ResumeLimit | FailureKind::Internal)
        )
    }

    /// Whether the change was closed for nothing but having come second:
    /// its work was good when it was made, another iteration of the
    /// campaign was merged in the meantime, and the two do not go together.
    ///
    /// Such an end is no sign of a campaign in trouble, and says nothing
    /// about the item. It takes a merge to bring one about, so there are
    /// never more of them than the merges and the lanes allow for. A change
    /// that somebody outside the campaign got ahead of is another matter:
    /// nothing bounds how often that happens, and it counts.
    #[must_use]
    pub fn came_second(&self) -> bool {
        self.overtaken_by.is_some()
            && self.disposition == Some(Disposition::Closed)
            && matches!(
                self.steps.get(CLOSE_STEP),
                Some(StepState::Done { result }) if result["outrun"] == true
            )
    }

    fn new(iter: u64, started_at: Timestamp) -> Self {
        Self {
            iter,
            started_at,
            phases: [const { PhaseState::Pending }; 4],
            steps: BTreeMap::new(),
            step_failures: BTreeMap::new(),
            disposition: None,
            usage: Usage::ZERO,
            phase_usage: [Usage::ZERO; 4],
            settled_elsewhere: BTreeMap::new(),
            overtaken_by: None,
        }
    }

    /// The first phase that is neither finished nor skipped: the one the
    /// next piece of work belongs to.
    #[must_use]
    pub fn current_phase(&self) -> Option<Phase> {
        Phase::ALL
            .into_iter()
            .find(|phase| !self.phase(*phase).is_settled())
    }

    /// State of one phase.
    #[must_use]
    pub fn phase(&self, phase: Phase) -> &PhaseState {
        &self.phases[phase.index()]
    }

    /// The phase that has a start record but no finish record, if any.
    #[must_use]
    pub fn running_phase(&self) -> Option<Phase> {
        Phase::ALL
            .into_iter()
            .find(|phase| matches!(self.phase(*phase), PhaseState::Running { .. }))
    }

    /// The outcome this iteration should finish with, derived from its record.
    ///
    /// The change's disposition decides when there is one. Without one, an
    /// iteration whose experiment failed is rejected (a change existed and was
    /// not good enough) and anything else is abandoned (no acceptable change
    /// was produced).
    #[must_use]
    pub fn derive_outcome(&self) -> IterationOutcome {
        match self.disposition {
            Some(Disposition::Merged) => IterationOutcome::Merged,
            Some(Disposition::Escalated) => IterationOutcome::Escalated,
            Some(Disposition::Closed) => IterationOutcome::Rejected,
            Some(Disposition::Reverted) => IterationOutcome::Reverted,
            Some(Disposition::Broken) => IterationOutcome::Broken,
            None => match self.phase(Phase::Experiment) {
                PhaseState::Finished {
                    outcome: PhaseOutcome::Failed { .. },
                    ..
                } => IterationOutcome::Rejected,
                _ => IterationOutcome::Abandoned,
            },
        }
    }
}

/// State of one phase of the open iteration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PhaseState {
    /// Not started.
    Pending,
    /// Started and not finished. If no engine holds the run lock, the attempt
    /// is dead and the phase must be taken over.
    Running {
        /// Current attempt number, starting at 1.
        attempt: u32,
        /// When the first attempt started.
        started_at: Timestamp,
        /// Why the engine let go of the phase on purpose, when it did. A
        /// suspended phase is taken up again as the same attempt.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suspended: Option<String>,
    },
    /// Finished, passed or failed.
    Finished {
        /// How it ended.
        outcome: PhaseOutcome,
        /// How many attempts it took.
        attempts: u32,
    },
    /// Skipped because an earlier phase did not pass.
    Skipped {
        /// Why it was skipped.
        reason: String,
    },
}

impl PhaseState {
    /// Finished or skipped: nothing more will happen in this phase.
    #[must_use]
    pub const fn is_settled(&self) -> bool {
        matches!(self, Self::Finished { .. } | Self::Skipped { .. })
    }

    /// Finished with [`PhaseOutcome::Passed`].
    #[must_use]
    pub const fn has_passed(&self) -> bool {
        matches!(
            self,
            Self::Finished {
                outcome: PhaseOutcome::Passed,
                ..
            }
        )
    }

    /// Short name of the state.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running { .. } => "running",
            Self::Finished {
                outcome: PhaseOutcome::Passed,
                ..
            } => "passed",
            Self::Finished {
                outcome: PhaseOutcome::Failed { .. },
                ..
            } => "failed",
            Self::Skipped { .. } => "skipped",
        }
    }
}

/// State of one side-effect step.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StepState {
    /// The engine announced the step; its effect may or may not be in place.
    Intent,
    /// The effect is confirmed.
    Done {
        /// What the step produced.
        result: Value,
    },
    /// The step failed and may be retried.
    Failed {
        /// What went wrong.
        error: String,
    },
}

/// An event does not follow from the current state.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TransitionError {
    /// `campaign.created` appeared twice.
    #[error("the campaign already exists")]
    AlreadyCreated,
    /// An event appeared before `campaign.created`.
    #[error("the campaign has not been created")]
    NotCreated,
    /// The campaign status does not allow the event.
    #[error("the campaign is {actual}, but {event} needs it to be {needed}")]
    WrongStatus {
        /// Kind of the offending event.
        event: &'static str,
        /// Current status.
        actual: &'static str,
        /// Status the event needs.
        needed: &'static str,
    },
    /// Something that needs every iteration to be finished happened while
    /// one was open.
    #[error("iteration {open} is still open")]
    IterationOpen {
        /// The open iteration.
        open: u64,
    },
    /// An iteration started with the wrong number.
    #[error("the next iteration is {expected}, not {given}")]
    WrongIterationNumber {
        /// The number the next iteration must have.
        expected: u64,
        /// The number in the event.
        given: u64,
    },
    /// The event names an iteration that is not the open one.
    #[error("{event} names iteration {given}, but {open}")]
    NotTheOpenIteration {
        /// Kind of the offending event.
        event: &'static str,
        /// Iteration named by the event.
        given: u64,
        /// Description of what is open instead.
        open: String,
    },
    /// The phase is not in the state the event needs.
    #[error("phase {phase} is {actual}, but {event} needs it to be {needed}")]
    WrongPhaseState {
        /// Kind of the offending event.
        event: &'static str,
        /// The phase.
        phase: Phase,
        /// Current state of the phase.
        actual: &'static str,
        /// State the event needs.
        needed: &'static str,
    },
    /// A phase started before its predecessors allowed it.
    #[error("phase {phase} cannot start while {blocker} is {blocker_state}")]
    OutOfOrder {
        /// The phase that tried to start.
        phase: Phase,
        /// The earlier phase that blocks it.
        blocker: Phase,
        /// State of the blocking phase.
        blocker_state: &'static str,
    },
    /// The attempt number does not continue the sequence.
    #[error("phase {phase} expects attempt {expected}, not {given}")]
    WrongAttempt {
        /// The phase.
        phase: Phase,
        /// The attempt number that would continue the sequence.
        expected: u32,
        /// The attempt number in the event.
        given: u32,
    },
    /// A phase was skipped although nothing before it failed, or it is feedback.
    #[error("phase {phase} cannot be skipped: {why}")]
    CannotSkip {
        /// The phase.
        phase: Phase,
        /// Which rule forbids it.
        why: &'static str,
    },
    /// The iteration finished with unsettled phases.
    #[error("iteration {iter} cannot finish while phase {phase} is {actual}")]
    UnsettledPhase {
        /// The iteration.
        iter: u64,
        /// The first phase that is not settled.
        phase: Phase,
        /// Its state.
        actual: &'static str,
    },
    /// The step key is empty, too long, or has characters outside `[a-z0-9._-]`.
    #[error("invalid step key {key:?}")]
    InvalidStepKey {
        /// The offending key.
        key: String,
    },
    /// A step event arrived while no phase was running.
    #[error("step {key:?} was recorded while no phase is running")]
    StepOutsidePhase {
        /// The step key.
        key: String,
    },
    /// The step is not in the state the event needs.
    #[error("step {key:?} is {actual}, but {event} needs it to be {needed}")]
    WrongStepState {
        /// Kind of the offending event.
        event: &'static str,
        /// The step key.
        key: String,
        /// Current state of the step.
        actual: &'static str,
        /// State the event needs.
        needed: &'static str,
    },
    /// The change was disposed of twice.
    #[error("the change of iteration {iter} was already disposed of")]
    AlreadyDisposed {
        /// The iteration.
        iter: u64,
    },
    /// A plan was accepted for an item that belongs to another iteration.
    #[error("the item {item:?} is being worked on by iteration {by}")]
    ItemTaken {
        /// The backlog item.
        item: String,
        /// The iteration that has it.
        by: u64,
    },
    /// A wait names an iteration that never started.
    #[error("iteration {iter} has not started and cannot wait")]
    NothingToWait {
        /// The number in the event.
        iter: u64,
    },
    /// A campaign was given no lane to work in.
    #[error("a campaign needs at least one lane")]
    NoLanes,
    /// `wait.cleared` appeared without a wait.
    #[error("there is no wait to clear")]
    NoWait,
    /// `campaign.stalled` appeared with another count than the records
    /// give, or a second time.
    #[error("the merged iterations on record do not make this stall")]
    NoStall,
    /// A `budget.charged` record does not make sense.
    #[error("invalid charge: {why}")]
    InvalidCharge {
        /// Which rule it breaks.
        why: &'static str,
    },
}

impl CampaignState {
    /// The state of an empty ledger.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The open iteration with the lowest number: the only one there is in
    /// a campaign that works on one thing at a time.
    #[must_use]
    pub fn current(&self) -> Option<&IterationState> {
        self.open.values().next()
    }

    /// The open iteration with this number.
    #[must_use]
    pub fn iteration(&self, iter: u64) -> Option<&IterationState> {
        self.open.get(&iter)
    }

    /// What the iteration `iter` may not plan because it is another
    /// iteration's: the argument of [`crate::Candidates::beside`]. That is
    /// what the other open iterations have accepted plans for, what lies
    /// with a person ([`undecided`](Self::undecided)), and what others
    /// finished with since this one started.
    #[must_use]
    pub fn taken_beside(&self, iter: u64) -> Vec<crate::select::Taken> {
        let mut taken: BTreeMap<&str, u64> = self
            .iteration(iter)
            .into_iter()
            .flat_map(|iteration| &iteration.settled_elsewhere)
            .map(|(item, by)| (item.as_str(), *by))
            .collect();
        taken.extend(self.taken_items().filter(|(_, by)| *by != iter));
        taken
            .into_iter()
            .map(|(id, by)| crate::select::Taken {
                id: id.to_owned(),
                iter: by,
                title: self.iteration(by).and_then(|iteration| {
                    match iteration.steps.get(PLAN_ACCEPT_STEP) {
                        Some(StepState::Done { result }) => {
                            result.get("title")?.as_str().map(str::to_owned)
                        }
                        _ => None,
                    }
                }),
            })
            .collect()
    }

    /// Whether the base branch is free of what a merge of the engine broke,
    /// as far as the records say: no such merge is left standing, and the
    /// undoing of none lies with a person.
    #[must_use]
    pub fn base_is_sound(&self) -> bool {
        self.broken_base.is_none() && !self.waits.values().any(|wait| wait.reason == WAIT_REVERT)
    }

    /// The backlog items the open iterations have accepted plans for and
    /// the ones whose change is not known to be decided, with the
    /// iteration that has each.
    pub fn taken_items(&self) -> impl Iterator<Item = (&str, u64)> {
        let undecided = self
            .undecided
            .iter()
            .filter_map(|(iter, item)| Some((item.as_deref()?, *iter)));
        self.open
            .values()
            .filter_map(|iteration| Some((iteration.item()?, iteration.iter)))
            .chain(undecided)
    }

    /// How many lanes are in use: one for every open iteration, and one for
    /// every iteration that ended and waits for a person.
    #[must_use]
    pub fn lanes_in_use(&self) -> usize {
        let waiting_after_the_end = self
            .waits
            .keys()
            .filter(|iter| !self.open.contains_key(iter))
            .count();
        self.open.len() + waiting_after_the_end
    }

    /// The wait that says best what holds the campaign up: the one of the
    /// whole campaign, or else the one of an iteration that ends first.
    /// Waits without a deadline come last.
    #[must_use]
    pub fn nearest_wait(&self) -> Option<(Option<u64>, &Wait)> {
        if let Some(wait) = &self.wait {
            return Some((None, wait));
        }
        self.waits
            .iter()
            .min_by_key(|(_, wait)| wait.until.unwrap_or(Timestamp::MAX))
            .map(|(iter, wait)| (Some(*iter), wait))
    }

    /// Folds one event into the state.
    ///
    /// `at` is the time the event was recorded.
    ///
    /// # Errors
    ///
    /// Returns a [`TransitionError`] when the event does not follow from the
    /// current state. The state is left exactly as it was.
    pub fn apply(&mut self, at: Timestamp, event: &Event) -> Result<(), TransitionError> {
        // Every arm validates completely before it mutates, so a rejected
        // event leaves no trace.
        match event {
            Event::CampaignCreated { name, mission } => {
                if self.campaign.is_some() {
                    return Err(TransitionError::AlreadyCreated);
                }
                self.campaign = Some(CampaignInfo {
                    name: name.clone(),
                    mission: mission.clone(),
                    created_at: at,
                    source: None,
                });
                self.status = CampaignStatus::Active;
                self.next_iter = 1;
                self.lanes = one_lane();
            }
            Event::LedgerRepaired { .. }
            | Event::LedgerRewound { .. }
            | Event::LedgerRestored { .. } => {
                // These say something about the journal file, not about the
                // campaign. They are legal anywhere, including before creation.
            }
            _ if self.campaign.is_none() => return Err(TransitionError::NotCreated),

            Event::CampaignAttached { repo, base } => {
                // The working tree and the branch of an open iteration
                // belong to the repository it started in.
                if let Some(open) = self.current() {
                    return Err(TransitionError::IterationOpen { open: open.iter });
                }
                if let Some(campaign) = &mut self.campaign {
                    campaign.source = Some(Source {
                        repo: repo.clone(),
                        base: base.clone(),
                    });
                }
            }
            Event::CampaignPaused { reason } => {
                self.require_active(event)?;
                self.status = CampaignStatus::Paused {
                    reason: reason.clone(),
                    since: at,
                };
            }
            Event::CampaignResumed {} => match &self.status {
                CampaignStatus::Active => {
                    return Err(TransitionError::WrongStatus {
                        event: event.kind(),
                        actual: "active",
                        needed: "paused or halted",
                    });
                }
                CampaignStatus::Paused { .. } => {
                    // Whoever resumes a campaign has seen why it rested.
                    self.broken_base = None;
                    self.status = CampaignStatus::Active;
                }
                CampaignStatus::Halted { reason, .. } => {
                    if matches!(reason, HaltReason::Breaker { .. }) {
                        self.breaker = Breaker {
                            consecutive_failures: 0,
                            probation: true,
                            backoff_due: false,
                        };
                    }
                    // A human looked at the campaign; do not make them wait.
                    self.breaker.backoff_due = false;
                    self.broken_base = None;
                    self.status = CampaignStatus::Active;
                }
            },
            Event::CampaignHalted { reason } => {
                if let CampaignStatus::Halted { .. } = self.status {
                    return Err(TransitionError::WrongStatus {
                        event: event.kind(),
                        actual: "halted",
                        needed: "active or paused",
                    });
                }
                self.status = CampaignStatus::Halted {
                    reason: reason.clone(),
                    since: at,
                };
            }

            Event::IterationStarted { iter } => {
                self.require_active(event)?;
                if *iter != self.next_iter {
                    return Err(TransitionError::WrongIterationNumber {
                        expected: self.next_iter,
                        given: *iter,
                    });
                }
                self.open.insert(*iter, IterationState::new(*iter, at));
                self.open_since.get_or_insert(at);
                self.undecided
                    .retain(|ended, _| self.waits.contains_key(ended));
                self.left_to_a_person
                    .retain(|ended| self.waits.contains_key(ended));
                self.next_iter = self.next_iter.saturating_add(1);
                self.breaker.backoff_due = false;
                self.budget.charge(
                    at,
                    Usage {
                        iterations: 1,
                        ..Usage::ZERO
                    },
                );
            }

            Event::PhaseStarted {
                iter,
                phase,
                attempt,
            } => {
                self.require_active(event)?;
                let iteration = self.open_iteration(event, *iter)?;
                require_phase_state(event, *phase, iteration.phase(*phase), "pending", |state| {
                    matches!(state, PhaseState::Pending)
                })?;
                check_predecessors(iteration, *phase)?;
                if *attempt != 1 {
                    return Err(TransitionError::WrongAttempt {
                        phase: *phase,
                        expected: 1,
                        given: *attempt,
                    });
                }
                self.set_phase(
                    *iter,
                    *phase,
                    PhaseState::Running {
                        attempt: 1,
                        started_at: at,
                        suspended: None,
                    },
                );
            }
            Event::PhaseResumed {
                iter,
                phase,
                attempt,
                ..
            } => {
                self.require_active(event)?;
                let iteration = self.open_iteration(event, *iter)?;
                let PhaseState::Running {
                    attempt: previous,
                    started_at,
                    suspended,
                } = iteration.phase(*phase)
                else {
                    return Err(wrong_phase_state(
                        event,
                        *phase,
                        iteration.phase(*phase),
                        "running",
                    ));
                };
                // Only a phase that was found open without a word of
                // explanation counts as a new attempt.
                let expected = if suspended.is_some() {
                    *previous
                } else {
                    previous.saturating_add(1)
                };
                if *attempt != expected {
                    return Err(TransitionError::WrongAttempt {
                        phase: *phase,
                        expected,
                        given: *attempt,
                    });
                }
                let started_at = *started_at;
                self.set_phase(
                    *iter,
                    *phase,
                    PhaseState::Running {
                        attempt: *attempt,
                        started_at,
                        suspended: None,
                    },
                );
            }
            Event::PhaseSuspended {
                iter,
                phase,
                reason,
            } => {
                let iteration = self.open_iteration(event, *iter)?;
                let PhaseState::Running {
                    attempt,
                    started_at,
                    suspended: None,
                } = iteration.phase(*phase)
                else {
                    return Err(wrong_phase_state(
                        event,
                        *phase,
                        iteration.phase(*phase),
                        "running and not suspended",
                    ));
                };
                let (attempt, started_at) = (*attempt, *started_at);
                self.set_phase(
                    *iter,
                    *phase,
                    PhaseState::Running {
                        attempt,
                        started_at,
                        suspended: Some(reason.clone()),
                    },
                );
            }
            Event::PhaseFinished {
                iter,
                phase,
                outcome,
            } => {
                let iteration = self.open_iteration(event, *iter)?;
                let PhaseState::Running { attempt, .. } = iteration.phase(*phase) else {
                    return Err(wrong_phase_state(
                        event,
                        *phase,
                        iteration.phase(*phase),
                        "running",
                    ));
                };
                let attempts = *attempt;
                self.set_phase(
                    *iter,
                    *phase,
                    PhaseState::Finished {
                        outcome: outcome.clone(),
                        attempts,
                    },
                );
            }
            Event::PhaseSkipped {
                iter,
                phase,
                reason,
            } => {
                let iteration = self.open_iteration(event, *iter)?;
                require_phase_state(event, *phase, iteration.phase(*phase), "pending", |state| {
                    matches!(state, PhaseState::Pending)
                })?;
                if *phase == Phase::Feedback {
                    return Err(TransitionError::CannotSkip {
                        phase: *phase,
                        why: "feedback always runs",
                    });
                }
                let earlier = &iteration.phases[..phase.index()];
                if let Some(position) = earlier.iter().position(|state| !state.is_settled()) {
                    return Err(TransitionError::OutOfOrder {
                        phase: *phase,
                        blocker: Phase::ALL[position],
                        blocker_state: earlier[position].name(),
                    });
                }
                if earlier.iter().all(PhaseState::has_passed) {
                    return Err(TransitionError::CannotSkip {
                        phase: *phase,
                        why: "no earlier phase failed or was skipped",
                    });
                }
                self.set_phase(
                    *iter,
                    *phase,
                    PhaseState::Skipped {
                        reason: reason.clone(),
                    },
                );
            }

            Event::StepIntent { iter, key, .. } => {
                let iteration = self.open_iteration(event, *iter)?;
                check_step_key(iteration, key)?;
                if let Some(StepState::Done { .. }) = iteration.steps.get(key) {
                    return Err(TransitionError::WrongStepState {
                        event: event.kind(),
                        key: key.clone(),
                        actual: "done",
                        needed: "absent, intent or failed",
                    });
                }
                self.set_step(*iter, key, StepState::Intent);
            }
            Event::StepDone { iter, key, result } => {
                let iteration = self.open_iteration(event, *iter)?;
                check_step_key(iteration, key)?;
                require_step_intent(event, iteration, key)?;
                // An item is worked on by one iteration at a time. Two
                // lanes that were offered the same item can both come back
                // with a plan for it; the second one is not accepted.
                if key == PLAN_ACCEPT_STEP
                    && let Some(item) = accepted_item(result)
                    && let Some(taken) = self
                        .taken_beside(*iter)
                        .into_iter()
                        .find(|taken| taken.id == item)
                {
                    return Err(TransitionError::ItemTaken {
                        item: taken.id,
                        by: taken.iter,
                    });
                }
                self.set_step(
                    *iter,
                    key,
                    StepState::Done {
                        result: result.clone(),
                    },
                );
                if let Some(iteration) = self.open.get_mut(iter) {
                    iteration.step_failures.remove(key);
                }
            }
            Event::StepFailed { iter, key, error } => {
                let iteration = self.open_iteration(event, *iter)?;
                check_step_key(iteration, key)?;
                require_step_intent(event, iteration, key)?;
                self.set_step(
                    *iter,
                    key,
                    StepState::Failed {
                        error: error.clone(),
                    },
                );
                if let Some(iteration) = self.open.get_mut(iter) {
                    let failures = iteration.step_failures.entry(key.clone()).or_insert(0);
                    *failures = failures.saturating_add(1);
                }
            }

            Event::ChangeDisposed { iter, disposition } => {
                let iteration = self.open_iteration(event, *iter)?;
                let feedback = iteration.phase(Phase::Feedback);
                if !matches!(feedback, PhaseState::Running { .. }) {
                    return Err(wrong_phase_state(
                        event,
                        Phase::Feedback,
                        feedback,
                        "running",
                    ));
                }
                if iteration.disposition.is_some() {
                    return Err(TransitionError::AlreadyDisposed { iter: *iter });
                }
                if let Some(iteration) = self.open.get_mut(iter) {
                    iteration.disposition = Some(*disposition);
                }
            }
            Event::IterationFinished { iter, outcome } => {
                let iteration = self.open_iteration(event, *iter)?;
                if let Some(position) = iteration
                    .phases
                    .iter()
                    .position(|state| !state.is_settled())
                {
                    return Err(TransitionError::UnsettledPhase {
                        iter: *iter,
                        phase: Phase::ALL[position],
                        actual: iteration.phases[position].name(),
                    });
                }
                let planned = iteration.planned();
                let came_second = iteration.came_second();
                let blames_the_item = !came_second && iteration.failure_blames_the_item();
                let merge = iteration.merge_result().cloned();
                self.open.remove(iter);
                if self.open.is_empty() {
                    self.open_since = None;
                }
                self.waits.remove(iter);
                self.totals.iterations += 1;
                let item = planned.as_ref().map(|(item, _)| item.clone());
                if matches!(
                    outcome,
                    IterationOutcome::Merged | IterationOutcome::Escalated
                ) {
                    self.settle_elsewhere(*iter, item.as_deref());
                }
                self.undecided.insert(*iter, item);
                if let Some((item, kind)) = planned {
                    self.work.note(&item, kind, *outcome, blames_the_item);
                }
                match outcome {
                    IterationOutcome::Merged => {
                        self.totals.merged += 1;
                        if let Some(merge) = merge {
                            Headway::take_in(&mut self.work.headway, &merge);
                        }
                        self.breaker = Breaker::default();
                        for iteration in self.open.values_mut() {
                            iteration.overtaken_by = Some(*iter);
                        }
                    }
                    IterationOutcome::Rejected => {
                        self.totals.rejected += 1;
                        if !came_second {
                            self.count_failure();
                        }
                    }
                    IterationOutcome::Abandoned => {
                        self.totals.abandoned += 1;
                        self.count_failure();
                    }
                    IterationOutcome::Escalated => {
                        self.totals.escalated += 1;
                        self.left_to_a_person.insert(*iter);
                    }
                    IterationOutcome::Reverted => {
                        self.totals.reverted += 1;
                        self.count_failure();
                    }
                    IterationOutcome::Broken => {
                        self.totals.broken += 1;
                        self.count_failure();
                        self.broken_base = Some(*iter);
                    }
                }
            }

            Event::WaitSet {
                until,
                reason,
                iter,
            } => {
                if let Some(iter) = iter
                    && !(1..self.next_iter).contains(iter)
                {
                    return Err(TransitionError::NothingToWait { iter: *iter });
                }
                let iter = iter.or_else(|| self.decided_by_a_person(reason));
                if reason == WAIT_BACKOFF {
                    self.breaker.backoff_due = false;
                }
                // Waiting on for the same thing is one wait, however often
                // the time of the next look is moved. Its beginning is
                // what tells how long the campaign has waited.
                let before = match iter {
                    Some(iter) => self.waits.get(&iter),
                    None => self.wait.as_ref(),
                };
                let since = before
                    .filter(|wait| wait.reason == *reason)
                    .map_or(at, |wait| wait.since);
                let wait = Wait {
                    until: *until,
                    reason: reason.clone(),
                    since,
                };
                match iter {
                    Some(iter) => {
                        self.waits.insert(iter, wait);
                    }
                    None => self.wait = Some(wait),
                }
            }
            Event::ItemReleased { item } => {
                self.work.item_failures.remove(item);
            }
            Event::CampaignStalled { merged } => match &mut self.work.headway {
                Some(headway) if headway.still == *merged && !headway.told => {
                    headway.told = true;
                }
                _ => return Err(TransitionError::NoStall),
            },
            Event::WaitCleared { iter, change } => {
                // A record without a number ends the wait of the campaign,
                // or the one an engine wrote without saying whose it is.
                let iter = match iter {
                    Some(iter) => Some(*iter),
                    None if self.wait.is_some() => None,
                    None => self.next_iter.checked_sub(1),
                };
                match iter {
                    None => self.wait = None,
                    Some(iter) => {
                        if self.waits.remove(&iter).is_none() {
                            return Err(TransitionError::NoWait);
                        }
                        // The wait of an iteration that has ended was for
                        // the person who decided about its change.
                        if let Some(item) = self.undecided.remove(&iter) {
                            self.settle_elsewhere(iter, item.as_deref());
                        }
                        if self.left_to_a_person.remove(&iter) {
                            match change {
                                Some(Disposition::Merged) => self.totals.escalated_merged += 1,
                                Some(Disposition::Closed) => self.totals.escalated_closed += 1,
                                Some(Disposition::Reverted) => {
                                    self.totals.escalated_reverted += 1;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Event::LanesSet { lanes } => {
                if *lanes == 0 {
                    return Err(TransitionError::NoLanes);
                }
                self.lanes = *lanes;
            }

            Event::BudgetCharged {
                iter, phase, usage, ..
            } => {
                if usage.iterations != 0 {
                    return Err(TransitionError::InvalidCharge {
                        why: "iterations are counted from their start records",
                    });
                }
                match (iter, phase) {
                    (None, Some(_)) => {
                        return Err(TransitionError::InvalidCharge {
                            why: "a phase is named without its iteration",
                        });
                    }
                    (Some(iter), phase) => {
                        let iteration = self.open_iteration(event, *iter)?;
                        if let Some(phase) = phase
                            && !matches!(iteration.phase(*phase), PhaseState::Running { .. })
                        {
                            return Err(wrong_phase_state(
                                event,
                                *phase,
                                iteration.phase(*phase),
                                "running",
                            ));
                        }
                    }
                    (None, None) => {}
                }
                self.budget.charge(at, *usage);
                if let Some(iteration) = iter.and_then(|iter| self.open.get_mut(&iter)) {
                    iteration.usage = iteration.usage.saturating_add(*usage);
                    if let Some(phase) = phase {
                        let spent = &mut iteration.phase_usage[phase.index()];
                        *spent = spent.saturating_add(*usage);
                    }
                }
            }
        }
        self.last_event_at = Some(at);
        Ok(())
    }

    /// The iteration a wait belongs to whose record does not say. Engines
    /// that worked on one thing at a time wrote the wait for the decision
    /// about a change without a number, and it was the last iteration's.
    fn decided_by_a_person(&self, reason: &str) -> Option<u64> {
        (reason == WAIT_REVIEW || reason == WAIT_REVERT)
            .then(|| self.next_iter.saturating_sub(1))
            .filter(|iter| *iter > 0)
    }

    /// Notes with every open iteration that the iteration `by` has finished
    /// with `item`.
    fn settle_elsewhere(&mut self, by: u64, item: Option<&str>) {
        let Some(item) = item else {
            return;
        };
        for iteration in self.open.values_mut() {
            iteration.settled_elsewhere.insert(item.to_owned(), by);
        }
    }

    /// What one budget scope has used as of `now`. `iter` is the open
    /// iteration that the scopes of an iteration and of a phase are about.
    /// They are zero when there is none.
    #[must_use]
    pub fn usage(&self, scope: Scope, iter: Option<u64>, now: Timestamp) -> Usage {
        let iteration = iter.and_then(|iter| self.iteration(iter));
        match scope {
            Scope::Total => self.budget.total,
            Scope::Daily => self.budget.daily(now),
            Scope::Iteration => iteration.map_or(Usage::ZERO, |iteration| iteration.usage),
            Scope::Phase(phase) => iteration.map_or(Usage::ZERO, |iteration| {
                iteration.phase_usage[phase.index()]
            }),
        }
    }

    fn require_active(&self, event: &Event) -> Result<(), TransitionError> {
        match self.status {
            CampaignStatus::Active => Ok(()),
            _ => Err(TransitionError::WrongStatus {
                event: event.kind(),
                actual: self.status.name(),
                needed: "active",
            }),
        }
    }

    fn open_iteration(&self, event: &Event, iter: u64) -> Result<&IterationState, TransitionError> {
        self.open
            .get(&iter)
            .ok_or_else(|| TransitionError::NotTheOpenIteration {
                event: event.kind(),
                given: iter,
                open: match self.open.len() {
                    0 => "no iteration is open".to_owned(),
                    1 => format!(
                        "iteration {} is open",
                        self.open.keys().next().copied().unwrap_or_default()
                    ),
                    _ => format!(
                        "the open iterations are {}",
                        self.open
                            .keys()
                            .map(u64::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                },
            })
    }

    fn set_phase(&mut self, iter: u64, phase: Phase, state: PhaseState) {
        if let Some(iteration) = self.open.get_mut(&iter) {
            iteration.phases[phase.index()] = state;
        }
    }

    fn set_step(&mut self, iter: u64, key: &str, state: StepState) {
        if let Some(iteration) = self.open.get_mut(&iter) {
            iteration.steps.insert(key.to_owned(), state);
        }
    }

    fn count_failure(&mut self) {
        self.breaker.consecutive_failures = self.breaker.consecutive_failures.saturating_add(1);
        self.breaker.backoff_due = true;
    }
}

fn wrong_phase_state(
    event: &Event,
    phase: Phase,
    actual: &PhaseState,
    needed: &'static str,
) -> TransitionError {
    TransitionError::WrongPhaseState {
        event: event.kind(),
        phase,
        actual: actual.name(),
        needed,
    }
}

fn require_phase_state(
    event: &Event,
    phase: Phase,
    actual: &PhaseState,
    needed: &'static str,
    accept: impl FnOnce(&PhaseState) -> bool,
) -> Result<(), TransitionError> {
    if accept(actual) {
        Ok(())
    } else {
        Err(wrong_phase_state(event, phase, actual, needed))
    }
}

/// A work phase needs every earlier phase to have passed. Feedback only needs
/// them settled, because it also runs after failures.
fn check_predecessors(iteration: &IterationState, phase: Phase) -> Result<(), TransitionError> {
    for earlier in &Phase::ALL[..phase.index()] {
        let state = iteration.phase(*earlier);
        let ready = if phase == Phase::Feedback {
            state.is_settled()
        } else {
            state.has_passed()
        };
        if !ready {
            return Err(TransitionError::OutOfOrder {
                phase,
                blocker: *earlier,
                blocker_state: state.name(),
            });
        }
    }
    Ok(())
}

fn check_step_key(iteration: &IterationState, key: &str) -> Result<(), TransitionError> {
    let well_formed = !key.is_empty()
        && key.len() <= MAX_STEP_KEY_LEN
        && key.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        });
    if !well_formed {
        return Err(TransitionError::InvalidStepKey {
            key: key.to_owned(),
        });
    }
    if iteration.running_phase().is_none() {
        return Err(TransitionError::StepOutsidePhase {
            key: key.to_owned(),
        });
    }
    Ok(())
}

fn require_step_intent(
    event: &Event,
    iteration: &IterationState,
    key: &str,
) -> Result<(), TransitionError> {
    let actual = match iteration.steps.get(key) {
        Some(StepState::Intent) => return Ok(()),
        Some(StepState::Done { .. }) => "done",
        Some(StepState::Failed { .. }) => "failed",
        None => "absent",
    };
    Err(TransitionError::WrongStepState {
        event: event.kind(),
        key: key.to_owned(),
        actual,
        needed: "intent",
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::event::FailureKind;

    const T0: Timestamp = Timestamp::UNIX_EPOCH;

    /// The iteration that has the item, if one does.
    fn has(state: &CampaignState, item: &str) -> Option<u64> {
        state
            .taken_items()
            .find(|(taken, _)| *taken == item)
            .map(|(_, by)| by)
    }

    fn created() -> CampaignState {
        let mut state = CampaignState::new();
        state
            .apply(
                T0,
                &Event::CampaignCreated {
                    name: "demo".into(),
                    mission: "build a thing".into(),
                },
            )
            .unwrap();
        state
    }

    fn apply_all(state: &mut CampaignState, events: &[Event]) {
        for event in events {
            state
                .apply(T0, event)
                .unwrap_or_else(|error| panic!("{event:?} was rejected: {error}"));
        }
    }

    fn started(iter: u64, phase: Phase) -> Event {
        Event::PhaseStarted {
            iter,
            phase,
            attempt: 1,
        }
    }

    fn passed(iter: u64, phase: Phase) -> Event {
        Event::PhaseFinished {
            iter,
            phase,
            outcome: PhaseOutcome::Passed,
        }
    }

    fn failed(iter: u64, phase: Phase) -> Event {
        Event::PhaseFinished {
            iter,
            phase,
            outcome: PhaseOutcome::Failed {
                reason: FailureKind::GateFailed,
                detail: String::new(),
            },
        }
    }

    /// Runs one whole iteration that ends with the given disposition.
    fn full_iteration(iter: u64, disposition: Disposition) -> Vec<Event> {
        let mut events = vec![Event::IterationStarted { iter }];
        for phase in Phase::ALL {
            events.push(started(iter, phase));
            if phase == Phase::Feedback {
                events.push(Event::ChangeDisposed { iter, disposition });
            }
            events.push(passed(iter, phase));
        }
        let outcome = match disposition {
            Disposition::Merged => IterationOutcome::Merged,
            Disposition::Closed => IterationOutcome::Rejected,
            Disposition::Escalated => IterationOutcome::Escalated,
            Disposition::Reverted => IterationOutcome::Reverted,
            Disposition::Broken => IterationOutcome::Broken,
        };
        events.push(Event::IterationFinished { iter, outcome });
        events
    }

    /// One whole iteration that planned `item` as work of `kind` and ended
    /// with `outcome`. With `failing`, that phase fails for that reason and
    /// the phases after it are skipped, except the feedback.
    fn worked_on(
        iter: u64,
        item: &str,
        kind: &str,
        outcome: IterationOutcome,
        failing: Option<(Phase, FailureKind)>,
    ) -> Vec<Event> {
        let mut events = vec![Event::IterationStarted { iter }];
        let mut broken = false;
        for phase in Phase::ALL {
            if broken && phase != Phase::Feedback {
                events.push(Event::PhaseSkipped {
                    iter,
                    phase,
                    reason: "an earlier phase failed".into(),
                });
                continue;
            }
            events.push(started(iter, phase));
            if phase == Phase::Plan {
                events.push(Event::StepIntent {
                    iter,
                    key: PLAN_ACCEPT_STEP.into(),
                    detail: Value::Null,
                });
                events.push(Event::StepDone {
                    iter,
                    key: PLAN_ACCEPT_STEP.into(),
                    result: json!({"item": item, "kind": kind, "title": "t"}),
                });
            }
            match failing {
                Some((failed, reason)) if failed == phase => {
                    broken = true;
                    events.push(Event::PhaseFinished {
                        iter,
                        phase,
                        outcome: PhaseOutcome::Failed {
                            reason,
                            detail: String::new(),
                        },
                    });
                }
                _ => events.push(passed(iter, phase)),
            }
        }
        events.push(Event::IterationFinished { iter, outcome });
        events
    }

    #[test]
    fn failures_are_counted_for_the_item_an_iteration_planned() {
        let mut state = created();
        let gates = Some((Phase::Build, FailureKind::GateFailed));
        apply_all(
            &mut state,
            &worked_on(1, "hard", "bug", IterationOutcome::Abandoned, gates),
        );
        apply_all(
            &mut state,
            &worked_on(2, "other", "feature", IterationOutcome::Rejected, None),
        );
        apply_all(
            &mut state,
            &worked_on(3, "hard", "bug", IterationOutcome::Reverted, None),
        );
        assert_eq!(state.work.failures_of("hard"), 2);
        assert_eq!(state.work.failures_of("other"), 1);
        assert_eq!(state.work.failures_of("never-planned"), 0);
        assert_eq!(state.work.kind_streak, None);

        // An iteration without an accepted plan worked on no item.
        let mut events = full_iteration(4, Disposition::Closed);
        events.retain(|event| !matches!(event, Event::ChangeDisposed { .. }));
        let before = state.work.clone();
        apply_all(&mut state, &events);
        assert_eq!(state.work, before);
    }

    #[test]
    fn a_failure_that_says_nothing_about_the_item_is_not_counted() {
        for reason in [
            FailureKind::ExecutorError,
            FailureKind::ResumeLimit,
            FailureKind::Internal,
        ] {
            let mut state = created();
            apply_all(
                &mut state,
                &worked_on(
                    1,
                    "item",
                    "feature",
                    IterationOutcome::Abandoned,
                    Some((Phase::Build, reason)),
                ),
            );
            assert_eq!(state.work.failures_of("item"), 0, "{reason:?}");
        }
        for reason in [
            FailureKind::BudgetExhausted,
            FailureKind::NoProgress,
            FailureKind::GateFailed,
            FailureKind::Regression,
            FailureKind::AcceptanceUnmet,
            FailureKind::InvalidOutput,
            FailureKind::PolicyRejected,
            FailureKind::SecretFound,
            FailureKind::FileRefused,
        ] {
            let mut state = created();
            apply_all(
                &mut state,
                &worked_on(
                    1,
                    "item",
                    "feature",
                    IterationOutcome::Abandoned,
                    Some((Phase::Build, reason)),
                ),
            );
            assert_eq!(state.work.failures_of("item"), 1, "{reason:?}");
        }
        // A change a person was left with is not a verdict on the item.
        let mut state = created();
        apply_all(
            &mut state,
            &worked_on(1, "item", "feature", IterationOutcome::Escalated, None),
        );
        assert_eq!(state.work.failures_of("item"), 0);
    }

    #[test]
    fn of_many_items_that_failed_those_that_failed_most_are_remembered() {
        let mut state = created();
        let gates = Some((Phase::Experiment, FailureKind::GateFailed));
        let last = u64::try_from(MAX_FAILED_ITEMS).unwrap() + 40;
        for iter in 1..=last {
            // The first two iterations are about the same item, whose name
            // is the first of all.
            let item = if iter <= 2 {
                "a-stubborn-one".to_owned()
            } else {
                format!("task-{iter:06}")
            };
            apply_all(
                &mut state,
                &worked_on(iter, &item, "bug", IterationOutcome::Abandoned, gates),
            );
        }
        assert_eq!(state.work.item_failures.len(), MAX_FAILED_ITEMS);
        assert_eq!(state.work.failures_of("a-stubborn-one"), 2);
        assert_eq!(state.work.failures_of(&format!("task-{last:06}")), 1);
        assert_eq!(state.work.failures_of("task-000003"), 0);
    }

    /// An iteration that was merged with its ratcheted metric at `value`.
    fn merged_at(iter: u64, value: f64, outcome: IterationOutcome) -> Vec<Event> {
        let mut events = worked_on(iter, "item", "feature", outcome, None);
        let merge = format!("{MERGE_STEP_PREFIX}1");
        let feedback = events
            .iter()
            .position(|event| *event == started(iter, Phase::Feedback))
            .unwrap();
        events.splice(
            feedback + 1..=feedback,
            [
                Event::StepIntent {
                    iter,
                    key: merge.clone(),
                    detail: Value::Null,
                },
                Event::StepDone {
                    iter,
                    key: merge,
                    result: json!({
                        "result": "merged",
                        "standing": {"play.rate": {"value": value, "up": true}},
                    }),
                },
            ],
        );
        events
    }

    #[test]
    fn merges_that_move_nothing_are_counted_and_told_of_once() {
        let mut state = created();
        for iter in 1..=3 {
            apply_all(&mut state, &merged_at(iter, 0.5, IterationOutcome::Merged));
        }
        assert_eq!(state.work.headway.as_ref().unwrap().still, 2);
        // The record has to say what the records before it say.
        let stalled = |merged| Event::CampaignStalled { merged };
        assert_eq!(state.apply(T0, &stalled(3)), Err(TransitionError::NoStall));
        apply_all(&mut state, &[stalled(2)]);
        assert!(state.work.headway.as_ref().unwrap().told);
        assert_eq!(state.apply(T0, &stalled(2)), Err(TransitionError::NoStall));
        // What was merged and undone is no progress, and no standstill.
        apply_all(&mut state, &merged_at(4, 0.9, IterationOutcome::Reverted));
        assert_eq!(state.work.headway.as_ref().unwrap().still, 2);
        apply_all(&mut state, &merged_at(5, 0.6, IterationOutcome::Merged));
        let headway = state.work.headway.as_ref().unwrap();
        assert_eq!((headway.still, headway.told), (0, false));
        assert_eq!(
            created().apply(T0, &stalled(0)),
            Err(TransitionError::NoStall)
        );
    }

    #[test]
    fn a_merge_and_a_release_both_start_the_count_of_an_item_again() {
        let mut state = created();
        let gates = Some((Phase::Experiment, FailureKind::GateFailed));
        apply_all(
            &mut state,
            &worked_on(1, "a", "bug", IterationOutcome::Abandoned, gates),
        );
        apply_all(
            &mut state,
            &worked_on(2, "b", "bug", IterationOutcome::Abandoned, gates),
        );
        apply_all(
            &mut state,
            &worked_on(3, "a", "bug", IterationOutcome::Merged, None),
        );
        assert_eq!(state.work.failures_of("a"), 0);
        assert_eq!(state.work.failures_of("b"), 1);

        apply_all(&mut state, &[Event::ItemReleased { item: "b".into() }]);
        assert_eq!(state.work.failures_of("b"), 0);
        // Releasing what was never set aside is not an error.
        apply_all(&mut state, &[Event::ItemReleased { item: "z".into() }]);
        assert!(state.work.item_failures.is_empty());
        // It needs a campaign, like everything else.
        assert_eq!(
            CampaignState::new().apply(T0, &Event::ItemReleased { item: "z".into() }),
            Err(TransitionError::NotCreated)
        );
    }

    #[test]
    fn merged_iterations_of_one_kind_in_a_row_are_counted() {
        let mut state = created();
        let merged = IterationOutcome::Merged;
        apply_all(&mut state, &worked_on(1, "a", "docs", merged, None));
        apply_all(&mut state, &worked_on(2, "b", "docs", merged, None));
        assert_eq!(
            state.work.kind_streak,
            Some(KindStreak {
                kind: WorkKind::Docs,
                merged: 2
            })
        );
        // What was not merged neither adds to the row nor ends it.
        apply_all(
            &mut state,
            &worked_on(3, "c", "feature", IterationOutcome::Rejected, None),
        );
        apply_all(&mut state, &worked_on(4, "d", "docs", merged, None));
        assert_eq!(state.work.kind_streak.map(|streak| streak.merged), Some(3));
        apply_all(&mut state, &worked_on(5, "e", "feature", merged, None));
        assert_eq!(
            state.work.kind_streak,
            Some(KindStreak {
                kind: WorkKind::Feature,
                merged: 1
            })
        );
    }

    #[test]
    fn a_merged_iteration_walks_all_four_phases() {
        let mut state = created();
        apply_all(&mut state, &full_iteration(1, Disposition::Merged));
        assert!(state.open.is_empty());
        assert_eq!(state.next_iter, 2);
        assert_eq!(state.totals.iterations, 1);
        assert_eq!(state.totals.merged, 1);
        assert_eq!(state.breaker, Breaker::default());
    }

    #[test]
    fn nothing_happens_before_creation_except_repair() {
        let mut state = CampaignState::new();
        assert_eq!(
            state.apply(T0, &Event::IterationStarted { iter: 1 }),
            Err(TransitionError::NotCreated)
        );
        state
            .apply(T0, &Event::LedgerRepaired { dropped_bytes: 3 })
            .unwrap();
        state
            .apply(
                T0,
                &Event::LedgerRewound {
                    known_seq: 5,
                    known_hash: "00".repeat(32),
                    head_seq: 2,
                },
            )
            .unwrap();
        state
            .apply(
                T0,
                &Event::LedgerRestored {
                    branch: "treadmill/ledger".into(),
                    commit: "00".repeat(20),
                    head_seq: 2,
                },
            )
            .unwrap();
        assert_eq!(state.campaign, None);
        let mut state = created();
        assert_eq!(
            state.apply(
                T0,
                &Event::CampaignCreated {
                    name: "again".into(),
                    mission: String::new(),
                }
            ),
            Err(TransitionError::AlreadyCreated)
        );
    }

    #[test]
    fn phases_cannot_start_out_of_order() {
        let mut state = created();
        apply_all(&mut state, &[Event::IterationStarted { iter: 1 }]);
        assert!(matches!(
            state.apply(T0, &started(1, Phase::Build)),
            Err(TransitionError::OutOfOrder {
                phase: Phase::Build,
                blocker: Phase::Plan,
                blocker_state: "pending",
            })
        ));
        apply_all(&mut state, &[started(1, Phase::Plan)]);
        assert!(matches!(
            state.apply(T0, &started(1, Phase::Build)),
            Err(TransitionError::OutOfOrder {
                blocker_state: "running",
                ..
            })
        ));
        // A phase cannot start twice either.
        assert!(matches!(
            state.apply(T0, &started(1, Phase::Plan)),
            Err(TransitionError::WrongPhaseState { .. })
        ));
    }

    #[test]
    fn a_failed_phase_blocks_work_phases_but_not_feedback() {
        let mut state = created();
        apply_all(
            &mut state,
            &[
                Event::IterationStarted { iter: 1 },
                started(1, Phase::Plan),
                passed(1, Phase::Plan),
                started(1, Phase::Build),
                failed(1, Phase::Build),
            ],
        );
        assert!(matches!(
            state.apply(T0, &started(1, Phase::Experiment)),
            Err(TransitionError::OutOfOrder {
                blocker: Phase::Build,
                blocker_state: "failed",
                ..
            })
        ));
        // Feedback must wait until the experiment is settled, here by a skip.
        assert!(matches!(
            state.apply(T0, &started(1, Phase::Feedback)),
            Err(TransitionError::OutOfOrder {
                blocker: Phase::Experiment,
                ..
            })
        ));
        apply_all(
            &mut state,
            &[
                Event::PhaseSkipped {
                    iter: 1,
                    phase: Phase::Experiment,
                    reason: "build failed".into(),
                },
                started(1, Phase::Feedback),
                passed(1, Phase::Feedback),
                Event::IterationFinished {
                    iter: 1,
                    outcome: IterationOutcome::Abandoned,
                },
            ],
        );
        assert_eq!(state.totals.abandoned, 1);
        assert_eq!(state.breaker.consecutive_failures, 1);
    }

    #[test]
    fn skipping_needs_an_earlier_failure_and_never_applies_to_feedback() {
        let mut state = created();
        apply_all(
            &mut state,
            &[
                Event::IterationStarted { iter: 1 },
                started(1, Phase::Plan),
                passed(1, Phase::Plan),
            ],
        );
        let skip = |phase| Event::PhaseSkipped {
            iter: 1,
            phase,
            reason: "because".into(),
        };
        assert!(matches!(
            state.apply(T0, &skip(Phase::Build)),
            Err(TransitionError::CannotSkip { .. })
        ));
        assert!(matches!(
            state.apply(T0, &skip(Phase::Experiment)),
            Err(TransitionError::OutOfOrder { .. })
        ));
        apply_all(
            &mut state,
            &[
                started(1, Phase::Build),
                failed(1, Phase::Build),
                skip(Phase::Experiment),
            ],
        );
        assert!(matches!(
            state.apply(T0, &skip(Phase::Feedback)),
            Err(TransitionError::CannotSkip {
                why: "feedback always runs",
                ..
            })
        ));
    }

    #[test]
    fn resume_continues_the_attempt_sequence() {
        let mut state = created();
        apply_all(
            &mut state,
            &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
        );
        let resume = |attempt| Event::PhaseResumed {
            iter: 1,
            phase: Phase::Plan,
            attempt,
            cause: "crash".into(),
        };
        assert!(matches!(
            state.apply(T0, &resume(3)),
            Err(TransitionError::WrongAttempt {
                expected: 2,
                given: 3,
                ..
            })
        ));
        apply_all(&mut state, &[resume(2), resume(3), passed(1, Phase::Plan)]);
        assert_eq!(
            state.current().unwrap().phase(Phase::Plan),
            &PhaseState::Finished {
                outcome: PhaseOutcome::Passed,
                attempts: 3,
            }
        );
        // A finished phase cannot be resumed.
        assert!(matches!(
            state.apply(T0, &resume(4)),
            Err(TransitionError::WrongPhaseState { .. })
        ));
    }

    #[test]
    fn paused_and_halted_campaigns_start_nothing() {
        let pause = Event::CampaignPaused {
            reason: "maintenance".into(),
        };
        let halt = Event::CampaignHalted {
            reason: HaltReason::Operator {
                note: "stop".into(),
            },
        };
        for stop in [pause, halt] {
            let mut state = created();
            apply_all(
                &mut state,
                &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
            );
            apply_all(&mut state, std::slice::from_ref(&stop));
            // The running phase may still record its end...
            apply_all(&mut state, &[passed(1, Phase::Plan)]);
            // ...but nothing new starts.
            assert!(matches!(
                state.apply(T0, &started(1, Phase::Build)),
                Err(TransitionError::WrongStatus { .. })
            ));
            apply_all(&mut state, &[Event::CampaignResumed {}]);
            apply_all(&mut state, &[started(1, Phase::Build)]);
        }

        let mut state = created();
        apply_all(
            &mut state,
            &[Event::CampaignPaused {
                reason: String::new(),
            }],
        );
        assert!(matches!(
            state.apply(T0, &Event::IterationStarted { iter: 1 }),
            Err(TransitionError::WrongStatus { .. })
        ));
        assert!(matches!(
            state.apply(
                T0,
                &Event::CampaignPaused {
                    reason: String::new()
                }
            ),
            Err(TransitionError::WrongStatus { .. })
        ));
    }

    #[test]
    fn resuming_an_active_campaign_is_an_error() {
        let mut state = created();
        assert!(matches!(
            state.apply(T0, &Event::CampaignResumed {}),
            Err(TransitionError::WrongStatus { .. })
        ));
    }

    #[test]
    fn iteration_numbers_are_contiguous() {
        let mut state = created();
        assert_eq!(
            state.apply(T0, &Event::IterationStarted { iter: 2 }),
            Err(TransitionError::WrongIterationNumber {
                expected: 1,
                given: 2,
            })
        );
        apply_all(&mut state, &[Event::IterationStarted { iter: 1 }]);
        // The number is taken once the iteration has started, not once it
        // has finished.
        assert_eq!(state.next_iter, 2);
        for given in [1, 3] {
            assert_eq!(
                state.apply(T0, &Event::IterationStarted { iter: given }),
                Err(TransitionError::WrongIterationNumber { expected: 2, given })
            );
        }
        assert!(matches!(
            state.apply(T0, &started(2, Phase::Plan)),
            Err(TransitionError::NotTheOpenIteration { given: 2, .. })
        ));
    }

    fn accept(iter: u64, item: &str) -> [Event; 2] {
        [
            Event::StepIntent {
                iter,
                key: PLAN_ACCEPT_STEP.into(),
                detail: Value::Null,
            },
            Event::StepDone {
                iter,
                key: PLAN_ACCEPT_STEP.into(),
                result: serde_json::json!({ "item": item, "kind": "feature" }),
            },
        ]
    }

    #[test]
    fn an_item_is_worked_on_by_one_open_iteration_at_a_time() {
        let mut state = created();
        apply_all(
            &mut state,
            &[
                Event::IterationStarted { iter: 1 },
                started(1, Phase::Plan),
                Event::IterationStarted { iter: 2 },
                started(2, Phase::Plan),
            ],
        );
        assert_eq!(has(&state, "alpha"), None);
        apply_all(&mut state, &accept(1, "alpha"));
        assert_eq!(has(&state, "alpha"), Some(1));
        assert_eq!(state.iteration(1).unwrap().item(), Some("alpha"));
        assert_eq!(state.iteration(2).unwrap().item(), None);

        // Iteration 2 was offered the same item before iteration 1 was
        // accepted, and comes back with a plan for it.
        let [intent, done] = accept(2, "alpha");
        apply_all(&mut state, &[intent]);
        let before = state.clone();
        let error = state.apply(T0, &done).unwrap_err();
        assert_eq!(
            error,
            TransitionError::ItemTaken {
                item: "alpha".into(),
                by: 1
            }
        );
        assert_eq!(
            error.to_string(),
            "the item \"alpha\" is being worked on by iteration 1"
        );
        assert_eq!(state, before);

        // Only an accepted plan takes an item. What another step says
        // about it is that step's business.
        apply_all(
            &mut state,
            &[
                Event::StepIntent {
                    iter: 2,
                    key: "plan.note".into(),
                    detail: Value::Null,
                },
                Event::StepDone {
                    iter: 2,
                    key: "plan.note".into(),
                    result: serde_json::json!({ "item": "alpha" }),
                },
            ],
        );
        assert_eq!(has(&state, "alpha"), Some(1));

        // Another item is fine.
        let [_, other] = accept(2, "beta");
        apply_all(&mut state, &[other]);
        assert_eq!(
            state.taken_items().collect::<Vec<_>>(),
            [("alpha", 1), ("beta", 2)]
        );

        // Each is told what the other has, and not what it has itself.
        let beside = |iter| {
            state
                .taken_beside(iter)
                .into_iter()
                .map(|taken| (taken.id, taken.iter))
                .collect::<Vec<_>>()
        };
        assert_eq!(beside(1), [("beta".to_owned(), 2)]);
        assert_eq!(beside(2), [("alpha".to_owned(), 1)]);
        assert_eq!(beside(3).len(), 2);

        // The item is free again when the iteration is over.
        apply_all(
            &mut state,
            &[
                failed(1, Phase::Plan),
                Event::PhaseSkipped {
                    iter: 1,
                    phase: Phase::Build,
                    reason: "an earlier phase failed".into(),
                },
                Event::PhaseSkipped {
                    iter: 1,
                    phase: Phase::Experiment,
                    reason: "an earlier phase failed".into(),
                },
                started(1, Phase::Feedback),
                passed(1, Phase::Feedback),
                Event::IterationFinished {
                    iter: 1,
                    outcome: IterationOutcome::Abandoned,
                },
                Event::IterationStarted { iter: 3 },
                started(3, Phase::Plan),
            ],
        );
        assert_eq!(has(&state, "alpha"), None);
        apply_all(&mut state, &accept(3, "alpha"));
        assert_eq!(has(&state, "alpha"), Some(3));
    }

    /// The way to the end of an iteration whose plan was accepted.
    fn to_the_end(iter: u64, outcome: IterationOutcome) -> Vec<Event> {
        let mut events = vec![passed(iter, Phase::Plan)];
        for phase in [Phase::Build, Phase::Experiment, Phase::Feedback] {
            events.push(started(iter, phase));
            events.push(passed(iter, phase));
        }
        events.push(Event::IterationFinished { iter, outcome });
        events
    }

    #[test]
    fn an_item_that_was_finished_beside_an_iteration_is_not_its_to_plan() {
        let begin = |iter| [Event::IterationStarted { iter }, started(iter, Phase::Plan)];
        let accept = |iter, item: &str| {
            [
                Event::StepIntent {
                    iter,
                    key: PLAN_ACCEPT_STEP.into(),
                    detail: Value::Null,
                },
                Event::StepDone {
                    iter,
                    key: PLAN_ACCEPT_STEP.into(),
                    result: serde_json::json!({ "item": item, "kind": "feature" }),
                },
            ]
        };
        for (outcome, free) in [
            (IterationOutcome::Merged, false),
            (IterationOutcome::Escalated, false),
            (IterationOutcome::Rejected, true),
        ] {
            let mut state = created();
            apply_all(&mut state, &begin(1));
            apply_all(&mut state, &accept(1, "alpha"));
            apply_all(&mut state, &begin(2));
            apply_all(&mut state, &to_the_end(1, outcome));
            // Until the change was looked at, nobody takes the item. The
            // start of an iteration says that it was.
            assert_eq!(has(&state, "alpha"), Some(1), "{outcome:?}");
            apply_all(&mut state, &begin(3));
            assert_eq!(has(&state, "alpha"), None, "{outcome:?}");
            // Iteration 2 started from a base branch that did not have the
            // work yet; iteration 3 sees for itself.
            let [intent, done] = accept(2, "alpha");
            apply_all(&mut state, &[intent]);
            assert_eq!(state.apply(T0, &done).is_ok(), free, "{outcome:?}");
            if !free {
                apply_all(&mut state, &accept(3, "alpha"));
            }
        }
    }

    #[test]
    fn the_item_of_a_change_that_lies_with_a_person_is_taken() {
        let mut state = created();
        apply_all(
            &mut state,
            &[
                Event::IterationStarted { iter: 1 },
                started(1, Phase::Plan),
                Event::StepIntent {
                    iter: 1,
                    key: PLAN_ACCEPT_STEP.into(),
                    detail: Value::Null,
                },
                Event::StepDone {
                    iter: 1,
                    key: PLAN_ACCEPT_STEP.into(),
                    result: serde_json::json!({ "item": "alpha", "kind": "feature" }),
                },
            ],
        );
        apply_all(&mut state, &to_the_end(1, IterationOutcome::Escalated));
        apply_all(
            &mut state,
            &[
                Event::WaitSet {
                    until: None,
                    reason: WAIT_REVIEW.into(),
                    iter: Some(1),
                },
                Event::IterationStarted { iter: 2 },
            ],
        );
        assert_eq!(state.lanes_in_use(), 2);
        assert_eq!(has(&state, "alpha"), Some(1));
        // The person decided. Iteration 2 began before that.
        apply_all(
            &mut state,
            &[Event::WaitCleared {
                iter: Some(1),
                change: None,
            }],
        );
        assert_eq!(state.lanes_in_use(), 1);
        assert_eq!(has(&state, "alpha"), None);
        assert_eq!(state.taken_beside(2).len(), 1);
        assert!(state.taken_beside(3).is_empty());
    }

    #[test]
    fn what_a_person_made_of_a_change_is_counted_once_and_only_where_it_was_left_to_them() {
        let decided = |outcome, change| {
            let mut state = created();
            apply_all(
                &mut state,
                &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
            );
            apply_all(&mut state, &to_the_end(1, outcome));
            assert_eq!(
                state.left_to_a_person.contains(&1),
                outcome == IterationOutcome::Escalated
            );
            apply_all(
                &mut state,
                &[
                    Event::WaitSet {
                        until: None,
                        reason: WAIT_REVIEW.into(),
                        iter: Some(1),
                    },
                    Event::WaitCleared {
                        iter: Some(1),
                        change,
                    },
                ],
            );
            assert!(state.left_to_a_person.is_empty());
            let totals = state.totals;
            (
                totals.escalated,
                totals.escalated_merged,
                totals.escalated_closed,
                totals.escalated_reverted,
            )
        };
        let left = IterationOutcome::Escalated;
        assert_eq!(decided(left, Some(Disposition::Merged)), (1, 1, 0, 0));
        assert_eq!(decided(left, Some(Disposition::Closed)), (1, 0, 1, 0));
        assert_eq!(decided(left, Some(Disposition::Reverted)), (1, 0, 0, 1));
        // A journal from before the decision was written down.
        assert_eq!(decided(left, None), (1, 0, 0, 0));
        assert_eq!(
            decided(IterationOutcome::Merged, Some(Disposition::Merged)),
            (0, 0, 0, 0)
        );
    }

    #[test]
    fn a_wait_for_a_decision_without_a_number_is_the_last_iterations() {
        // As engines that knew one lane wrote it.
        let mut state = created();
        apply_all(
            &mut state,
            &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
        );
        apply_all(&mut state, &to_the_end(1, IterationOutcome::Escalated));
        for reason in [WAIT_REVIEW, WAIT_REVERT] {
            apply_all(
                &mut state,
                &[Event::WaitSet {
                    until: None,
                    reason: reason.into(),
                    iter: None,
                }],
            );
            assert_eq!(state.wait, None);
            assert_eq!(state.waits[&1].reason, reason);
        }
        apply_all(
            &mut state,
            &[Event::WaitCleared {
                iter: None,
                change: None,
            }],
        );
        assert!(state.waits.is_empty());
        assert_eq!(
            state.apply(
                T0,
                &Event::WaitCleared {
                    iter: None,
                    change: None
                }
            ),
            Err(TransitionError::NoWait)
        );
        // Any other wait without a number is the campaign's.
        apply_all(
            &mut state,
            &[Event::WaitSet {
                until: None,
                reason: "error".into(),
                iter: None,
            }],
        );
        assert!(state.wait.is_some() && state.waits.is_empty());
    }

    #[test]
    fn only_iterations_that_started_wait_and_a_campaign_has_a_lane() {
        let mut state = created();
        apply_all(&mut state, &[Event::IterationStarted { iter: 1 }]);
        for iter in [0, 2] {
            let wait = Event::WaitSet {
                until: None,
                reason: "error".into(),
                iter: Some(iter),
            };
            assert_eq!(
                state.apply(T0, &wait),
                Err(TransitionError::NothingToWait { iter })
            );
        }
        assert_eq!(state.lanes, 1);
        assert_eq!(
            state.apply(T0, &Event::LanesSet { lanes: 0 }),
            Err(TransitionError::NoLanes)
        );
        apply_all(&mut state, &[Event::LanesSet { lanes: 3 }]);
        assert_eq!(state.lanes, 3);
    }

    #[test]
    fn several_iterations_can_be_open_and_each_goes_its_own_way() {
        let mut state = created();
        apply_all(
            &mut state,
            &[
                Event::IterationStarted { iter: 1 },
                started(1, Phase::Plan),
                Event::IterationStarted { iter: 2 },
                started(2, Phase::Plan),
                passed(2, Phase::Plan),
                started(2, Phase::Build),
            ],
        );
        assert_eq!(state.next_iter, 3);
        assert_eq!(state.open.keys().copied().collect::<Vec<_>>(), [1, 2]);
        // What happens in one says nothing about the other.
        assert_eq!(
            state.iteration(1).unwrap().current_phase(),
            Some(Phase::Plan)
        );
        assert_eq!(
            state.iteration(2).unwrap().current_phase(),
            Some(Phase::Build)
        );
        assert_eq!(state.iteration(3), None);
        // The one with the lowest number is the one a campaign with a
        // single lane would be working on.
        assert_eq!(state.current().unwrap().iter, 1);
        assert_eq!(state.totals.iterations, 0);

        // Steps and charges land in the iteration they name.
        apply_all(
            &mut state,
            &[
                Event::StepIntent {
                    iter: 2,
                    key: "build.commit".into(),
                    detail: Value::Null,
                },
                Event::StepFailed {
                    iter: 2,
                    key: "build.commit".into(),
                    error: "no".into(),
                },
                Event::BudgetCharged {
                    iter: Some(2),
                    phase: Some(Phase::Build),
                    usage: Usage {
                        agent_runs: 3,
                        ..Usage::ZERO
                    },
                    estimated: false,
                    source: "test".into(),
                },
            ],
        );
        assert!(state.iteration(1).unwrap().steps.is_empty());
        assert_eq!(state.iteration(1).unwrap().usage, Usage::ZERO);
        let second = state.iteration(2).unwrap();
        assert_eq!(second.step_failures.get("build.commit"), Some(&1));
        assert_eq!(second.usage.agent_runs, 3);
        assert_eq!(second.phase_usage[Phase::Build.index()].agent_runs, 3);
        // A phase of the other iteration is judged by that iteration.
        assert!(matches!(
            state.apply(T0, &started(1, Phase::Build)),
            Err(TransitionError::OutOfOrder { .. })
        ));

        // The later one can finish first. The earlier stays open and keeps
        // its number; the next one gets a new number.
        apply_all(
            &mut state,
            &[
                Event::PhaseFinished {
                    iter: 2,
                    phase: Phase::Build,
                    outcome: PhaseOutcome::Failed {
                        reason: FailureKind::GateFailed,
                        detail: "gates".into(),
                    },
                },
                Event::PhaseSkipped {
                    iter: 2,
                    phase: Phase::Experiment,
                    reason: "build failed".into(),
                },
                started(2, Phase::Feedback),
                passed(2, Phase::Feedback),
                Event::IterationFinished {
                    iter: 2,
                    outcome: IterationOutcome::Abandoned,
                },
            ],
        );
        assert_eq!(state.open.keys().copied().collect::<Vec<_>>(), [1]);
        assert_eq!(state.next_iter, 3);
        assert_eq!(state.totals.iterations, 1);
        assert_eq!(state.totals.abandoned, 1);
        let error = state.apply(T0, &started(2, Phase::Plan)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "phase.started names iteration 2, but iteration 1 is open"
        );
        apply_all(&mut state, &[Event::IterationStarted { iter: 3 }]);
        let error = state.apply(T0, &started(2, Phase::Plan)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "phase.started names iteration 2, but the open iterations are 1, 3"
        );
        // A repository is not exchanged under any of them.
        assert_eq!(
            state.apply(
                T0,
                &Event::CampaignAttached {
                    repo: "/srv/elsewhere.git".into(),
                    base: "main".into(),
                }
            ),
            Err(TransitionError::IterationOpen { open: 1 })
        );
    }

    #[test]
    fn an_iteration_cannot_finish_with_unsettled_phases() {
        let mut state = created();
        apply_all(
            &mut state,
            &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
        );
        assert_eq!(
            state.apply(
                T0,
                &Event::IterationFinished {
                    iter: 1,
                    outcome: IterationOutcome::Abandoned,
                }
            ),
            Err(TransitionError::UnsettledPhase {
                iter: 1,
                phase: Phase::Plan,
                actual: "running",
            })
        );
    }

    #[test]
    fn steps_follow_intent_then_done_or_failed() {
        let mut state = created();
        apply_all(&mut state, &[Event::IterationStarted { iter: 1 }]);
        let intent = |key: &str| Event::StepIntent {
            iter: 1,
            key: key.into(),
            detail: Value::Null,
        };
        let done = |key: &str| Event::StepDone {
            iter: 1,
            key: key.into(),
            result: json!({"ok": true}),
        };
        let step_failed = |key: &str| Event::StepFailed {
            iter: 1,
            key: key.into(),
            error: "nope".into(),
        };

        assert!(matches!(
            state.apply(T0, &intent("plan.x")),
            Err(TransitionError::StepOutsidePhase { .. })
        ));
        apply_all(&mut state, &[started(1, Phase::Plan)]);
        for bad in [
            "",
            "Has.Upper",
            "has space",
            &"x".repeat(MAX_STEP_KEY_LEN + 1),
        ] {
            assert!(matches!(
                state.apply(T0, &intent(bad)),
                Err(TransitionError::InvalidStepKey { .. })
            ));
        }
        assert!(matches!(
            state.apply(T0, &done("plan.x")),
            Err(TransitionError::WrongStepState {
                actual: "absent",
                ..
            })
        ));
        // Intent may repeat (a takeover announces the step again), a failed
        // step may be retried, and a done step is final.
        apply_all(
            &mut state,
            &[
                intent("plan.x"),
                intent("plan.x"),
                step_failed("plan.x"),
                intent("plan.x"),
                done("plan.x"),
            ],
        );
        assert!(matches!(
            state.apply(T0, &intent("plan.x")),
            Err(TransitionError::WrongStepState { actual: "done", .. })
        ));
        assert!(matches!(
            state.apply(T0, &done("plan.x")),
            Err(TransitionError::WrongStepState { actual: "done", .. })
        ));
    }

    #[test]
    fn failures_of_a_step_are_counted_until_it_succeeds() {
        let mut state = created();
        apply_all(
            &mut state,
            &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
        );
        let intent = Event::StepIntent {
            iter: 1,
            key: "plan.tree".into(),
            detail: Value::Null,
        };
        let step_failed = Event::StepFailed {
            iter: 1,
            key: "plan.tree".into(),
            error: "the remote cannot be reached".into(),
        };
        let failures = |state: &CampaignState| {
            state
                .current()
                .and_then(|iteration| iteration.step_failures.get("plan.tree").copied())
        };
        assert_eq!(failures(&state), None);
        apply_all(&mut state, &[intent.clone(), step_failed.clone()]);
        assert_eq!(failures(&state), Some(1));
        apply_all(&mut state, &[intent.clone(), step_failed]);
        assert_eq!(failures(&state), Some(2));
        apply_all(
            &mut state,
            &[
                intent,
                Event::StepDone {
                    iter: 1,
                    key: "plan.tree".into(),
                    result: Value::Null,
                },
            ],
        );
        assert_eq!(failures(&state), None);
    }

    #[test]
    fn a_change_that_came_second_is_no_failure_and_any_other_closed_one_is() {
        // Two iterations up to their feedback. The first may be merged, and
        // the second is closed for a reason that may be `outrun`.
        let closed_after = |merged: bool, result: Value| {
            let mut state = created();
            state.apply(T0, &Event::LanesSet { lanes: 2 }).unwrap();
            for iter in [1, 2] {
                apply_all(
                    &mut state,
                    &[Event::IterationStarted { iter }, started(iter, Phase::Plan)],
                );
                apply_all(
                    &mut state,
                    &[
                        Event::StepIntent {
                            iter,
                            key: PLAN_ACCEPT_STEP.into(),
                            detail: Value::Null,
                        },
                        Event::StepDone {
                            iter,
                            key: PLAN_ACCEPT_STEP.into(),
                            result: json!({
                                "item": format!("item-{iter}"),
                                "kind": "feature",
                                "title": format!("Work {iter}"),
                            }),
                        },
                        passed(iter, Phase::Plan),
                    ],
                );
                for phase in [Phase::Build, Phase::Experiment] {
                    apply_all(&mut state, &[started(iter, phase), passed(iter, phase)]);
                }
            }
            let taken = state.taken_beside(2);
            assert_eq!(taken[0].title.as_deref(), Some("Work 1"));
            let end = |disposition, outcome, iter| {
                [
                    Event::ChangeDisposed { iter, disposition },
                    passed(iter, Phase::Feedback),
                    Event::IterationFinished { iter, outcome },
                ]
            };
            if merged {
                apply_all(&mut state, &[started(1, Phase::Feedback)]);
                let merged = end(Disposition::Merged, IterationOutcome::Merged, 1);
                apply_all(&mut state, &merged);
            }
            apply_all(
                &mut state,
                &[
                    started(2, Phase::Feedback),
                    Event::StepIntent {
                        iter: 2,
                        key: CLOSE_STEP.into(),
                        detail: Value::Null,
                    },
                    Event::StepDone {
                        iter: 2,
                        key: CLOSE_STEP.into(),
                        result,
                    },
                ],
            );
            let closed = end(Disposition::Closed, IterationOutcome::Rejected, 2);
            apply_all(&mut state, &closed);
            assert_eq!(state.totals.rejected, 1);
            assert_eq!(
                state.breaker.backoff_due,
                state.breaker.consecutive_failures > 0
            );
            (
                state.breaker.consecutive_failures,
                state.work.failures_of("item-2"),
            )
        };
        assert_eq!(closed_after(true, json!({"outrun": true})), (0, 0));
        // Somebody outside the campaign got ahead of it.
        assert_eq!(closed_after(false, json!({"outrun": true})), (1, 1));
        // Turned down for what it is.
        assert_eq!(closed_after(true, json!({"reason": "no"})), (1, 1));
    }

    #[test]
    fn disposition_is_recorded_once_and_only_during_feedback() {
        let mut state = created();
        apply_all(
            &mut state,
            &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
        );
        let dispose = Event::ChangeDisposed {
            iter: 1,
            disposition: Disposition::Merged,
        };
        assert!(matches!(
            state.apply(T0, &dispose),
            Err(TransitionError::WrongPhaseState {
                phase: Phase::Feedback,
                ..
            })
        ));
        apply_all(
            &mut state,
            &[
                failed(1, Phase::Plan),
                Event::PhaseSkipped {
                    iter: 1,
                    phase: Phase::Build,
                    reason: "plan failed".into(),
                },
                Event::PhaseSkipped {
                    iter: 1,
                    phase: Phase::Experiment,
                    reason: "plan failed".into(),
                },
                started(1, Phase::Feedback),
                dispose.clone(),
            ],
        );
        assert_eq!(
            state.apply(T0, &dispose),
            Err(TransitionError::AlreadyDisposed { iter: 1 })
        );
    }

    #[test]
    fn outcome_is_derived_from_the_record() {
        let mut state = created();
        apply_all(
            &mut state,
            &[
                Event::IterationStarted { iter: 1 },
                started(1, Phase::Plan),
                passed(1, Phase::Plan),
                started(1, Phase::Build),
                passed(1, Phase::Build),
                started(1, Phase::Experiment),
            ],
        );
        let outcome = |state: &CampaignState| state.current().unwrap().derive_outcome();
        assert_eq!(outcome(&state), IterationOutcome::Abandoned);
        apply_all(&mut state, &[failed(1, Phase::Experiment)]);
        assert_eq!(outcome(&state), IterationOutcome::Rejected);
        apply_all(&mut state, &[started(1, Phase::Feedback)]);
        for (disposition, expected) in [
            (Disposition::Merged, IterationOutcome::Merged),
            (Disposition::Closed, IterationOutcome::Rejected),
            (Disposition::Escalated, IterationOutcome::Escalated),
            (Disposition::Reverted, IterationOutcome::Reverted),
            (Disposition::Broken, IterationOutcome::Broken),
        ] {
            let mut state = state.clone();
            apply_all(
                &mut state,
                &[Event::ChangeDisposed {
                    iter: 1,
                    disposition,
                }],
            );
            assert_eq!(outcome(&state), expected);
        }
    }

    #[test]
    fn the_breaker_counts_failures_and_resets_on_merge() {
        let mut state = created();
        apply_all(&mut state, &full_iteration(1, Disposition::Closed));
        apply_all(&mut state, &full_iteration(2, Disposition::Escalated));
        assert_eq!(
            state.breaker.consecutive_failures, 1,
            "escalation is neutral"
        );
        apply_all(&mut state, &full_iteration(3, Disposition::Closed));
        assert_eq!(state.breaker.consecutive_failures, 2);
        apply_all(&mut state, &full_iteration(4, Disposition::Merged));
        assert_eq!(state.breaker, Breaker::default());
    }

    #[test]
    fn a_merge_that_was_undone_counts_as_a_failure() {
        let mut state = created();
        apply_all(&mut state, &full_iteration(1, Disposition::Reverted));
        assert_eq!(state.breaker.consecutive_failures, 1);
        assert!(state.breaker.backoff_due);
        assert_eq!(state.totals.reverted, 1);
        assert_eq!(state.totals.merged, 0);
        // The base branch is as it was before: nothing is left to look after.
        assert_eq!(state.broken_base, None);
    }

    #[test]
    fn a_merge_that_could_not_be_undone_is_remembered_until_an_operator_resumes() {
        let mut state = created();
        apply_all(&mut state, &full_iteration(1, Disposition::Broken));
        assert_eq!(state.totals.broken, 1);
        assert_eq!(state.breaker.consecutive_failures, 1);
        assert_eq!(state.broken_base, Some(1));

        // A pause and its end: the operator has looked.
        apply_all(
            &mut state,
            &[
                Event::CampaignPaused {
                    reason: "the base branch is broken".into(),
                },
                Event::CampaignResumed {},
            ],
        );
        assert_eq!(state.broken_base, None);
        assert_eq!(state.status, CampaignStatus::Active);

        // The same after a halt, whoever halted.
        apply_all(&mut state, &full_iteration(2, Disposition::Broken));
        assert_eq!(state.broken_base, Some(2));
        apply_all(
            &mut state,
            &[
                Event::CampaignHalted {
                    reason: HaltReason::Operator {
                        note: "enough".into(),
                    },
                },
                Event::CampaignResumed {},
            ],
        );
        assert_eq!(state.broken_base, None);
    }

    #[test]
    fn resuming_a_breaker_halt_starts_probation() {
        let mut state = created();
        apply_all(&mut state, &full_iteration(1, Disposition::Closed));
        apply_all(
            &mut state,
            &[
                Event::CampaignHalted {
                    reason: HaltReason::Breaker {
                        consecutive_failures: 1,
                    },
                },
                Event::CampaignResumed {},
            ],
        );
        assert_eq!(
            state.breaker,
            Breaker {
                consecutive_failures: 0,
                probation: true,
                backoff_due: false,
            }
        );
        apply_all(&mut state, &full_iteration(2, Disposition::Merged));
        assert!(!state.breaker.probation);

        // An operator halt does not touch the breaker.
        apply_all(&mut state, &full_iteration(3, Disposition::Closed));
        apply_all(
            &mut state,
            &[
                Event::CampaignHalted {
                    reason: HaltReason::Operator {
                        note: String::new(),
                    },
                },
                Event::CampaignResumed {},
            ],
        );
        assert_eq!(
            state.breaker,
            Breaker {
                consecutive_failures: 1,
                probation: false,
                backoff_due: false,
            }
        );
    }

    #[test]
    fn a_wait_that_goes_on_for_the_same_thing_keeps_its_beginning() {
        let later = |seconds: u64| {
            T0.checked_add(std::time::Duration::from_secs(seconds))
                .unwrap()
        };
        let wait = |until: Option<Timestamp>, reason: &str| Event::WaitSet {
            until,
            reason: reason.into(),
            iter: None,
        };
        let mut state = created();
        state.apply(later(10), &wait(None, "human_review")).unwrap();
        // The forge takes no requests for a while: the same wait, with a
        // time for the next look, and then without one again.
        state
            .apply(later(20), &wait(Some(later(60)), "human_review"))
            .unwrap();
        state.apply(later(70), &wait(None, "human_review")).unwrap();
        let waiting = state.wait.clone().unwrap();
        assert_eq!((waiting.since, waiting.until), (later(10), None));

        // Waiting for something else is another wait.
        state.apply(later(80), &wait(None, "checks")).unwrap();
        assert_eq!(state.wait.as_ref().unwrap().since, later(80));
        // So is waiting for the same thing after the wait was over.
        state
            .apply(
                later(90),
                &Event::WaitCleared {
                    iter: None,
                    change: None,
                },
            )
            .unwrap();
        state.apply(later(95), &wait(None, "checks")).unwrap();
        assert_eq!(state.wait.as_ref().unwrap().since, later(95));
    }

    #[test]
    fn a_failed_iteration_asks_for_a_pause_until_one_is_taken() {
        let mut state = created();
        apply_all(&mut state, &full_iteration(1, Disposition::Merged));
        assert!(!state.breaker.backoff_due);

        apply_all(&mut state, &full_iteration(2, Disposition::Closed));
        assert!(state.breaker.backoff_due);
        // A wait for some other reason does not count as the pause.
        apply_all(
            &mut state,
            &[
                Event::WaitSet {
                    until: None,
                    reason: "rate_limit".into(),
                    iter: None,
                },
                Event::WaitCleared {
                    iter: None,
                    change: None,
                },
            ],
        );
        assert!(state.breaker.backoff_due);
        apply_all(
            &mut state,
            &[Event::WaitSet {
                until: Some(T0),
                reason: WAIT_BACKOFF.into(),
                iter: None,
            }],
        );
        assert!(!state.breaker.backoff_due);
        apply_all(
            &mut state,
            &[Event::WaitCleared {
                iter: None,
                change: None,
            }],
        );

        // Starting the next iteration settles it too, and an escalation
        // neither asks for a pause nor cancels one.
        apply_all(&mut state, &full_iteration(3, Disposition::Closed));
        assert!(state.breaker.backoff_due);
        apply_all(&mut state, &[Event::IterationStarted { iter: 4 }]);
        assert!(!state.breaker.backoff_due);
    }

    fn charge(iter: Option<u64>, phase: Option<Phase>, cost_micros: u64) -> Event {
        Event::BudgetCharged {
            iter,
            phase,
            usage: Usage {
                cost_micros,
                ..Usage::ZERO
            },
            estimated: false,
            source: "test".into(),
        }
    }

    #[test]
    fn charges_add_up_in_every_scope_they_belong_to() {
        let mut state = created();
        apply_all(&mut state, &[charge(None, None, 1)]);
        apply_all(
            &mut state,
            &[
                Event::IterationStarted { iter: 1 },
                started(1, Phase::Plan),
                charge(Some(1), Some(Phase::Plan), 10),
                charge(Some(1), None, 100),
                passed(1, Phase::Plan),
                started(1, Phase::Build),
                charge(Some(1), Some(Phase::Build), 1000),
            ],
        );
        let cost = |scope| state.usage(scope, Some(1), T0).cost_micros;
        assert_eq!(cost(Scope::Total), 1111);
        assert_eq!(cost(Scope::Daily), 1111);
        assert_eq!(cost(Scope::Iteration), 1110);
        assert_eq!(cost(Scope::Phase(Phase::Plan)), 10);
        assert_eq!(cost(Scope::Phase(Phase::Build)), 1000);
        assert_eq!(cost(Scope::Phase(Phase::Experiment)), 0);
        // The start of the iteration was counted without a charge record.
        assert_eq!(state.usage(Scope::Total, None, T0).iterations, 1);
        assert_eq!(state.usage(Scope::Daily, None, T0).iterations, 1);
    }

    #[test]
    fn a_new_iteration_starts_with_nothing_spent() {
        let mut state = created();
        let mut events = full_iteration(1, Disposition::Merged);
        events.insert(2, charge(Some(1), Some(Phase::Plan), 500));
        apply_all(&mut state, &events);
        assert_eq!(state.usage(Scope::Iteration, Some(1), T0), Usage::ZERO);
        apply_all(&mut state, &[Event::IterationStarted { iter: 2 }]);
        assert_eq!(state.usage(Scope::Iteration, Some(1), T0), Usage::ZERO);
        assert_eq!(
            state.usage(Scope::Phase(Phase::Plan), Some(1), T0),
            Usage::ZERO
        );
        let total = state.usage(Scope::Total, None, T0);
        assert_eq!((total.cost_micros, total.iterations), (500, 2));
    }

    #[test]
    fn charges_that_do_not_fit_the_state_are_refused() {
        let mut state = created();
        apply_all(
            &mut state,
            &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
        );
        let before = state.clone();

        let counts_iterations = Event::BudgetCharged {
            iter: None,
            phase: None,
            usage: Usage {
                iterations: 1,
                ..Usage::ZERO
            },
            estimated: false,
            source: "test".into(),
        };
        assert!(matches!(
            state.apply(T0, &counts_iterations),
            Err(TransitionError::InvalidCharge { .. })
        ));
        assert!(matches!(
            state.apply(T0, &charge(None, Some(Phase::Plan), 1)),
            Err(TransitionError::InvalidCharge { .. })
        ));
        assert!(matches!(
            state.apply(T0, &charge(Some(2), None, 1)),
            Err(TransitionError::NotTheOpenIteration { .. })
        ));
        // Build has not started, so nothing can have been spent in it.
        assert!(matches!(
            state.apply(T0, &charge(Some(1), Some(Phase::Build), 1)),
            Err(TransitionError::WrongPhaseState { .. })
        ));
        assert_eq!(state, before);
    }

    #[test]
    fn spending_can_be_recorded_whatever_the_campaign_status() {
        let mut state = created();
        apply_all(
            &mut state,
            &[
                Event::IterationStarted { iter: 1 },
                started(1, Phase::Plan),
                Event::CampaignPaused {
                    reason: "operator".into(),
                },
                charge(Some(1), Some(Phase::Plan), 5),
                Event::CampaignResumed {},
                Event::CampaignHalted {
                    reason: HaltReason::Operator {
                        note: String::new(),
                    },
                },
                charge(Some(1), Some(Phase::Plan), 5),
            ],
        );
        assert_eq!(state.usage(Scope::Iteration, Some(1), T0).cost_micros, 10);
        assert_eq!(
            CampaignState::new().apply(T0, &charge(None, None, 1)),
            Err(TransitionError::NotCreated)
        );
    }

    #[test]
    fn the_current_phase_is_the_first_unsettled_one() {
        let mut state = created();
        apply_all(&mut state, &[Event::IterationStarted { iter: 1 }]);
        let current = |state: &CampaignState| state.current().unwrap().current_phase();
        assert_eq!(current(&state), Some(Phase::Plan));
        apply_all(&mut state, &[started(1, Phase::Plan)]);
        assert_eq!(current(&state), Some(Phase::Plan));
        apply_all(&mut state, &[failed(1, Phase::Plan)]);
        assert_eq!(current(&state), Some(Phase::Build));
        for phase in [Phase::Build, Phase::Experiment] {
            apply_all(
                &mut state,
                &[Event::PhaseSkipped {
                    iter: 1,
                    phase,
                    reason: "plan failed".into(),
                }],
            );
        }
        assert_eq!(current(&state), Some(Phase::Feedback));
        apply_all(
            &mut state,
            &[started(1, Phase::Feedback), passed(1, Phase::Feedback)],
        );
        assert_eq!(current(&state), None);
    }

    #[test]
    fn waits_are_set_replaced_and_cleared() {
        let mut state = created();
        assert_eq!(
            state.apply(
                T0,
                &Event::WaitCleared {
                    iter: None,
                    change: None
                }
            ),
            Err(TransitionError::NoWait)
        );
        let later = Timestamp::from_micros(60_000_000).unwrap();
        apply_all(
            &mut state,
            &[
                Event::WaitSet {
                    until: None,
                    reason: "ci".into(),
                    iter: None,
                },
                Event::WaitSet {
                    until: Some(later),
                    reason: "rate_limit".into(),
                    iter: None,
                },
            ],
        );
        assert_eq!(
            state.wait,
            Some(Wait {
                until: Some(later),
                reason: "rate_limit".into(),
                since: T0,
            })
        );
        apply_all(
            &mut state,
            &[Event::WaitCleared {
                iter: None,
                change: None,
            }],
        );
        assert_eq!(state.wait, None);
    }

    #[test]
    fn the_state_serializes_for_status_output() {
        let mut state = created();
        apply_all(
            &mut state,
            &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
        );
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["status"]["state"], "active");
        assert_eq!(json["open"]["1"]["phases"][0]["state"], "running");
        assert_eq!(json["open"]["1"]["phases"][1]["state"], "pending");
        assert_eq!(json["next_iter"], 2);
        // A campaign at rest between iterations has no list at all, and
        // what it wrote reads back as the same state.
        assert!(
            serde_json::to_value(created())
                .unwrap()
                .get("open")
                .is_none()
        );
        let back: CampaignState = serde_json::from_value(json).unwrap();
        assert_eq!(back, state);
    }

    #[test]
    fn a_suspension_keeps_the_attempt_and_a_death_adds_one() {
        let mut state = created();
        apply_all(
            &mut state,
            &[Event::IterationStarted { iter: 1 }, started(1, Phase::Plan)],
        );
        let suspend = Event::PhaseSuspended {
            iter: 1,
            phase: Phase::Plan,
            reason: "waiting for the limit".into(),
        };
        let resume = |attempt| Event::PhaseResumed {
            iter: 1,
            phase: Phase::Plan,
            attempt,
            cause: "c".into(),
        };
        let attempt_of = |state: &CampaignState| match state.current().unwrap().phase(Phase::Plan) {
            PhaseState::Running {
                attempt, suspended, ..
            } => (*attempt, suspended.clone()),
            other => panic!("not running: {other:?}"),
        };

        apply_all(&mut state, std::slice::from_ref(&suspend));
        assert_eq!(
            attempt_of(&state),
            (1, Some("waiting for the limit".to_owned()))
        );
        // Suspended twice in a row says nothing new and is refused.
        assert!(matches!(
            state.apply(T0, &suspend),
            Err(TransitionError::WrongPhaseState { .. })
        ));
        // After a suspension the attempt number stays; one more is refused.
        assert_eq!(
            state.apply(T0, &resume(2)),
            Err(TransitionError::WrongAttempt {
                phase: Phase::Plan,
                expected: 1,
                given: 2
            })
        );
        apply_all(&mut state, &[resume(1)]);
        assert_eq!(attempt_of(&state), (1, None));
        // Found open without a suspension: that is a new attempt.
        assert_eq!(
            state.apply(T0, &resume(1)),
            Err(TransitionError::WrongAttempt {
                phase: Phase::Plan,
                expected: 2,
                given: 1
            })
        );
        apply_all(&mut state, &[resume(2), suspend.clone()]);
        // A suspended phase can still be closed, and steps of it recorded.
        apply_all(&mut state, &[failed(1, Phase::Plan)]);
        assert!(matches!(
            state.current().unwrap().phase(Phase::Plan),
            PhaseState::Finished { attempts: 2, .. }
        ));
        // Only a running phase can be suspended.
        assert!(matches!(
            state.apply(T0, &suspend),
            Err(TransitionError::WrongPhaseState { .. })
        ));
        assert!(matches!(
            state.apply(
                T0,
                &Event::PhaseSuspended {
                    iter: 1,
                    phase: Phase::Build,
                    reason: "r".into()
                }
            ),
            Err(TransitionError::WrongPhaseState { .. })
        ));
    }

    #[test]
    fn a_campaign_is_attached_between_iterations_only() {
        let attach = |repo: &str| Event::CampaignAttached {
            repo: repo.into(),
            base: "main".into(),
        };
        let mut state = CampaignState::new();
        assert_eq!(
            state.apply(T0, &attach("/srv/a.git")),
            Err(TransitionError::NotCreated)
        );

        let mut state = created();
        assert_eq!(state.campaign.as_ref().unwrap().source, None);
        apply_all(&mut state, &[attach("/srv/a.git")]);
        // Attaching again moves the campaign, for a repository that moved.
        apply_all(&mut state, &[attach("/srv/b.git")]);
        assert_eq!(
            state.campaign.as_ref().unwrap().source,
            Some(Source {
                repo: "/srv/b.git".into(),
                base: "main".into()
            })
        );
        // Paused campaigns can be attached too: that is when one would.
        apply_all(
            &mut state,
            &[
                Event::CampaignPaused { reason: "x".into() },
                attach("/srv/c.git"),
                Event::CampaignResumed {},
            ],
        );

        apply_all(&mut state, &[Event::IterationStarted { iter: 1 }]);
        assert_eq!(
            state.apply(T0, &attach("/srv/d.git")),
            Err(TransitionError::IterationOpen { open: 1 })
        );
        assert_eq!(
            state
                .campaign
                .as_ref()
                .unwrap()
                .source
                .as_ref()
                .unwrap()
                .repo,
            "/srv/c.git"
        );
    }
}
