//! The rules of the ledger, checked on every record as it is made.
//!
//! The state machine in `treadmill-core` refuses records that break these
//! rules, so in a sense they are checked twice. That is the point: this
//! checker is written from the list of invariants in the plan
//! (docs/plan/09-testing.md), not from the state machine, and the two have
//! to agree on every record of every simulated run.

use std::collections::BTreeMap;

use treadmill_core::{
    CampaignState, CampaignStatus, Event, FailureKind, IterationOutcome, Phase, PhaseOutcome,
};

/// Follows the records of one campaign and panics on the first that breaks
/// a rule.
pub(crate) struct Checker {
    breaker_threshold: u32,
    open_iteration: Option<u64>,
    open_phase: Option<Phase>,
    /// Phases of the open iteration that are finished or skipped.
    settled: [bool; 4],
    last_iteration: u64,
    /// How every finished iteration ended, in order.
    pub(crate) outcomes: Vec<IterationOutcome>,
    /// The attempt number of the open phase.
    open_attempt: u32,
    /// The highest attempt number any phase reached.
    pub(crate) highest_attempt: u32,
    /// Phases let go of on purpose.
    pub(crate) suspensions: u64,
    /// Phases taken over from an engine that died.
    pub(crate) takeovers: u64,
    /// The text shaped like a credential that the simulated agents and
    /// tools let slip.
    token: String,
    /// The engine asked the forge to merge the change of the open
    /// iteration, and the forge is not on record with another answer than
    /// that it did.
    merge_asked: bool,
    /// After how many failed iterations an item is set aside. Zero when
    /// none ever is.
    item_max_attempts: u32,
    /// How often the iterations that planned an item failed since it was
    /// last merged or released.
    item_failures: BTreeMap<String, u32>,
    /// The item of the plan the open iteration accepted.
    planned: Option<String>,
    /// Why the first phase of the open iteration that failed did.
    first_failure: Option<FailureKind>,
}

fn index(phase: Phase) -> usize {
    Phase::ALL
        .iter()
        .position(|other| *other == phase)
        .unwrap_or(0)
}

impl Checker {
    pub(crate) fn new(breaker_threshold: u32, item_max_attempts: u32) -> Self {
        Self {
            breaker_threshold,
            item_max_attempts,
            item_failures: BTreeMap::new(),
            planned: None,
            first_failure: None,
            open_iteration: None,
            open_phase: None,
            settled: [false; 4],
            last_iteration: 0,
            outcomes: Vec::new(),
            open_attempt: 0,
            highest_attempt: 0,
            suspensions: 0,
            takeovers: 0,
            token: crate::agents::token(),
            merge_asked: false,
        }
    }

    /// Looks at an event that is about to be recorded. `before` is the
    /// state it will be applied to, and `asked_to_rest` says whether the
    /// stop signal is on the place the campaign is steered from at this
    /// moment.
    pub(crate) fn observe(&mut self, before: &CampaignState, event: &Event, asked_to_rest: bool) {
        // I18: nothing starts while the campaign is asked to rest. The
        // people of these tests give the signal while the engine works or
        // at the moment it looks, never between its look and what it then
        // starts, so the rule can be held against the signal itself.
        //
        // What follows a request to merge is the exception the rule names:
        // the feedback phase is taken up again whoever asks for rest, so
        // that the base branch is looked at and the merge undone when it
        // broke it.
        match event {
            Event::IterationStarted { .. } => self.merge_asked = false,
            Event::StepIntent { key, .. } if key.starts_with("feedback.merge.") => {
                self.merge_asked = true;
            }
            Event::StepDone { key, result, .. } if key.starts_with("feedback.merge.") => {
                self.merge_asked = result["result"] == "merged";
            }
            _ => {}
        }
        let starts = match event {
            Event::IterationStarted { .. } | Event::PhaseStarted { .. } => true,
            Event::PhaseResumed { phase, .. } => !(*phase == Phase::Feedback && self.merge_asked),
            _ => false,
        };
        assert!(
            !(starts && asked_to_rest),
            "I18: {} is recorded while the campaign is asked to rest",
            event.kind()
        );
        // I17: whatever an agent or a tool said, the record of it holds
        // nothing shaped like a credential. Looked for as plain text in
        // what would be written, not with the engine's own search.
        let written = serde_json::to_string(event).unwrap_or_default();
        assert!(
            !written.contains(&self.token),
            "I17: a {} record holds something shaped like a credential",
            event.kind()
        );
        let active = matches!(before.status, CampaignStatus::Active);
        let in_open_iteration = |iter: &u64| self.open_iteration == Some(*iter);
        match event {
            Event::IterationStarted { iter } => {
                assert!(
                    self.open_iteration.is_none(),
                    "I5: iteration {iter} starts while iteration {:?} is open",
                    self.open_iteration
                );
                assert_eq!(
                    *iter,
                    self.last_iteration + 1,
                    "iterations are numbered without gaps"
                );
                assert!(
                    active,
                    "I12: iteration {iter} starts in a campaign that is {}",
                    before.status.name()
                );
                assert!(
                    self.breaker_threshold == 0
                        || before.breaker.consecutive_failures < self.breaker_threshold
                        || before.breaker.probation,
                    "I10: iteration {iter} starts after {} failures in a row",
                    before.breaker.consecutive_failures
                );
                assert!(
                    before.wait.is_none(),
                    "iteration {iter} starts while the campaign waits"
                );
                assert!(
                    before.broken_base.is_none(),
                    "I14: iteration {iter} starts on a base branch that the merge of iteration \
                     {:?} left failing the gates",
                    before.broken_base
                );
                self.open_iteration = Some(*iter);
                self.settled = [false; 4];
            }
            Event::PhaseStarted {
                iter,
                phase,
                attempt,
            } => {
                assert!(
                    in_open_iteration(iter),
                    "{phase} starts outside its iteration"
                );
                assert!(
                    self.open_phase.is_none(),
                    "I4: {phase} starts while {:?} is open",
                    self.open_phase
                );
                for other in Phase::ALL {
                    let settled = self.settled[index(other)];
                    if index(other) < index(*phase) {
                        assert!(settled, "I3: {phase} starts before {other} has ended");
                    } else {
                        assert!(!settled, "I3: {phase} starts after {other} has ended");
                    }
                }
                assert!(
                    active,
                    "I12: {phase} starts in a campaign that is {}",
                    before.status.name()
                );
                assert!(
                    before.wait.is_none(),
                    "{phase} starts while the campaign waits"
                );
                self.open_phase = Some(*phase);
                self.open_attempt = *attempt;
                self.highest_attempt = self.highest_attempt.max(*attempt);
            }
            Event::PhaseResumed {
                iter,
                phase,
                attempt,
                ..
            } => {
                assert!(
                    in_open_iteration(iter),
                    "{phase} is taken up outside its iteration"
                );
                assert_eq!(
                    self.open_phase,
                    Some(*phase),
                    "I4: {phase} is taken up, and it is not the open phase"
                );
                assert!(
                    active,
                    "I12: {phase} is taken up in a campaign that is {}",
                    before.status.name()
                );
                assert!(
                    before.wait.is_none(),
                    "{phase} is taken up while the campaign waits"
                );
                // Taking up a phase the engine let go of is not a new
                // attempt; taking over from an engine that died is.
                if *attempt > self.open_attempt {
                    self.takeovers += 1;
                }
                self.open_attempt = *attempt;
                self.highest_attempt = self.highest_attempt.max(*attempt);
            }
            Event::PhaseSuspended { iter, phase, .. } => {
                assert!(in_open_iteration(iter) && self.open_phase == Some(*phase));
                self.suspensions += 1;
            }
            Event::PhaseFinished {
                iter,
                phase,
                outcome,
            } => {
                assert!(
                    in_open_iteration(iter),
                    "{phase} ends outside its iteration"
                );
                if let PhaseOutcome::Failed { reason, .. } = outcome {
                    self.first_failure.get_or_insert(*reason);
                }
                assert_eq!(
                    self.open_phase,
                    Some(*phase),
                    "I4: {phase} ends, and it is not the open phase"
                );
                self.open_phase = None;
                self.settled[index(*phase)] = true;
            }
            Event::PhaseSkipped { iter, phase, .. } => {
                assert!(in_open_iteration(iter) && self.open_phase.is_none());
                assert!(
                    !self.settled[index(*phase)],
                    "{phase} is skipped after it ended"
                );
                self.settled[index(*phase)] = true;
            }
            Event::StepIntent { iter, key, .. }
            | Event::StepDone { iter, key, .. }
            | Event::StepFailed { iter, key, .. } => {
                assert!(
                    in_open_iteration(iter) && self.open_phase.is_some(),
                    "the step {key} is recorded outside an open phase"
                );
                let phase = self.open_phase.map_or("", Phase::as_str);
                assert!(
                    key.starts_with(phase) && key[phase.len()..].starts_with('.'),
                    "the step {key} is recorded in the {phase} phase"
                );
                // I19: no plan is accepted for an item that is set aside.
                if let (Event::StepDone { result, .. }, "plan.accept") = (event, key.as_str()) {
                    let item = result["item"].as_str().unwrap_or_default().to_owned();
                    let failures = self.item_failures.get(&item).copied().unwrap_or(0);
                    assert!(
                        self.item_max_attempts == 0 || failures < self.item_max_attempts,
                        "I19: iteration {iter} plans {item}, which failed {failures} times and \
                         was not released"
                    );
                    self.planned = Some(item);
                }
            }
            Event::ItemReleased { item } => {
                self.item_failures.remove(item);
            }
            Event::ChangeDisposed { iter, .. } => {
                assert!(in_open_iteration(iter) && self.open_phase == Some(Phase::Feedback));
            }
            Event::IterationFinished { iter, outcome } => {
                assert!(in_open_iteration(iter) && self.open_phase.is_none());
                assert!(
                    self.settled.iter().all(|settled| *settled),
                    "iteration {iter} ends with a phase that never ended"
                );
                self.open_iteration = None;
                self.last_iteration = *iter;
                self.outcomes.push(*outcome);
                // What an iteration says about its item: merged, the item
                // starts again; left to a person, nothing; failed, one
                // more, unless the failure was the engine's or the
                // executor's own.
                let excused = matches!(
                    self.first_failure.take(),
                    Some(
                        FailureKind::ExecutorError
                            | FailureKind::ResumeLimit
                            | FailureKind::Internal
                    )
                );
                if let Some(item) = self.planned.take() {
                    match outcome {
                        IterationOutcome::Merged => {
                            self.item_failures.remove(&item);
                        }
                        IterationOutcome::Escalated => {}
                        _ if excused => {}
                        _ => *self.item_failures.entry(item).or_insert(0) += 1,
                    }
                }
            }
            _ => {}
        }
    }
}
