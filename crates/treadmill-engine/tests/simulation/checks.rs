//! The rules of the ledger, checked on every record as it is made.
//!
//! The state machine in `treadmill-core` refuses records that break these
//! rules, so in a sense they are checked twice. That is the point: this
//! checker is written from the list of invariants in the plan
//! (docs/plan/09-testing.md), not from the state machine, and the two have
//! to agree on every record of every simulated run.

use std::collections::BTreeMap;

use treadmill_core::{
    CampaignState, CampaignStatus, Disposition, Event, FailureKind, IterationOutcome, Phase,
    PhaseOutcome, WAIT_REVERT,
};

/// What the checker knows of an open iteration.
#[derive(Default)]
struct Open {
    phase: Option<Phase>,
    /// The attempt number of the open phase.
    attempt: u32,
    /// The engine that runs now works on the open phase: it started it or
    /// took it up, and has not let go of it.
    at_work: bool,
    /// Phases that are finished or skipped.
    settled: [bool; 4],
    /// The engine asked the forge to merge the change, and the forge is not
    /// on record with another answer than that it did.
    merge_asked: bool,
    disposition: Option<Disposition>,
    /// The forge sent the change back because the base branch had moved.
    sent_back: bool,
    /// The change was closed, and what the engine says was wrong with it is
    /// what came in ahead of it.
    came_too_late: bool,
    /// Another iteration was merged since this one began.
    saw_a_merge: bool,
    /// The item of the plan the iteration accepted.
    planned: Option<String>,
    /// Why the first phase that failed did.
    first_failure: Option<FailureKind>,
}

/// Follows the records of one campaign and panics on the first that breaks
/// a rule.
pub(crate) struct Checker {
    breaker_threshold: u32,
    /// How many iterations may be open, by the last record that says so.
    lanes: usize,
    open: BTreeMap<u64, Open>,
    /// The iterations that wait. One that has finished and is still here
    /// has a change that lies with a person.
    waiting: BTreeMap<u64, String>,
    /// The item of an iteration that has finished and left its change to a
    /// person.
    left_to_a_person: BTreeMap<u64, String>,
    last_started: u64,
    /// How every finished iteration ended, in the order they did.
    pub(crate) outcomes: Vec<IterationOutcome>,
    /// The same by iteration.
    pub(crate) ended: BTreeMap<u64, IterationOutcome>,
    /// The highest attempt number any phase reached.
    pub(crate) highest_attempt: u32,
    /// Phases let go of on purpose.
    pub(crate) suspensions: u64,
    /// Phases taken over from an engine that died.
    pub(crate) takeovers: u64,
    /// The most iterations that were open at the same time.
    pub(crate) most_open: usize,
    /// The most phases that were worked on at the same time.
    pub(crate) most_at_work: usize,
    /// The text shaped like a credential that the simulated agents and
    /// tools let slip.
    token: String,
    /// After how many failed iterations an item is set aside. Zero when
    /// none ever is.
    item_max_attempts: u32,
    /// How often the iterations that planned an item failed since it was
    /// last merged or released.
    item_failures: BTreeMap<String, u32>,
}

impl Open {
    /// Whether the iteration has asked for its merge and is not on record
    /// as one that left the base branch sound.
    fn is_landing(&self) -> bool {
        self.merge_asked
            && matches!(
                self.disposition,
                None | Some(Disposition::Escalated | Disposition::Broken)
            )
    }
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
            lanes: 1,
            open: BTreeMap::new(),
            waiting: BTreeMap::new(),
            left_to_a_person: BTreeMap::new(),
            last_started: 0,
            outcomes: Vec::new(),
            ended: BTreeMap::new(),
            highest_attempt: 0,
            suspensions: 0,
            takeovers: 0,
            most_open: 0,
            most_at_work: 0,
            token: crate::agents::token(),
        }
    }

    /// A tick begins: whoever worked on a phase before is gone.
    pub(crate) fn new_tick(&mut self) {
        for open in self.open.values_mut() {
            open.at_work = false;
        }
    }

    fn iteration(&mut self, iter: u64, what: &str) -> &mut Open {
        self.open
            .get_mut(&iter)
            .unwrap_or_else(|| panic!("{what} is recorded outside its iteration {iter}"))
    }

    /// What has to hold when the engine sets to work on a phase, whether
    /// it starts it or takes it up.
    fn may_work_on(&self, before: &CampaignState, iter: u64, phase: Phase) {
        assert!(
            matches!(before.status, CampaignStatus::Active),
            "I12: {phase} is begun in a campaign that is {}",
            before.status.name()
        );
        assert!(
            before.wait.is_none(),
            "{phase} of iteration {iter} is begun while the campaign waits"
        );
        assert!(
            !self.waiting.contains_key(&iter),
            "{phase} of iteration {iter} is begun while the iteration waits for {}",
            self.waiting[&iter]
        );
        // I14: nobody plans on or merges into a base branch that a merge of
        // the engine is known to have broken.
        assert!(
            !matches!(phase, Phase::Plan | Phase::Feedback)
                || (before.broken_base.is_none()
                    && !self.waiting.values().any(|reason| reason == WAIT_REVERT)),
            "I14: {phase} of iteration {iter} is begun on a base branch whose repair is waited for"
        );
        for (other, open) in self.open.iter().filter(|(other, _)| **other != iter) {
            // I20: one plans at a time, and one merges at a time. Until the
            // one that merges has said that the base branch is sound,
            // nobody plans on it either.
            assert!(
                !(open.at_work
                    && open.phase == Some(phase)
                    && matches!(phase, Phase::Plan | Phase::Feedback)),
                "I20: {phase} of iteration {iter} is begun while that of iteration {other} runs"
            );
            assert!(
                !matches!(phase, Phase::Plan | Phase::Feedback) || !open.is_landing(),
                "I20: {phase} of iteration {iter} is begun, and iteration {other} has asked for \
                 its merge and not said that the base branch is sound"
            );
            // I22: whoever was sent back once goes next.
            assert!(
                phase != Phase::Feedback
                    || !open.sent_back
                    || open.disposition.is_some()
                    || self.open.get(&iter).is_some_and(Open::is_landing),
                "I22: iteration {iter} gets ahead of iteration {other}, which was sent back"
            );
        }
    }

    /// Whether an open iteration has asked for its merge and not said yet
    /// what became of it.
    pub(crate) fn one_is_landing(&self) -> bool {
        self.open.values().any(Open::is_landing)
    }

    fn count_the_work(&mut self) {
        let at_work = self.open.values().filter(|open| open.at_work).count();
        self.most_at_work = self.most_at_work.max(at_work);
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
        let starts = match event {
            Event::IterationStarted { .. } | Event::PhaseStarted { .. } => true,
            Event::PhaseResumed { iter, phase, .. } => {
                !(*phase == Phase::Feedback
                    && self.open.get(iter).is_some_and(|open| open.merge_asked))
            }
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
        match event {
            Event::LanesSet { lanes } => self.lanes = usize::try_from(*lanes).unwrap_or(1),
            Event::WaitSet {
                iter: Some(iter),
                reason,
                ..
            } => {
                self.waiting.insert(*iter, reason.clone());
            }
            Event::WaitCleared {
                iter: Some(iter),
                change,
            } => {
                assert!(
                    change.is_some() || !before.left_to_a_person.contains(iter),
                    "what a person made of the change of iteration {iter} is not on record"
                );
                assert!(
                    self.waiting.remove(iter).is_some(),
                    "iteration {iter} waited for nothing"
                );
                if !self.open.contains_key(iter) {
                    self.left_to_a_person.remove(iter);
                }
            }
            Event::IterationStarted { iter } => {
                // I20: an iteration takes the base branch it starts from
                // and its configuration along when it is begun.
                assert!(
                    !self.one_is_landing(),
                    "I20: iteration {iter} is begun while a merge may still have broken the base \
                     branch"
                );
                let held = self
                    .waiting
                    .keys()
                    .filter(|iter| !self.open.contains_key(iter))
                    .count();
                assert!(
                    self.open.len() + held < self.lanes,
                    "I5: iteration {iter} starts with {} lanes, while {:?} are open and {held} \
                     changes lie with a person",
                    self.lanes,
                    self.open.keys().collect::<Vec<_>>()
                );
                assert_eq!(
                    *iter,
                    self.last_started + 1,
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
                assert!(
                    before
                        .left_to_a_person
                        .iter()
                        .all(|left| self.waiting.contains_key(left)),
                    "iteration {iter} starts, and nobody will ask any more what became of the \
                     changes of {:?}",
                    before.left_to_a_person
                );
                self.last_started = *iter;
                // The engine asked about each of them just now, and none
                // lies with a person but those it waits for.
                self.left_to_a_person
                    .retain(|iter, _| self.waiting.contains_key(iter));
                self.open.insert(*iter, Open::default());
                self.most_open = self.most_open.max(self.open.len());
            }
            Event::PhaseStarted {
                iter,
                phase,
                attempt,
            } => {
                self.may_work_on(before, *iter, *phase);
                let open = self.iteration(*iter, phase.as_str());
                assert!(
                    open.phase.is_none(),
                    "I4: {phase} starts while {:?} is open",
                    open.phase
                );
                for other in Phase::ALL {
                    let settled = open.settled[index(other)];
                    if index(other) < index(*phase) {
                        assert!(settled, "I3: {phase} starts before {other} has ended");
                    } else {
                        assert!(!settled, "I3: {phase} starts after {other} has ended");
                    }
                }
                open.phase = Some(*phase);
                open.attempt = *attempt;
                open.at_work = true;
                self.highest_attempt = self.highest_attempt.max(*attempt);
                self.count_the_work();
            }
            Event::PhaseResumed {
                iter,
                phase,
                attempt,
                ..
            } => {
                self.may_work_on(before, *iter, *phase);
                let open = self.iteration(*iter, phase.as_str());
                assert_eq!(
                    open.phase,
                    Some(*phase),
                    "I4: {phase} is taken up, and it is not the open phase"
                );
                assert!(
                    !open.at_work,
                    "{phase} is taken up while somebody works on it"
                );
                open.at_work = true;
                // Taking up a phase the engine let go of is not a new
                // attempt; taking over from an engine that died is.
                let taken_over = *attempt > open.attempt;
                open.attempt = *attempt;
                self.takeovers += u64::from(taken_over);
                self.highest_attempt = self.highest_attempt.max(*attempt);
                self.count_the_work();
            }
            Event::PhaseSuspended { iter, phase, .. } => {
                let open = self.iteration(*iter, phase.as_str());
                assert!(open.phase == Some(*phase) && open.at_work);
                open.at_work = false;
                self.suspensions += 1;
            }
            Event::PhaseFinished {
                iter,
                phase,
                outcome,
            } => {
                let open = self.iteration(*iter, phase.as_str());
                if let PhaseOutcome::Failed { reason, .. } = outcome {
                    open.first_failure.get_or_insert(*reason);
                }
                assert_eq!(
                    open.phase,
                    Some(*phase),
                    "I4: {phase} ends, and it is not the open phase"
                );
                open.phase = None;
                open.at_work = false;
                open.settled[index(*phase)] = true;
            }
            Event::PhaseSkipped { iter, phase, .. } => {
                let open = self.iteration(*iter, phase.as_str());
                assert!(open.phase.is_none());
                assert!(
                    !open.settled[index(*phase)],
                    "{phase} is skipped after it ended"
                );
                open.settled[index(*phase)] = true;
            }
            Event::StepIntent { iter, key, .. }
            | Event::StepDone { iter, key, .. }
            | Event::StepFailed { iter, key, .. } => {
                let open = self.iteration(*iter, key);
                assert!(
                    open.phase.is_some() && open.at_work,
                    "the step {key} is recorded, and nobody works on a phase of iteration {iter}"
                );
                let phase = open.phase.map_or("", Phase::as_str);
                assert!(
                    key.starts_with(phase) && key[phase.len()..].starts_with('.'),
                    "the step {key} is recorded in the {phase} phase"
                );
                if key.starts_with("feedback.merge.") {
                    match event {
                        Event::StepIntent { .. } => open.merge_asked = true,
                        Event::StepDone { result, .. } => {
                            open.merge_asked = result["result"] == "merged";
                            open.sent_back |= result["result"] == "behind";
                        }
                        _ => {}
                    }
                }
                if let (Event::StepDone { result, .. }, "feedback.close") = (event, key.as_str()) {
                    open.came_too_late = result["outrun"] == true;
                }
                // I19: no plan is accepted for an item that is set aside.
                if let (Event::StepDone { result, .. }, "plan.accept") = (event, key.as_str()) {
                    let item = result["item"].as_str().unwrap_or_default().to_owned();
                    let failures = self.item_failures.get(&item).copied().unwrap_or(0);
                    assert!(
                        self.item_max_attempts == 0 || failures < self.item_max_attempts,
                        "I19: iteration {iter} plans {item}, which failed {failures} times and \
                         was not released"
                    );
                    // I21: no two iterations work on the same item.
                    let taken = self
                        .open
                        .iter()
                        .filter(|(other, _)| *other != iter)
                        .filter_map(|(other, open)| Some((other, open.planned.as_ref()?)))
                        .chain(&self.left_to_a_person)
                        .find(|(_, theirs)| **theirs == item);
                    assert!(
                        taken.is_none(),
                        "I21: iteration {iter} plans {item}, which another one has: {taken:?}"
                    );
                    self.iteration(*iter, key).planned = Some(item);
                }
            }
            Event::ItemReleased { item } => {
                self.item_failures.remove(item);
            }
            Event::ChangeDisposed { iter, disposition } => {
                let open = self.iteration(*iter, "a disposition");
                assert!(open.phase == Some(Phase::Feedback));
                open.disposition = Some(*disposition);
            }
            Event::IterationFinished { iter, outcome } => {
                let Some(open) = self.open.remove(iter) else {
                    panic!("iteration {iter} ends, and it is not open");
                };
                assert!(open.phase.is_none());
                assert!(
                    open.settled.iter().all(|settled| *settled),
                    "iteration {iter} ends with a phase that never ended"
                );
                if *outcome == IterationOutcome::Merged {
                    for other in self.open.values_mut() {
                        other.saw_a_merge = true;
                    }
                }
                self.outcomes.push(*outcome);
                self.ended.insert(*iter, *outcome);
                // What an iteration says about its item: merged, the item
                // starts again; left to a person, nothing; failed, one
                // more, unless the failure was the engine's or the
                // executor's own, or another iteration came first.
                let excused = (open.came_too_late && open.saw_a_merge)
                    || matches!(
                        open.first_failure,
                        Some(
                            FailureKind::ExecutorError
                                | FailureKind::ResumeLimit
                                | FailureKind::Internal
                        )
                    );
                if let Some(item) = open.planned {
                    match outcome {
                        IterationOutcome::Merged => {
                            self.item_failures.remove(&item);
                        }
                        IterationOutcome::Escalated => {
                            self.left_to_a_person.insert(*iter, item);
                        }
                        _ if excused => {}
                        _ => *self.item_failures.entry(item).or_insert(0) += 1,
                    }
                }
            }
            _ => {}
        }
    }
}
