//! Everything that can be written to the ledger.
//!
//! An [`Event`] is a fact that already happened. The ledger stores it as a
//! `(kind, data)` pair; [`Event::to_parts`] and [`Event::from_parts`] convert
//! between the two forms. Kind strings and field names are part of the on-disk
//! format: add new kinds and new optional fields, never rename existing ones.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::budget::Usage;
use crate::phase::Phase;
use crate::time::Timestamp;

/// The `reason` of a wait that spaces out iterations after a failure.
///
/// The state recognizes it: recording this wait is what marks the pause
/// after a failed iteration as taken.
pub const WAIT_BACKOFF: &str = "backoff";

/// The `reason` of a wait for the daily budget window to free up.
pub const WAIT_DAILY_BUDGET: &str = "budget.daily";

/// The `reason` of a wait for an agent's usage limit to reset.
pub const WAIT_RATE_LIMIT: &str = "rate_limit";

/// The `reason` of a wait for a person to decide about the change of the
/// previous iteration. It has no deadline: the engine asks the forge.
pub const WAIT_REVIEW: &str = "human_review";

/// The `reason` of a wait for a person to decide about the change that
/// undoes the merge of the previous iteration: the engine found the base
/// branch failing the gates after that merge, proposed the undoing, and
/// may not or cannot merge it. Like [`WAIT_REVIEW`], it has no deadline.
pub const WAIT_REVERT: &str = "revert_review";

/// The `reason` of a wait for a person to let the campaign go on: somebody
/// asked through the forge that it rest (at GitHub, with the stop label on
/// its control issue), and the wait lasts until that is taken back. The
/// engine starts nothing meanwhile, in the middle of an iteration or
/// between two.
pub const WAIT_STOP: &str = "stop_signal";

/// Whether a wait with this `reason` is for a person: for a decision about
/// a change, or for the word that the campaign may go on. No clock ends
/// such a wait: the engine asks the forge.
#[must_use]
pub fn waits_for_a_person(reason: &str) -> bool {
    reason == WAIT_REVIEW || reason == WAIT_REVERT || reason == WAIT_STOP
}

/// The `reason` of a wait for the forge's own checks (continuous
/// integration) to finish on a change that is about to be merged.
pub const WAIT_CHECKS: &str = "checks";

/// The `reason` of a wait that spaces out the retries of a step that failed
/// for a reason outside the work, such as a remote that cannot be reached.
pub const WAIT_ERROR: &str = "error";

/// A fact recorded in the ledger.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data")]
pub enum Event {
    /// The campaign exists. Always the first event.
    #[serde(rename = "campaign.created")]
    CampaignCreated {
        /// Campaign name, also the default state directory name.
        name: String,
        /// The one-sentence task the campaign works towards.
        mission: String,
    },
    /// The campaign was pointed at the repository it works on.
    ///
    /// This is what the engine needs before it can read anything else: the
    /// configuration itself lives in that repository, on that branch.
    #[serde(rename = "campaign.attached")]
    CampaignAttached {
        /// Where the repository is: a URL or an absolute path.
        repo: String,
        /// The branch the work is merged into.
        base: String,
    },
    /// An operator asked the campaign to start no new work.
    #[serde(rename = "campaign.paused")]
    CampaignPaused {
        /// Free-form reason, shown by `status`.
        reason: String,
    },
    /// A pause or halt was lifted.
    #[serde(rename = "campaign.resumed")]
    CampaignResumed {},
    /// The engine stopped the campaign; only a human can resume it.
    #[serde(rename = "campaign.halted")]
    CampaignHalted {
        /// Why the campaign halted.
        reason: HaltReason,
    },
    /// An iteration began.
    #[serde(rename = "iteration.started")]
    IterationStarted {
        /// Iteration number, starting at 1 and increasing by 1.
        iter: u64,
    },
    /// A phase began. This is the "start record" of the phase.
    #[serde(rename = "phase.started")]
    PhaseStarted {
        /// Iteration the phase belongs to.
        iter: u64,
        /// The phase.
        phase: Phase,
        /// Always 1; later attempts are recorded as [`Event::PhaseResumed`].
        attempt: u32,
    },
    /// A phase that had a start record but no finish record was taken over.
    #[serde(rename = "phase.resumed")]
    PhaseResumed {
        /// Iteration the phase belongs to.
        iter: u64,
        /// The phase.
        phase: Phase,
        /// The new attempt number: previous attempt plus one.
        attempt: u32,
        /// Why the previous attempt is considered dead.
        cause: String,
    },
    /// The engine let go of a running phase on purpose: to wait, because it
    /// was asked to stop, or because something outside the work failed.
    ///
    /// The phase stays open. Taking it up again is not a new attempt, since
    /// nothing died: attempts count the times a phase was found open without
    /// this record.
    #[serde(rename = "phase.suspended")]
    PhaseSuspended {
        /// Iteration the phase belongs to.
        iter: u64,
        /// The phase.
        phase: Phase,
        /// Why the engine stopped working on it.
        reason: String,
    },
    /// A phase ended. This is the "finish record" of the phase.
    #[serde(rename = "phase.finished")]
    PhaseFinished {
        /// Iteration the phase belongs to.
        iter: u64,
        /// The phase.
        phase: Phase,
        /// How it ended.
        outcome: PhaseOutcome,
    },
    /// A work phase was skipped because an earlier phase did not pass.
    #[serde(rename = "phase.skipped")]
    PhaseSkipped {
        /// Iteration the phase belongs to.
        iter: u64,
        /// The phase.
        phase: Phase,
        /// Why it was skipped.
        reason: String,
    },
    /// The engine is about to perform a side effect.
    #[serde(rename = "step.intent")]
    StepIntent {
        /// Iteration the step belongs to.
        iter: u64,
        /// Deterministic step key, unique within the iteration.
        key: String,
        /// Parameters of the step, for humans and for recovery.
        #[serde(default)]
        detail: Value,
    },
    /// A side effect is confirmed to be in place.
    #[serde(rename = "step.done")]
    StepDone {
        /// Iteration the step belongs to.
        iter: u64,
        /// The step key.
        key: String,
        /// What the step produced, such as a change id.
        #[serde(default)]
        result: Value,
    },
    /// A side effect could not be performed.
    #[serde(rename = "step.failed")]
    StepFailed {
        /// Iteration the step belongs to.
        iter: u64,
        /// The step key.
        key: String,
        /// What went wrong.
        error: String,
    },
    /// The fate of the iteration's change was decided during feedback.
    #[serde(rename = "change.disposed")]
    ChangeDisposed {
        /// Iteration the change belongs to.
        iter: u64,
        /// What happened to the change.
        disposition: Disposition,
    },
    /// An iteration ended.
    #[serde(rename = "iteration.finished")]
    IterationFinished {
        /// Iteration number.
        iter: u64,
        /// How it ended.
        outcome: IterationOutcome,
    },
    /// The campaign is waiting for a deadline or an external condition.
    #[serde(rename = "wait.set")]
    WaitSet {
        /// When the wait ends by itself; `None` waits for a condition.
        until: Option<Timestamp>,
        /// What the campaign is waiting for, such as `rate_limit`.
        reason: String,
        /// The iteration that waits, when it is one of them and not the
        /// whole campaign. The iteration is open, or it has ended and a
        /// person still has to decide about its change.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iter: Option<u64>,
    },
    /// The wait is over.
    #[serde(rename = "wait.cleared")]
    WaitCleared {
        /// The iteration that waited, when it was one of them and not the
        /// whole campaign.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iter: Option<u64>,
        /// What a person made of the change that the iteration had left to
        /// them: merged, closed, or, after a merge the engine wanted
        /// undone, reverted. Absent when the wait was for something
        /// else, and in journals from before this was written down.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        change: Option<Disposition>,
    },
    /// The campaign works on this many iterations at a time from now on.
    ///
    /// The number comes from the configuration. It is on record so that a
    /// campaign in which everything waits can be told from one with a free
    /// lane without reading the configuration. A campaign that never had
    /// more than one lane has no such record.
    #[serde(rename = "lanes.set")]
    LanesSet {
        /// How many. At least 1.
        lanes: u32,
    },
    /// Resources were spent.
    ///
    /// Recorded after the step that spent them, because only then is the
    /// amount known. Legal in any campaign status: spending that happened
    /// must always be recordable.
    #[serde(rename = "budget.charged")]
    BudgetCharged {
        /// The open iteration the spending belongs to. `None` for spending
        /// outside any iteration.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iter: Option<u64>,
        /// The running phase the spending belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<Phase>,
        /// What was spent. Its `iterations` field must be zero; the state
        /// counts iterations from their start records.
        usage: Usage,
        /// True when the amount is an estimate, for an executor that does
        /// not report what it used.
        #[serde(default, skip_serializing_if = "is_false")]
        estimated: bool,
        /// What spent it, such as a step key or a gate name.
        source: String,
    },
    /// A torn tail was cut off the journal when it was opened.
    #[serde(rename = "ledger.repaired")]
    LedgerRepaired {
        /// Number of bytes removed from the end of the last segment.
        dropped_bytes: u64,
    },
    /// An operator accepted a journal that no longer contains a record that
    /// had been acknowledged: the journal lost its end or was replaced.
    ///
    /// From here on the engine cannot assume that what it remembers is all
    /// it ever did; unfinished steps are re-checked against the outside
    /// world as usual, which is what makes accepting the loss safe.
    #[serde(rename = "ledger.rewound")]
    LedgerRewound {
        /// Sequence number of the acknowledged record that is missing.
        known_seq: u64,
        /// Hash of that record, in hexadecimal.
        known_hash: String,
        /// Sequence number the journal ended at when the loss was accepted.
        head_seq: u64,
    },
    /// The journal up to here was brought back from its mirror, the copy
    /// the engine keeps on a branch at the remote.
    ///
    /// Nothing else a state directory holds comes back with it. From here
    /// on the engine works where none of the working trees, local branches
    /// and output files exist that the records before this one speak of.
    #[serde(rename = "ledger.restored")]
    LedgerRestored {
        /// The branch the journal was read from.
        branch: String,
        /// The commit of that branch, in hexadecimal.
        commit: String,
        /// Sequence number the journal ended at in that commit.
        head_seq: u64,
    },
    /// An operator let a backlog item be planned again that had been set
    /// aside because the iterations that worked on it kept failing.
    ///
    /// The count of those failures starts again at nothing. Legal at any
    /// time, also for an item that was never set aside.
    #[serde(rename = "item.released")]
    ItemReleased {
        /// The identifier of the backlog item.
        item: String,
    },
    /// The campaign merges changes and gets nowhere: none of the merged
    /// iterations since it last made progress moved a metric it ratchets.
    ///
    /// Recorded once, and again only after there was progress in between.
    /// The campaign goes on; a person is told.
    #[serde(rename = "campaign.stalled")]
    CampaignStalled {
        /// How many merged iterations in a row that is.
        merged: u32,
    },
}

/// For `skip_serializing_if`, which passes a reference.
const fn is_false(value: &bool) -> bool {
    !*value
}

/// How a phase ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PhaseOutcome {
    /// The phase met its exit conditions.
    Passed,
    /// The phase did not meet its exit conditions.
    Failed {
        /// Machine-readable category.
        reason: FailureKind,
        /// Human-readable detail.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
    },
}

impl PhaseOutcome {
    /// Whether the phase passed.
    #[must_use]
    pub const fn passed(&self) -> bool {
        matches!(self, Self::Passed)
    }
}

/// Why a phase failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FailureKind {
    /// A time, token, cost or run-count budget ran out.
    BudgetExhausted,
    /// Attempts stopped changing anything, repeated one failure, or oscillated.
    NoProgress,
    /// A required gate failed.
    GateFailed,
    /// A ratcheted metric got worse than the baseline allows.
    Regression,
    /// The plan's acceptance criteria were not met.
    AcceptanceUnmet,
    /// The agent's output files were missing or did not validate.
    InvalidOutput,
    /// The phase was taken over too many times without finishing.
    ResumeLimit,
    /// The executor could not run the agent.
    ExecutorError,
    /// The merge policy rejected the change.
    PolicyRejected,
    /// The change holds something shaped like a credential. It was not
    /// pushed.
    SecretFound,
    /// The change holds a kind of file that is not pushed: a program in a
    /// form a machine runs, a large file that is not text, or a symbolic
    /// link that points out of the repository. It was not pushed.
    FileRefused,
    /// An unexpected error inside the engine.
    Internal,
}

/// Why the engine halted the campaign.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HaltReason {
    /// Too many iterations in a row ended without a merge.
    Breaker {
        /// The failure streak that tripped the breaker.
        consecutive_failures: u32,
    },
    /// An operator stopped the campaign.
    Operator {
        /// The operator's note.
        note: String,
    },
    /// The engine met a condition it cannot recover from by itself.
    Fatal {
        /// What happened.
        detail: String,
    },
}

/// What happened to an iteration's change during feedback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Merged into the base branch.
    Merged,
    /// Closed without merging.
    Closed,
    /// Left open for a human to decide.
    Escalated,
    /// Merged, found to leave the base branch failing the gates, and taken
    /// out again by a second merge that undid the first.
    Reverted,
    /// Merged and still in there, on a base branch that fails the gates
    /// with it or that the engine could not look at: the engine could not
    /// finish what follows its merge.
    Broken,
}

/// How an iteration ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IterationOutcome {
    /// The change was merged.
    Merged,
    /// A change existed but was not accepted.
    Rejected,
    /// No acceptable change was produced.
    Abandoned,
    /// The change waits for a human decision.
    Escalated,
    /// The change was merged and the merge was undone, because the base
    /// branch did not pass the gates with it. Counts as a failure.
    Reverted,
    /// The change was merged, the base branch does not pass the gates with
    /// it or could not be looked at, and the engine did not undo the merge.
    /// Counts as a failure, and the campaign pauses until an operator has
    /// looked.
    Broken,
}

impl IterationOutcome {
    /// The lowercase name used in the ledger.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Rejected => "rejected",
            Self::Abandoned => "abandoned",
            Self::Escalated => "escalated",
            Self::Reverted => "reverted",
            Self::Broken => "broken",
        }
    }
}

/// The event does not fit the `(kind, data)` shape, or the pair is not a known event.
#[derive(Debug, thiserror::Error)]
pub enum EventCodecError {
    /// The kind is not known to this version of the engine.
    ///
    /// The ledger was probably written by a newer version. Refusing is safer
    /// than replaying a history this version does not understand.
    #[error("unknown event kind {kind:?}; the ledger may come from a newer version")]
    UnknownKind {
        /// The kind found in the ledger.
        kind: String,
    },
    /// The data does not match the fields of the kind.
    #[error("invalid data for event kind {kind:?}: {source}")]
    InvalidData {
        /// The kind found in the ledger.
        kind: String,
        /// The decoding error.
        #[source]
        source: serde_json::Error,
    },
    /// The event could not be turned into JSON.
    #[error("cannot encode event: {0}")]
    Encode(#[source] serde_json::Error),
}

/// Every kind string, in declaration order.
const KINDS: [&str; 25] = [
    "campaign.created",
    "campaign.paused",
    "campaign.resumed",
    "campaign.halted",
    "iteration.started",
    "phase.started",
    "phase.resumed",
    "phase.finished",
    "phase.skipped",
    "step.intent",
    "step.done",
    "step.failed",
    "change.disposed",
    "iteration.finished",
    "wait.set",
    "wait.cleared",
    "ledger.repaired",
    "ledger.rewound",
    "budget.charged",
    "campaign.attached",
    "phase.suspended",
    "ledger.restored",
    "item.released",
    "lanes.set",
    "campaign.stalled",
];

impl Event {
    /// The kind string stored in the ledger.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::CampaignCreated { .. } => KINDS[0],
            Self::CampaignPaused { .. } => KINDS[1],
            Self::CampaignResumed {} => KINDS[2],
            Self::CampaignHalted { .. } => KINDS[3],
            Self::IterationStarted { .. } => KINDS[4],
            Self::PhaseStarted { .. } => KINDS[5],
            Self::PhaseResumed { .. } => KINDS[6],
            Self::PhaseFinished { .. } => KINDS[7],
            Self::PhaseSkipped { .. } => KINDS[8],
            Self::StepIntent { .. } => KINDS[9],
            Self::StepDone { .. } => KINDS[10],
            Self::StepFailed { .. } => KINDS[11],
            Self::ChangeDisposed { .. } => KINDS[12],
            Self::IterationFinished { .. } => KINDS[13],
            Self::WaitSet { .. } => KINDS[14],
            Self::WaitCleared { .. } => KINDS[15],
            Self::LedgerRepaired { .. } => KINDS[16],
            Self::LedgerRewound { .. } => KINDS[17],
            Self::BudgetCharged { .. } => KINDS[18],
            Self::CampaignAttached { .. } => KINDS[19],
            Self::PhaseSuspended { .. } => KINDS[20],
            Self::LedgerRestored { .. } => KINDS[21],
            Self::ItemReleased { .. } => KINDS[22],
            Self::LanesSet { .. } => KINDS[23],
            Self::CampaignStalled { .. } => KINDS[24],
        }
    }

    /// Splits the event into the `(kind, data)` pair the ledger stores.
    ///
    /// `data` is always a JSON object.
    ///
    /// # Errors
    ///
    /// Returns [`EventCodecError::Encode`] if serialization fails, which the
    /// current event types cannot trigger.
    pub fn to_parts(&self) -> Result<(&'static str, Value), EventCodecError> {
        let encoded = serde_json::to_value(self).map_err(EventCodecError::Encode)?;
        let data = match encoded {
            Value::Object(mut fields) => fields.remove("data"),
            _ => None,
        };
        Ok((
            self.kind(),
            data.unwrap_or_else(|| Value::Object(serde_json::Map::new())),
        ))
    }

    /// The event with every text that holds something shaped like a
    /// credential replaced (see [`scrub_secrets`](crate::scrub_secrets)),
    /// or `None` when it holds none, which is the usual case.
    ///
    /// The journal is read by people, kept in backups and, when the
    /// campaign says so, copied to the remote. What an agent or a tool
    /// printed in a moment of failure must not travel that way.
    ///
    /// # Errors
    ///
    /// Returns an error when the event cannot be put together again
    /// without the text, which no event of this version can trigger. The
    /// caller must not record the event as it was then.
    pub fn scrubbed(&self, known: &[&[u8]]) -> Result<Option<Self>, EventCodecError> {
        let (kind, mut data) = self.to_parts()?;
        if crate::secrets::scrub_secrets(&mut data, known) == 0 {
            return Ok(None);
        }
        Self::from_parts(kind, data).map(Some)
    }

    /// Rebuilds an event from the `(kind, data)` pair stored in the ledger.
    ///
    /// # Errors
    ///
    /// Returns [`EventCodecError::UnknownKind`] for kinds this version does
    /// not know and [`EventCodecError::InvalidData`] when the data does not
    /// match the kind.
    pub fn from_parts(kind: &str, data: Value) -> Result<Self, EventCodecError> {
        if !KINDS.contains(&kind) {
            return Err(EventCodecError::UnknownKind {
                kind: kind.to_owned(),
            });
        }
        let mut fields = serde_json::Map::with_capacity(2);
        fields.insert("kind".to_owned(), Value::String(kind.to_owned()));
        fields.insert("data".to_owned(), data);
        serde_json::from_value(Value::Object(fields)).map_err(|source| {
            EventCodecError::InvalidData {
                kind: kind.to_owned(),
                source,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// One sample of every variant with its exact ledger form.
    ///
    /// These strings are the on-disk format. A failing assertion here means a
    /// change that breaks existing ledgers.
    fn samples() -> Vec<(Event, &'static str, Value)> {
        vec![
            (
                Event::CampaignCreated {
                    name: "demo".into(),
                    mission: "build a thing".into(),
                },
                "campaign.created",
                json!({"name": "demo", "mission": "build a thing"}),
            ),
            (
                Event::CampaignPaused {
                    reason: "maintenance".into(),
                },
                "campaign.paused",
                json!({"reason": "maintenance"}),
            ),
            (Event::CampaignResumed {}, "campaign.resumed", json!({})),
            (
                Event::CampaignHalted {
                    reason: HaltReason::Breaker {
                        consecutive_failures: 3,
                    },
                },
                "campaign.halted",
                json!({"reason": {"kind": "breaker", "consecutive_failures": 3}}),
            ),
            (
                Event::CampaignHalted {
                    reason: HaltReason::Operator {
                        note: "stop".into(),
                    },
                },
                "campaign.halted",
                json!({"reason": {"kind": "operator", "note": "stop"}}),
            ),
            (
                Event::CampaignHalted {
                    reason: HaltReason::Fatal {
                        detail: "disk full".into(),
                    },
                },
                "campaign.halted",
                json!({"reason": {"kind": "fatal", "detail": "disk full"}}),
            ),
            (
                Event::IterationStarted { iter: 7 },
                "iteration.started",
                json!({"iter": 7}),
            ),
            (
                Event::PhaseStarted {
                    iter: 7,
                    phase: Phase::Build,
                    attempt: 1,
                },
                "phase.started",
                json!({"iter": 7, "phase": "build", "attempt": 1}),
            ),
            (
                Event::PhaseResumed {
                    iter: 7,
                    phase: Phase::Build,
                    attempt: 2,
                    cause: "crash".into(),
                },
                "phase.resumed",
                json!({"iter": 7, "phase": "build", "attempt": 2, "cause": "crash"}),
            ),
            (
                Event::PhaseFinished {
                    iter: 7,
                    phase: Phase::Plan,
                    outcome: PhaseOutcome::Passed,
                },
                "phase.finished",
                json!({"iter": 7, "phase": "plan", "outcome": {"status": "passed"}}),
            ),
            (
                Event::PhaseFinished {
                    iter: 7,
                    phase: Phase::Experiment,
                    outcome: PhaseOutcome::Failed {
                        reason: FailureKind::GateFailed,
                        detail: "test".into(),
                    },
                },
                "phase.finished",
                json!({
                    "iter": 7,
                    "phase": "experiment",
                    "outcome": {"status": "failed", "reason": "gate_failed", "detail": "test"}
                }),
            ),
            (
                Event::PhaseFinished {
                    iter: 7,
                    phase: Phase::Build,
                    outcome: PhaseOutcome::Failed {
                        reason: FailureKind::ResumeLimit,
                        detail: String::new(),
                    },
                },
                "phase.finished",
                json!({
                    "iter": 7,
                    "phase": "build",
                    "outcome": {"status": "failed", "reason": "resume_limit"}
                }),
            ),
            (
                Event::PhaseSkipped {
                    iter: 7,
                    phase: Phase::Experiment,
                    reason: "build failed".into(),
                },
                "phase.skipped",
                json!({"iter": 7, "phase": "experiment", "reason": "build failed"}),
            ),
            (
                Event::StepIntent {
                    iter: 7,
                    key: "build.change.open".into(),
                    detail: json!({"head": "treadmill/i000007-x"}),
                },
                "step.intent",
                json!({
                    "iter": 7,
                    "key": "build.change.open",
                    "detail": {"head": "treadmill/i000007-x"}
                }),
            ),
            (
                Event::StepDone {
                    iter: 7,
                    key: "build.change.open".into(),
                    result: json!({"id": 12}),
                },
                "step.done",
                json!({"iter": 7, "key": "build.change.open", "result": {"id": 12}}),
            ),
            (
                Event::StepFailed {
                    iter: 7,
                    key: "build.git.push".into(),
                    error: "rejected".into(),
                },
                "step.failed",
                json!({"iter": 7, "key": "build.git.push", "error": "rejected"}),
            ),
            (
                Event::ChangeDisposed {
                    iter: 7,
                    disposition: Disposition::Merged,
                },
                "change.disposed",
                json!({"iter": 7, "disposition": "merged"}),
            ),
            (
                Event::IterationFinished {
                    iter: 7,
                    outcome: IterationOutcome::Escalated,
                },
                "iteration.finished",
                json!({"iter": 7, "outcome": "escalated"}),
            ),
            (
                Event::WaitSet {
                    until: Some(Timestamp::UNIX_EPOCH),
                    reason: "rate_limit".into(),
                    iter: None,
                },
                "wait.set",
                json!({"until": "1970-01-01T00:00:00.000000Z", "reason": "rate_limit"}),
            ),
            (
                Event::WaitSet {
                    until: None,
                    reason: "human_review".into(),
                    iter: None,
                },
                "wait.set",
                json!({"until": null, "reason": "human_review"}),
            ),
            (
                Event::WaitSet {
                    until: None,
                    reason: "human_review".into(),
                    iter: Some(7),
                },
                "wait.set",
                json!({"until": null, "reason": "human_review", "iter": 7}),
            ),
            (
                Event::WaitCleared {
                    iter: None,
                    change: None,
                },
                "wait.cleared",
                json!({}),
            ),
            (
                Event::WaitCleared {
                    iter: Some(7),
                    change: Some(Disposition::Merged),
                },
                "wait.cleared",
                json!({"iter": 7, "change": "merged"}),
            ),
            (
                Event::WaitCleared {
                    iter: Some(7),
                    change: None,
                },
                "wait.cleared",
                json!({"iter": 7}),
            ),
            (
                Event::LanesSet { lanes: 4 },
                "lanes.set",
                json!({"lanes": 4}),
            ),
            (
                Event::LedgerRepaired { dropped_bytes: 41 },
                "ledger.repaired",
                json!({"dropped_bytes": 41}),
            ),
            (
                Event::LedgerRewound {
                    known_seq: 12,
                    known_hash: "ab".repeat(32),
                    head_seq: 9,
                },
                "ledger.rewound",
                json!({"known_seq": 12, "known_hash": "ab".repeat(32), "head_seq": 9}),
            ),
            (
                Event::LedgerRestored {
                    branch: "treadmill/ledger".into(),
                    commit: "cd".repeat(20),
                    head_seq: 63,
                },
                "ledger.restored",
                json!({
                    "branch": "treadmill/ledger",
                    "commit": "cd".repeat(20),
                    "head_seq": 63,
                }),
            ),
            (
                Event::ItemReleased {
                    item: "0012-advantage".into(),
                },
                "item.released",
                json!({"item": "0012-advantage"}),
            ),
            (
                Event::CampaignStalled { merged: 10 },
                "campaign.stalled",
                json!({"merged": 10}),
            ),
            (
                Event::BudgetCharged {
                    iter: Some(7),
                    phase: Some(Phase::Build),
                    usage: Usage {
                        wall_clock_ms: 61_500,
                        tokens_in: 12_000,
                        tokens_out: 800,
                        cost_micros: 43_200,
                        agent_runs: 1,
                        iterations: 0,
                    },
                    estimated: true,
                    source: "build.agent.2".into(),
                },
                "budget.charged",
                json!({
                    "iter": 7,
                    "phase": "build",
                    "usage": {
                        "wall_clock_ms": 61_500, "tokens_in": 12_000, "tokens_out": 800,
                        "cost_micros": 43_200, "agent_runs": 1, "iterations": 0
                    },
                    "estimated": true,
                    "source": "build.agent.2"
                }),
            ),
            (
                Event::BudgetCharged {
                    iter: None,
                    phase: None,
                    usage: Usage::from_wall_clock(std::time::Duration::from_secs(2)),
                    estimated: false,
                    source: "doctor".into(),
                },
                "budget.charged",
                json!({
                    "usage": {
                        "wall_clock_ms": 2000, "tokens_in": 0, "tokens_out": 0,
                        "cost_micros": 0, "agent_runs": 0, "iterations": 0
                    },
                    "source": "doctor"
                }),
            ),
            (
                Event::CampaignAttached {
                    repo: "/srv/git/demo.git".into(),
                    base: "main".into(),
                },
                "campaign.attached",
                json!({"repo": "/srv/git/demo.git", "base": "main"}),
            ),
            (
                Event::PhaseSuspended {
                    iter: 7,
                    phase: Phase::Build,
                    reason: "waiting for the usage limit to reset".into(),
                },
                "phase.suspended",
                json!({
                    "iter": 7,
                    "phase": "build",
                    "reason": "waiting for the usage limit to reset"
                }),
            ),
        ]
    }

    #[test]
    fn ledger_form_is_stable() {
        for (event, kind, data) in samples() {
            let (actual_kind, actual_data) = event.to_parts().unwrap();
            assert_eq!(actual_kind, kind, "{event:?}");
            assert_eq!(actual_data, data, "{event:?}");
            assert_eq!(Event::from_parts(kind, data).unwrap(), event);
        }
    }

    /// The names of the ways a change and an iteration can end are on disk
    /// as well.
    #[test]
    fn the_words_for_how_things_ended_are_stable() {
        for (disposition, word) in [
            (Disposition::Merged, "merged"),
            (Disposition::Closed, "closed"),
            (Disposition::Escalated, "escalated"),
            (Disposition::Reverted, "reverted"),
            (Disposition::Broken, "broken"),
        ] {
            assert_eq!(serde_json::to_value(disposition).unwrap(), json!(word));
            assert_eq!(
                serde_json::from_value::<Disposition>(json!(word)).unwrap(),
                disposition
            );
        }
        for (outcome, word) in [
            (IterationOutcome::Merged, "merged"),
            (IterationOutcome::Rejected, "rejected"),
            (IterationOutcome::Abandoned, "abandoned"),
            (IterationOutcome::Escalated, "escalated"),
            (IterationOutcome::Reverted, "reverted"),
            (IterationOutcome::Broken, "broken"),
        ] {
            assert_eq!(serde_json::to_value(outcome).unwrap(), json!(word));
            assert_eq!(outcome.as_str(), word);
            assert_eq!(
                serde_json::from_value::<IterationOutcome>(json!(word)).unwrap(),
                outcome
            );
        }
    }

    #[test]
    fn samples_cover_every_kind() {
        let seen: std::collections::BTreeSet<_> =
            samples().into_iter().map(|(_, kind, _)| kind).collect();
        let all: std::collections::BTreeSet<_> = KINDS.into_iter().collect();
        assert_eq!(seen, all);
    }

    #[test]
    fn optional_fields_may_be_absent() {
        let event = Event::from_parts("step.done", json!({"iter": 1, "key": "k"})).unwrap();
        assert_eq!(
            event,
            Event::StepDone {
                iter: 1,
                key: "k".into(),
                result: Value::Null,
            }
        );
    }

    #[test]
    fn a_credential_in_a_record_is_replaced_and_the_record_stays_what_it_was() {
        // Put together here: nothing in this file has the shape of a
        // credential.
        let secret = format!("ghp_{}", "a".repeat(36));
        // No sample holds a credential, so none is touched.
        for (event, _, _) in samples() {
            assert_eq!(event.scrubbed(&[]).unwrap(), None, "{event:?}");
        }

        let event = Event::StepDone {
            iter: 4,
            key: "build.agent.1".to_owned(),
            result: json!({"status": "failed", "reason": format!("rejected: {secret}")}),
        };
        assert_eq!(
            event.scrubbed(&[]).unwrap(),
            Some(Event::StepDone {
                iter: 4,
                key: "build.agent.1".to_owned(),
                result: json!({"status": "failed", "reason": crate::REMOVED_SECRET}),
            })
        );

        // A value the engine was trusted with has no shape to go by.
        let known = "0123456789abcdef-no-shape";
        let event = Event::StepFailed {
            iter: 4,
            key: "feedback.push".to_owned(),
            error: format!("the remote said: {known}"),
        };
        assert_eq!(event.scrubbed(&[]).unwrap(), None);
        assert_eq!(
            event.scrubbed(&[known.as_bytes()]).unwrap(),
            Some(Event::StepFailed {
                iter: 4,
                key: "feedback.push".to_owned(),
                error: crate::REMOVED_SECRET.to_owned(),
            })
        );
    }

    #[test]
    fn unknown_kinds_are_refused() {
        let error = Event::from_parts("future.kind", json!({})).unwrap_err();
        assert!(matches!(error, EventCodecError::UnknownKind { kind } if kind == "future.kind"));
    }

    #[test]
    fn mismatched_data_is_refused() {
        let error = Event::from_parts("iteration.started", json!({"iter": "seven"})).unwrap_err();
        assert!(matches!(error, EventCodecError::InvalidData { .. }));
        let error = Event::from_parts("phase.started", json!({"iter": 1})).unwrap_err();
        assert!(matches!(error, EventCodecError::InvalidData { .. }));
    }
}
