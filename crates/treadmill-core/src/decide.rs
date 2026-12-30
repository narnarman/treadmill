//! Choosing the next action from the state alone.
//!
//! [`decide()`] is the whole control flow of a campaign in one pure function.
//! It never performs anything; it names what the engine should do next. The
//! engine records the action's start event, does the work, records the end,
//! and asks again.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Serialize;

use crate::backoff::Backoff;
use crate::budget::{BudgetPolicy, Dimension, Exhausted, Scope};
use crate::event::{
    Event, FailureKind, HaltReason, IterationOutcome, PhaseOutcome, WAIT_BACKOFF, WAIT_DAILY_BUDGET,
};
use crate::phase::Phase;
use crate::state::{CampaignState, CampaignStatus, IterationState, PhaseState, Wait};
use crate::time::Timestamp;

/// Limits that shape [`decide()`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Failed iterations in a row that halt the campaign. Zero disables the
    /// breaker. During probation the threshold is 1 regardless.
    pub breaker_threshold: u32,
    /// How many times one phase may be attempted, counting the first start.
    /// A phase found open at this attempt number is failed instead of
    /// resumed, so a phase that keeps killing the engine cannot hold the
    /// campaign forever.
    pub max_phase_attempts: u32,
    /// The pause before the next iteration after a failed one.
    pub backoff: Backoff,
    /// What the campaign may spend.
    pub budget: BudgetPolicy,
    /// How many iterations may be open at the same time. Zero counts as
    /// one.
    pub lanes: u32,
}

impl Default for Policy {
    /// Three failures trip the breaker, a phase gets three attempts, the
    /// pause after a failure grows from one minute to one hour, nothing is
    /// budgeted, and one thing is worked on at a time.
    fn default() -> Self {
        Self {
            breaker_threshold: 3,
            max_phase_attempts: 3,
            backoff: Backoff {
                initial: Duration::from_secs(60),
                max: Duration::from_secs(60 * 60),
            },
            budget: BudgetPolicy::default(),
            lanes: 1,
        }
    }
}

/// What the engine should do next.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Nothing can happen until a human acts.
    Idle {
        /// Why the campaign is idle.
        reason: IdleReason,
    },
    /// A recorded wait is still in force.
    Wait {
        /// When it ends by itself; `None` means the engine has to check the
        /// external condition named by `reason`.
        until: Option<Timestamp>,
        /// What the campaign is waiting for.
        reason: String,
    },
    /// The wait's deadline has passed; record that it is over.
    ClearWait {
        /// The iteration that waited, or `None` when the whole campaign
        /// did.
        #[serde(skip_serializing_if = "Option::is_none")]
        iter: Option<u64>,
    },
    /// Begin a wait: nothing may start before `until`.
    StartWait {
        /// When the wait ends.
        until: Timestamp,
        /// What the campaign waits for: [`WAIT_BACKOFF`] or
        /// [`WAIT_DAILY_BUDGET`].
        reason: String,
    },
    /// Pause the campaign until an operator resumes it.
    Pause {
        /// Why, for the operator.
        reason: String,
    },
    /// Stop the campaign.
    Halt {
        /// Why.
        reason: HaltReason,
    },
    /// Open the next iteration.
    StartIteration {
        /// Its number.
        iter: u64,
    },
    /// Start a phase for the first time.
    StartPhase {
        /// The open iteration.
        iter: u64,
        /// The phase to start.
        phase: Phase,
    },
    /// Take up an open phase again: one whose previous attempt died, or one
    /// the engine let go of on purpose.
    ResumePhase {
        /// The open iteration.
        iter: u64,
        /// The phase to resume.
        phase: Phase,
        /// The attempt number to continue with: one more than before when
        /// the previous attempt died, the same when the phase was suspended.
        attempt: u32,
        /// True when the phase was suspended, so that nothing died.
        continued: bool,
    },
    /// Close an open phase as failed without running it again.
    FailPhase {
        /// The open iteration.
        iter: u64,
        /// The phase to close.
        phase: Phase,
        /// Why it is being failed.
        reason: FailureKind,
    },
    /// Record that a work phase will not run because an earlier one failed.
    SkipPhase {
        /// The open iteration.
        iter: u64,
        /// The phase to skip.
        phase: Phase,
    },
    /// Close the iteration.
    FinishIteration {
        /// The open iteration.
        iter: u64,
        /// The outcome derived from its record.
        outcome: IterationOutcome,
    },
}

/// Why nothing can happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IdleReason {
    /// The ledger is empty.
    NotCreated,
    /// An operator paused the campaign.
    Paused,
    /// The engine halted the campaign.
    Halted,
}

impl Action {
    /// Whether this begins work that takes the base branch as it is for
    /// granted: a plan starts from it, and the feedback merges into it.
    fn builds_on_the_base(&self) -> bool {
        matches!(
            self,
            Self::StartPhase {
                phase: Phase::Plan | Phase::Feedback,
                ..
            } | Self::ResumePhase {
                phase: Phase::Plan | Phase::Feedback,
                ..
            }
        )
    }

    /// The event that records this action.
    ///
    /// For [`Action::StartPhase`] and [`Action::ResumePhase`] this is the
    /// start record: the engine writes it and then runs the phase. For every
    /// other action it is the complete record of the action. [`Action::Idle`]
    /// and [`Action::Wait`] record nothing.
    #[must_use]
    pub fn event(&self) -> Option<Event> {
        Some(match self {
            Self::Idle { .. } | Self::Wait { .. } => return None,
            Self::ClearWait { iter } => Event::WaitCleared {
                iter: *iter,
                change: None,
            },
            Self::StartWait { until, reason } => Event::WaitSet {
                until: Some(*until),
                reason: reason.clone(),
                iter: None,
            },
            Self::Pause { reason } => Event::CampaignPaused {
                reason: reason.clone(),
            },
            Self::Halt { reason } => Event::CampaignHalted {
                reason: reason.clone(),
            },
            Self::StartIteration { iter } => Event::IterationStarted { iter: *iter },
            Self::StartPhase { iter, phase } => Event::PhaseStarted {
                iter: *iter,
                phase: *phase,
                attempt: 1,
            },
            Self::ResumePhase {
                iter,
                phase,
                attempt,
                continued,
            } => Event::PhaseResumed {
                iter: *iter,
                phase: *phase,
                attempt: *attempt,
                cause: if *continued {
                    "the phase was suspended and goes on".to_owned()
                } else {
                    "the previous attempt left no finish record".to_owned()
                },
            },
            Self::FailPhase {
                iter,
                phase,
                reason,
            } => Event::PhaseFinished {
                iter: *iter,
                phase: *phase,
                outcome: PhaseOutcome::Failed {
                    reason: *reason,
                    detail: String::new(),
                },
            },
            Self::SkipPhase { iter, phase } => Event::PhaseSkipped {
                iter: *iter,
                phase: *phase,
                reason: "an earlier phase did not pass".to_owned(),
            },
            Self::FinishIteration { iter, outcome } => Event::IterationFinished {
                iter: *iter,
                outcome: *outcome,
            },
        })
    }
}

/// Picks the next action.
///
/// The caller must hold the campaign's run lock. Holding it is the proof that
/// no other engine is alive, which is what makes a phase without a finish
/// record a dead attempt rather than a running one.
///
/// Order of precedence:
///
/// 1. A paused or halted campaign does nothing.
/// 2. A recorded wait is honoured until its deadline.
/// 3. A used-up total budget pauses the campaign.
/// 4. While a merge of the engine has left the base branch broken, or its
///    undoing lies with a person, no plan and no feedback begins: both work
///    with the base branch as it is.
/// 5. With no open iteration: a base branch that a merge of the engine left
///    broken pauses the campaign; then the breaker is checked, then the
///    daily budget (wait until it frees up), then the pause that follows a
///    failed iteration, and then an iteration starts.
/// 6. In an open iteration, the first unsettled phase is failed (its budget
///    or its attempts are used up), skipped, held back by the daily budget,
///    resumed or started.
/// 7. With all phases settled, the iteration finishes.
///
/// Feedback is exempt from the iteration and phase budgets here: it is the
/// clean-up, and it always gets to finish. The phase runner gives it the
/// short version when the budget is gone.
#[must_use]
pub fn decide(state: &CampaignState, now: Timestamp, policy: &Policy) -> Action {
    decide_all(state, now, policy)
        .into_iter()
        .next()
        .unwrap_or(Action::Idle {
            reason: IdleReason::NotCreated,
        })
}

/// Everything the engine may do next, for a campaign that can have several
/// iterations open ([`Policy::lanes`]). The list is never empty.
///
/// * What concerns the whole campaign comes alone: [`Action::Idle`],
///   [`Action::Wait`], [`Action::ClearWait`], [`Action::StartWait`],
///   [`Action::Pause`] and [`Action::Halt`]. Nothing else may be done
///   until it is.
/// * Otherwise there is one action for every open iteration, lowest
///   number first, and after them [`Action::StartIteration`] when a lane
///   is free and the campaign may take up more work. The actions do not
///   depend on each other: the engine may carry them out in any order, or
///   at the same time.
/// * When the day's budget is used up, the iterations that would start
///   work are left out as long as others have something to settle that
///   costs nothing. After that the campaign waits.
///
/// What stops a campaign from starting work (the breaker, the pause after
/// a failure, a merge it could not undo, a budget of iterations) does not
/// stop the iterations that are open. Nothing new starts beside them, and
/// the campaign halts, waits or pauses once the last of them is over.
///
/// With one lane this is [`decide()`]: its only or first action.
#[must_use]
pub fn decide_all(state: &CampaignState, now: Timestamp, policy: &Policy) -> Vec<Action> {
    decide_each(state, now, policy, &BTreeMap::new())
}

/// [`decide_all`] for iterations that do not all work by the same
/// configuration. `own` holds the policy of an open iteration by its
/// number. It decides what is that iteration's alone: its own budget, the
/// budgets of its phases, and how often a phase may be attempted.
/// Everything else, and an iteration that is not in there, goes by
/// `policy`.
#[must_use]
pub fn decide_each(
    state: &CampaignState,
    now: Timestamp,
    policy: &Policy,
    own: &BTreeMap<u64, Policy>,
) -> Vec<Action> {
    if let Some(action) = rest(state, now) {
        return vec![action];
    }
    let Some(campaign) = &state.campaign else {
        return vec![Action::Idle {
            reason: IdleReason::NotCreated,
        }];
    };

    let budget = &policy.budget;
    let any_open = !state.open.is_empty();
    // An open iteration was already counted when it started; from then on
    // only what its work consumes can stop it.
    let wide: &[Dimension] = if any_open {
        &Dimension::WORK
    } else {
        &Dimension::ALL
    };
    if let Some(exhausted) = budget.exhausted_in(Scope::Total, state, now, wide) {
        return vec![Action::Pause {
            reason: exhausted.to_string(),
        }];
    }
    let wait_for_daily_budget = |dimensions: &[Dimension]| {
        state
            .budget
            .daily_release(&budget.daily, dimensions, now)
            .map(|until| Action::StartWait {
                until,
                reason: WAIT_DAILY_BUDGET.to_owned(),
            })
    };

    let mut actions = Vec::with_capacity(state.open.len() + 1);
    let mut wait = None;
    let base_is_sound = state.base_is_sound();
    for iteration in state.open.values() {
        if state.waits.contains_key(&iteration.iter) {
            continue;
        }
        let action = for_iteration(
            iteration,
            own.get(&iteration.iter).unwrap_or(policy),
            || wait_for_daily_budget(wide),
        );
        if !base_is_sound && action.builds_on_the_base() {
            continue;
        }
        if matches!(action, Action::StartWait { .. }) {
            wait = Some(action);
        } else {
            actions.push(action);
        }
    }
    if let Some(wait) = wait {
        // The day's budget is used up, and an iteration would start work.
        // What costs nothing (failing or skipping a phase, closing an
        // iteration) is done first; then the campaign waits.
        if actions.is_empty() {
            actions.push(wait);
        }
        return actions;
    }

    let lanes = usize::try_from(policy.lanes.max(1)).unwrap_or(usize::MAX);
    let undoing_waits = !base_is_sound && state.broken_base.is_none();
    if state.lanes_in_use() < lanes && !undoing_waits {
        // What keeps the campaign from taking up more work. Beside open
        // iterations it only keeps the lane empty.
        let stopped = || -> Option<Action> {
            if let Some(exhausted) = budget.exhausted_in(Scope::Total, state, now, &Dimension::ALL)
            {
                return Some(Action::Pause {
                    reason: exhausted.to_string(),
                });
            }
            if let Some(iter) = state.broken_base {
                return Some(Action::Pause {
                    reason: broken_base_reason(iter),
                });
            }
            let threshold = if state.breaker.probation {
                1
            } else {
                policy.breaker_threshold
            };
            let failures = state.breaker.consecutive_failures;
            if threshold > 0 && failures >= threshold {
                return Some(Action::Halt {
                    reason: HaltReason::Breaker {
                        consecutive_failures: failures,
                    },
                });
            }
            if let Some(wait) = wait_for_daily_budget(&Dimension::ALL) {
                return Some(wait);
            }
            if state.breaker.backoff_due {
                // Mixing in the creation time keeps campaigns that fail
                // together from retrying together.
                let seed = state.next_iter ^ campaign.created_at.as_micros().cast_unsigned();
                let delay = policy.backoff.delay(failures, seed);
                if let Some(until) = now.checked_add(delay).filter(|until| *until > now) {
                    return Some(Action::StartWait {
                        until,
                        reason: WAIT_BACKOFF.to_owned(),
                    });
                }
            }
            None
        };
        match stopped() {
            None => actions.push(Action::StartIteration {
                iter: state.next_iter,
            }),
            Some(action) if !any_open => actions.push(action),
            Some(_) => {}
        }
    }
    if actions.is_empty()
        && let Some(iter) = state.broken_base
    {
        // What is open stands still until somebody has repaired the branch.
        actions.push(Action::Pause {
            reason: broken_base_reason(iter),
        });
    }
    if actions.is_empty() {
        // Every lane that is in use waits, and nothing new may start.
        actions.extend(nearest_wait(state));
    }
    actions
}

/// [`Action::Wait`] for the wait on record that ends first.
fn nearest_wait(state: &CampaignState) -> Option<Action> {
    let (_, wait) = state.nearest_wait()?;
    Some(Action::Wait {
        until: wait.until,
        reason: wait.reason.clone(),
    })
}

/// What comes next in one open iteration. `wait_for_daily_budget` says
/// whether the campaign has to wait before any work is started.
fn for_iteration(
    iteration: &IterationState,
    policy: &Policy,
    wait_for_daily_budget: impl Fn() -> Option<Action>,
) -> Action {
    let iter = iteration.iter;
    let mut all_passed_so_far = true;
    for phase in Phase::ALL {
        match iteration.phase(phase) {
            PhaseState::Finished { outcome, .. } => all_passed_so_far &= outcome.passed(),
            PhaseState::Skipped { .. } => all_passed_so_far = false,
            PhaseState::Running {
                attempt, suspended, ..
            } => {
                let out_of_budget = phase != Phase::Feedback
                    && own_budget_exhausted(&policy.budget, iteration, phase).is_some();
                if out_of_budget {
                    return Action::FailPhase {
                        iter,
                        phase,
                        reason: FailureKind::BudgetExhausted,
                    };
                }
                // A suspended phase did not die: it goes on as the attempt
                // it was, however often that happens. What bounds it is
                // whatever it was suspended for.
                let continued = suspended.is_some();
                if !continued && *attempt >= policy.max_phase_attempts {
                    return Action::FailPhase {
                        iter,
                        phase,
                        reason: FailureKind::ResumeLimit,
                    };
                }
                return wait_for_daily_budget().unwrap_or(Action::ResumePhase {
                    iter,
                    phase,
                    attempt: if continued {
                        *attempt
                    } else {
                        attempt.saturating_add(1)
                    },
                    continued,
                });
            }
            PhaseState::Pending => {
                if !all_passed_so_far && phase != Phase::Feedback {
                    return Action::SkipPhase { iter, phase };
                }
                return wait_for_daily_budget().unwrap_or(Action::StartPhase { iter, phase });
            }
        }
    }
    Action::FinishIteration {
        iter,
        outcome: iteration.derive_outcome(),
    }
}

/// The part of [`decide()`] that needs no policy: a campaign that does not
/// exist, is paused or halted, or has a wait on record.
///
/// Returns [`Action::Idle`], [`Action::Wait`] or [`Action::ClearWait`], or
/// `None` when the campaign is free to work and the policy has the next
/// word. The engine asks this first, because the policy comes from the
/// configuration, the configuration comes from the repository, and a
/// campaign that is only waiting should not have to reach the repository to
/// find that out.
#[must_use]
pub fn rest(state: &CampaignState, now: Timestamp) -> Option<Action> {
    if state.campaign.is_none() {
        return Some(Action::Idle {
            reason: IdleReason::NotCreated,
        });
    }
    match state.status {
        CampaignStatus::Active => {}
        CampaignStatus::Paused { .. } => {
            return Some(Action::Idle {
                reason: IdleReason::Paused,
            });
        }
        CampaignStatus::Halted { .. } => {
            return Some(Action::Idle {
                reason: IdleReason::Halted,
            });
        }
    }
    let is_over = |wait: &Wait| wait.until.is_some_and(|deadline| now >= deadline);
    if let Some(wait) = &state.wait {
        return if is_over(wait) {
            Some(Action::ClearWait { iter: None })
        } else {
            nearest_wait(state)
        };
    }
    if let Some((iter, _)) = state.waits.iter().find(|(_, wait)| is_over(wait)) {
        return Some(Action::ClearWait { iter: Some(*iter) });
    }
    // Every lane is in use, and everything in them waits.
    let all_wait = state.open.keys().all(|iter| state.waits.contains_key(iter));
    let lanes = usize::try_from(state.lanes.max(1)).unwrap_or(usize::MAX);
    if all_wait && state.lanes_in_use() >= lanes {
        return nearest_wait(state);
    }
    None
}

/// Why a campaign pauses after a merge it could not undo, for the operator.
fn broken_base_reason(iter: u64) -> String {
    format!(
        "the merge of iteration {iter} left the base branch failing the gates or unchecked, \
         and the engine did not undo it; look at the base branch and repair it if it needs \
         that, then resume the campaign"
    )
}

/// The iteration's or the phase's own budget, if one of them is used up.
fn own_budget_exhausted(
    budget: &BudgetPolicy,
    iteration: &IterationState,
    phase: Phase,
) -> Option<Exhausted> {
    [
        (Scope::Iteration, iteration.usage),
        (Scope::Phase(phase), iteration.phase_usage[phase.index()]),
    ]
    .into_iter()
    .find_map(|(scope, usage)| {
        budget
            .limits(scope)
            .exhausted(&usage, &Dimension::WORK)
            .map(|dimension| Exhausted { scope, dimension })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::{Limits, Usage};
    use crate::event::{Disposition, WAIT_REVERT, WAIT_REVIEW};

    const T0: Timestamp = Timestamp::UNIX_EPOCH;

    /// The default policy without the pause after a failure, for the tests
    /// that are about something else.
    fn policy() -> Policy {
        Policy {
            backoff: Backoff::DISABLED,
            ..Policy::default()
        }
    }

    fn created() -> CampaignState {
        let mut state = CampaignState::new();
        record(
            &mut state,
            Event::CampaignCreated {
                name: "demo".into(),
                mission: "build a thing".into(),
            },
        );
        state
    }

    fn record(state: &mut CampaignState, event: Event) {
        state
            .apply(T0, &event)
            .unwrap_or_else(|error| panic!("{event:?} was rejected: {error}"));
    }

    /// Records the event of the decided action and returns the action.
    fn step(state: &mut CampaignState) -> Action {
        step_with(state, &policy())
    }

    fn step_with(state: &mut CampaignState, policy: &Policy) -> Action {
        let action = decide(state, T0, policy);
        if let Some(event) = action.event() {
            record(state, event);
        }
        action
    }

    fn finish(state: &mut CampaignState, phase: Phase, outcome: PhaseOutcome) {
        let iter = state.current().unwrap().iter;
        record(
            state,
            Event::PhaseFinished {
                iter,
                phase,
                outcome,
            },
        );
    }

    fn fail() -> PhaseOutcome {
        PhaseOutcome::Failed {
            reason: FailureKind::GateFailed,
            detail: String::new(),
        }
    }

    #[test]
    fn an_empty_ledger_is_idle() {
        assert_eq!(
            decide(&CampaignState::new(), T0, &policy()),
            Action::Idle {
                reason: IdleReason::NotCreated
            }
        );
    }

    #[test]
    fn the_happy_path_visits_every_phase_in_order() {
        let mut state = created();
        assert_eq!(step(&mut state), Action::StartIteration { iter: 1 });
        for phase in Phase::ALL {
            assert_eq!(step(&mut state), Action::StartPhase { iter: 1, phase });
            if phase == Phase::Feedback {
                record(
                    &mut state,
                    Event::ChangeDisposed {
                        iter: 1,
                        disposition: Disposition::Merged,
                    },
                );
            }
            finish(&mut state, phase, PhaseOutcome::Passed);
        }
        assert_eq!(
            step(&mut state),
            Action::FinishIteration {
                iter: 1,
                outcome: IterationOutcome::Merged,
            }
        );
        assert_eq!(step(&mut state), Action::StartIteration { iter: 2 });
    }

    #[test]
    fn a_failure_short_circuits_to_feedback() {
        let mut state = created();
        step(&mut state);
        assert_eq!(
            step(&mut state),
            Action::StartPhase {
                iter: 1,
                phase: Phase::Plan
            }
        );
        finish(&mut state, Phase::Plan, fail());
        assert_eq!(
            step(&mut state),
            Action::SkipPhase {
                iter: 1,
                phase: Phase::Build
            }
        );
        assert_eq!(
            step(&mut state),
            Action::SkipPhase {
                iter: 1,
                phase: Phase::Experiment
            }
        );
        assert_eq!(
            step(&mut state),
            Action::StartPhase {
                iter: 1,
                phase: Phase::Feedback
            }
        );
        finish(&mut state, Phase::Feedback, PhaseOutcome::Passed);
        assert_eq!(
            step(&mut state),
            Action::FinishIteration {
                iter: 1,
                outcome: IterationOutcome::Abandoned,
            }
        );
    }

    #[test]
    fn a_failed_feedback_still_ends_the_iteration() {
        let mut state = created();
        step(&mut state);
        for phase in Phase::ALL {
            step(&mut state);
            let outcome = if phase == Phase::Feedback {
                fail()
            } else {
                PhaseOutcome::Passed
            };
            finish(&mut state, phase, outcome);
        }
        assert_eq!(
            step(&mut state),
            Action::FinishIteration {
                iter: 1,
                outcome: IterationOutcome::Abandoned,
            }
        );
    }

    #[test]
    fn an_open_phase_is_resumed_until_the_attempt_limit() {
        let mut state = created();
        step(&mut state);
        step(&mut state);
        // The engine dies here: the plan phase has a start and no finish.
        assert_eq!(
            step(&mut state),
            Action::ResumePhase {
                iter: 1,
                phase: Phase::Plan,
                attempt: 2,
                continued: false,
            }
        );
        assert_eq!(
            step(&mut state),
            Action::ResumePhase {
                iter: 1,
                phase: Phase::Plan,
                attempt: 3,
                continued: false,
            }
        );
        assert_eq!(
            step(&mut state),
            Action::FailPhase {
                iter: 1,
                phase: Phase::Plan,
                reason: FailureKind::ResumeLimit,
            }
        );
        // From here the failure path takes over.
        assert_eq!(
            step(&mut state),
            Action::SkipPhase {
                iter: 1,
                phase: Phase::Build
            }
        );
    }

    #[test]
    fn paused_and_halted_campaigns_are_idle_even_with_open_work() {
        let mut state = created();
        step(&mut state);
        step(&mut state);
        record(
            &mut state,
            Event::CampaignPaused {
                reason: "maintenance".into(),
            },
        );
        assert_eq!(
            step(&mut state),
            Action::Idle {
                reason: IdleReason::Paused
            }
        );
        record(&mut state, Event::CampaignResumed {});
        record(
            &mut state,
            Event::CampaignHalted {
                reason: HaltReason::Operator {
                    note: String::new(),
                },
            },
        );
        assert_eq!(
            step(&mut state),
            Action::Idle {
                reason: IdleReason::Halted
            }
        );
        record(&mut state, Event::CampaignResumed {});
        assert!(matches!(step(&mut state), Action::ResumePhase { .. }));
    }

    #[test]
    fn a_wait_holds_until_its_deadline() {
        let mut state = created();
        let deadline = T0.checked_add(Duration::from_secs(60)).unwrap();
        record(
            &mut state,
            Event::WaitSet {
                until: Some(deadline),
                reason: "rate_limit".into(),
                iter: None,
            },
        );
        let just_before = T0.checked_add(Duration::from_micros(59_999_999)).unwrap();
        assert_eq!(
            decide(&state, just_before, &policy()),
            Action::Wait {
                until: Some(deadline),
                reason: "rate_limit".into(),
            }
        );
        assert_eq!(
            decide(&state, deadline, &policy()),
            Action::ClearWait { iter: None }
        );
        record(
            &mut state,
            Event::WaitCleared {
                iter: None,
                change: None,
            },
        );
        assert_eq!(
            decide(&state, deadline, &policy()),
            Action::StartIteration { iter: 1 }
        );
    }

    #[test]
    fn a_wait_without_deadline_never_clears_by_itself() {
        let mut state = created();
        record(
            &mut state,
            Event::WaitSet {
                until: None,
                reason: "human_review".into(),
                iter: None,
            },
        );
        assert_eq!(
            decide(&state, Timestamp::MAX, &policy()),
            Action::Wait {
                until: None,
                reason: "human_review".into(),
            }
        );
    }

    #[test]
    fn a_wait_takes_precedence_over_an_open_phase() {
        let mut state = created();
        step(&mut state);
        step(&mut state);
        record(
            &mut state,
            Event::WaitSet {
                until: None,
                reason: "rate_limit".into(),
                iter: None,
            },
        );
        assert!(matches!(step(&mut state), Action::Wait { .. }));
    }

    /// Runs one iteration whose plan fails, so it ends as abandoned.
    fn failed_iteration(state: &mut CampaignState, policy: &Policy) {
        assert!(matches!(
            step_with(state, policy),
            Action::StartIteration { .. }
        ));
        step_with(state, policy);
        finish(state, Phase::Plan, fail());
        step_with(state, policy);
        step_with(state, policy);
        step_with(state, policy);
        finish(state, Phase::Feedback, PhaseOutcome::Passed);
        assert!(matches!(
            step_with(state, policy),
            Action::FinishIteration { .. }
        ));
    }

    #[test]
    fn the_breaker_halts_after_the_threshold_and_probation_is_strict() {
        let mut state = created();
        for _ in 0..3 {
            failed_iteration(&mut state, &policy());
        }
        assert_eq!(
            step(&mut state),
            Action::Halt {
                reason: HaltReason::Breaker {
                    consecutive_failures: 3
                }
            }
        );
        assert_eq!(
            step(&mut state),
            Action::Idle {
                reason: IdleReason::Halted
            }
        );

        // After a human resumes, one failure is enough to halt again.
        record(&mut state, Event::CampaignResumed {});
        failed_iteration(&mut state, &policy());
        assert_eq!(
            step(&mut state),
            Action::Halt {
                reason: HaltReason::Breaker {
                    consecutive_failures: 1
                }
            }
        );
    }

    #[test]
    fn a_zero_threshold_disables_the_breaker() {
        let mut state = created();
        let policy = Policy {
            breaker_threshold: 0,
            ..policy()
        };
        for _ in 0..5 {
            failed_iteration(&mut state, &policy);
        }
        assert!(matches!(
            decide(&state, T0, &policy),
            Action::StartIteration { iter: 6 }
        ));
    }

    fn after(seconds: u64) -> Timestamp {
        T0.checked_add(Duration::from_secs(seconds)).unwrap()
    }

    fn charge(state: &mut CampaignState, phase: Option<Phase>, usage: Usage) {
        let iter = state.current().map(|iteration| iteration.iter);
        record(
            state,
            Event::BudgetCharged {
                iter,
                phase,
                usage,
                estimated: false,
                source: "test".into(),
            },
        );
    }

    fn cost(micros: u64) -> Usage {
        Usage {
            cost_micros: micros,
            ..Usage::ZERO
        }
    }

    /// Runs one iteration in which everything passes and the change merges.
    fn merged_iteration(state: &mut CampaignState, policy: &Policy) {
        disposed_iteration(state, policy, Disposition::Merged);
    }

    /// An iteration whose phases all pass and whose change ends as
    /// `disposition`.
    fn disposed_iteration(state: &mut CampaignState, policy: &Policy, disposition: Disposition) {
        assert!(matches!(
            step_with(state, policy),
            Action::StartIteration { .. }
        ));
        for phase in Phase::ALL {
            assert!(matches!(
                step_with(state, policy),
                Action::StartPhase { .. }
            ));
            if phase == Phase::Feedback {
                let iter = state.current().unwrap().iter;
                record(state, Event::ChangeDisposed { iter, disposition });
            }
            finish(state, phase, PhaseOutcome::Passed);
        }
        assert!(matches!(
            step_with(state, policy),
            Action::FinishIteration { .. }
        ));
    }

    #[test]
    fn a_merge_that_could_not_be_undone_pauses_the_campaign_until_it_is_resumed() {
        let policy = Policy {
            breaker_threshold: 1,
            ..Policy::default()
        };
        let mut state = created();
        disposed_iteration(&mut state, &policy, Disposition::Broken);

        // The pause comes first, before the breaker and before the wait
        // after a failure: its reason is the one an operator has to read.
        let Action::Pause { reason } = step_with(&mut state, &policy) else {
            panic!("the campaign did not pause");
        };
        assert!(reason.contains("iteration 1"), "{reason}");
        assert!(reason.contains("base branch"), "{reason}");
        assert_eq!(
            decide(&state, T0, &policy),
            Action::Idle {
                reason: IdleReason::Paused
            }
        );

        // Resumed, the campaign is what it would be after any failure: here
        // the breaker has the next word.
        record(&mut state, Event::CampaignResumed {});
        assert!(matches!(
            step_with(&mut state, &policy),
            Action::Halt { .. }
        ));
    }

    #[test]
    fn a_merge_that_was_undone_is_a_failure_like_any_other() {
        let mut state = created();
        disposed_iteration(&mut state, &Policy::default(), Disposition::Reverted);
        assert!(matches!(
            decide(&state, T0, &Policy::default()),
            Action::StartWait { ref reason, .. } if reason == WAIT_BACKOFF
        ));
    }

    /// The pause that `decide` asks for at `now`, recorded and waited out.
    /// Returns the time at which the wait ended.
    fn sit_out_the_wait(
        state: &mut CampaignState,
        now: Timestamp,
        policy: &Policy,
        expected_reason: &str,
    ) -> Timestamp {
        let action = decide(state, now, policy);
        let Action::StartWait { until, reason } = &action else {
            panic!("expected a wait, got {action:?}");
        };
        assert_eq!(reason, expected_reason);
        assert!(*until > now);
        state.apply(now, &action.event().unwrap()).unwrap();
        // The wait holds until its last microsecond and then clears.
        let just_before = Timestamp::from_micros(until.as_micros() - 1).unwrap();
        assert!(matches!(
            decide(state, just_before, policy),
            Action::Wait { .. }
        ));
        assert_eq!(
            decide(state, *until, policy),
            Action::ClearWait { iter: None }
        );
        state
            .apply(
                *until,
                &Event::WaitCleared {
                    iter: None,
                    change: None,
                },
            )
            .unwrap();
        *until
    }

    #[test]
    fn a_failed_iteration_is_followed_by_a_pause_that_doubles() {
        let policy = Policy {
            breaker_threshold: 0,
            ..Policy::default()
        };
        let mut state = created();
        let mut now = T0;
        let mut ceiling = Duration::from_secs(60);
        for iter in 1..=8 {
            // The helper works at T0; only the waits below move the clock.
            failed_iteration(&mut state, &policy);
            let resumed_at = sit_out_the_wait(&mut state, now, &policy, WAIT_BACKOFF);
            let paused =
                Duration::from_micros((resumed_at.as_micros() - now.as_micros()).cast_unsigned());
            assert!(
                paused >= ceiling / 2 && paused <= ceiling,
                "pause {iter} was {paused:?}, ceiling {ceiling:?}"
            );
            now = resumed_at;
            ceiling = (ceiling * 2).min(Duration::from_secs(3600));
            assert_eq!(
                decide(&state, now, &policy),
                Action::StartIteration { iter: iter + 1 }
            );
        }
    }

    #[test]
    fn a_merge_resets_the_pause_and_a_merged_iteration_needs_none() {
        let policy = Policy::default();
        let mut state = created();
        merged_iteration(&mut state, &policy);
        assert_eq!(
            decide(&state, T0, &policy),
            Action::StartIteration { iter: 2 }
        );

        failed_iteration(&mut state, &policy);
        let now = sit_out_the_wait(&mut state, T0, &policy, WAIT_BACKOFF);
        // The clock moved, so drive this iteration by hand.
        let action = decide(&state, now, &policy);
        assert_eq!(action, Action::StartIteration { iter: 3 });
        state.apply(now, &action.event().unwrap()).unwrap();
        for phase in Phase::ALL {
            let action = decide(&state, now, &policy);
            assert_eq!(action, Action::StartPhase { iter: 3, phase });
            state.apply(now, &action.event().unwrap()).unwrap();
            if phase == Phase::Feedback {
                record(
                    &mut state,
                    Event::ChangeDisposed {
                        iter: 3,
                        disposition: Disposition::Merged,
                    },
                );
            }
            finish(&mut state, phase, PhaseOutcome::Passed);
        }
        let action = decide(&state, now, &policy);
        state.apply(now, &action.event().unwrap()).unwrap();
        assert_eq!(
            decide(&state, now, &policy),
            Action::StartIteration { iter: 4 }
        );
        assert_eq!(state.breaker.consecutive_failures, 0);
    }

    #[test]
    fn the_breaker_is_checked_before_the_pause_and_a_human_resume_skips_it() {
        let policy = Policy {
            breaker_threshold: 1,
            ..Policy::default()
        };
        let mut state = created();
        failed_iteration(&mut state, &policy);
        assert!(matches!(
            step_with(&mut state, &policy),
            Action::Halt { .. }
        ));
        record(&mut state, Event::CampaignResumed {});
        assert_eq!(
            decide(&state, T0, &policy),
            Action::StartIteration { iter: 2 }
        );
    }

    #[test]
    fn a_used_up_daily_budget_waits_for_the_window_to_move_on() {
        let policy = Policy {
            budget: BudgetPolicy {
                daily: Limits {
                    iterations: Some(2),
                    ..Limits::NONE
                },
                ..BudgetPolicy::default()
            },
            ..policy()
        };
        let mut state = created();
        merged_iteration(&mut state, &policy);
        merged_iteration(&mut state, &policy);

        let resumed_at = sit_out_the_wait(&mut state, after(3600), &policy, WAIT_DAILY_BUDGET);
        // Both iterations started at T0, so the window frees a day after that.
        assert_eq!(resumed_at, after(24 * 3600));
        assert_eq!(
            decide(&state, resumed_at, &policy),
            Action::StartIteration { iter: 3 }
        );
    }

    #[test]
    fn the_iteration_count_does_not_hold_back_an_iteration_that_has_started() {
        let limit_one = Limits {
            iterations: Some(1),
            ..Limits::NONE
        };
        let policy = Policy {
            budget: BudgetPolicy {
                daily: limit_one,
                total: limit_one,
                ..BudgetPolicy::default()
            },
            ..policy()
        };
        let mut state = created();
        // The first iteration runs from start to finish although it used up
        // both counts the moment it started.
        merged_iteration(&mut state, &policy);
        // Only then does the total budget stop the campaign.
        assert_eq!(
            decide(&state, T0, &policy),
            Action::Pause {
                reason: "the total iterations budget is used up".into()
            }
        );
    }

    #[test]
    fn the_daily_budget_holds_back_the_next_phase_and_a_resume() {
        let policy = Policy {
            budget: BudgetPolicy {
                daily: Limits {
                    cost_micros: Some(100),
                    ..Limits::NONE
                },
                ..BudgetPolicy::default()
            },
            ..policy()
        };
        let mut state = created();
        step_with(&mut state, &policy);
        step_with(&mut state, &policy);
        charge(&mut state, Some(Phase::Plan), cost(100));

        // The plan phase is open (its engine died): no resume yet.
        let mut waiting = state.clone();
        let resumed_at = sit_out_the_wait(&mut waiting, after(60), &policy, WAIT_DAILY_BUDGET);
        assert_eq!(resumed_at, after(24 * 3600));
        assert!(matches!(
            decide(&waiting, resumed_at, &policy),
            Action::ResumePhase {
                phase: Phase::Plan,
                ..
            }
        ));

        // The plan phase passed: the build phase does not start yet either.
        finish(&mut state, Phase::Plan, PhaseOutcome::Passed);
        let resumed_at = sit_out_the_wait(&mut state, after(60), &policy, WAIT_DAILY_BUDGET);
        assert_eq!(
            decide(&state, resumed_at, &policy),
            Action::StartPhase {
                iter: 1,
                phase: Phase::Build
            }
        );
    }

    #[test]
    fn a_used_up_total_budget_pauses_and_pauses_again_after_a_resume() {
        let policy = Policy {
            budget: BudgetPolicy {
                total: Limits {
                    cost_micros: Some(100),
                    ..Limits::NONE
                },
                ..BudgetPolicy::default()
            },
            ..policy()
        };
        let mut state = created();
        step_with(&mut state, &policy);
        step_with(&mut state, &policy);
        charge(&mut state, Some(Phase::Plan), cost(99));
        assert!(matches!(
            decide(&state, T0, &policy),
            Action::ResumePhase { .. }
        ));
        charge(&mut state, Some(Phase::Plan), cost(1));

        let pause = Action::Pause {
            reason: "the total cost budget is used up".into(),
        };
        assert_eq!(step_with(&mut state, &policy), pause);
        assert_eq!(state.status.name(), "paused");
        // Resuming without raising the budget changes nothing.
        record(&mut state, Event::CampaignResumed {});
        assert_eq!(decide(&state, T0, &policy), pause);
        // With a larger budget the open phase is picked up again.
        let larger = Policy {
            budget: BudgetPolicy::default(),
            ..policy
        };
        assert!(matches!(
            decide(&state, T0, &larger),
            Action::ResumePhase { .. }
        ));
    }

    #[test]
    fn an_open_phase_whose_iteration_budget_is_gone_fails_and_feedback_still_runs() {
        let policy = Policy {
            budget: BudgetPolicy {
                iteration: Limits {
                    agent_runs: Some(2),
                    ..Limits::NONE
                },
                ..BudgetPolicy::default()
            },
            ..policy()
        };
        let mut state = created();
        step_with(&mut state, &policy);
        step_with(&mut state, &policy);
        let one_run = Usage {
            agent_runs: 1,
            ..Usage::ZERO
        };
        charge(&mut state, Some(Phase::Plan), one_run);
        assert!(matches!(
            decide(&state, T0, &policy),
            Action::ResumePhase { .. }
        ));
        charge(&mut state, Some(Phase::Plan), one_run);

        assert_eq!(
            step_with(&mut state, &policy),
            Action::FailPhase {
                iter: 1,
                phase: Phase::Plan,
                reason: FailureKind::BudgetExhausted,
            }
        );
        assert!(matches!(
            step_with(&mut state, &policy),
            Action::SkipPhase { .. }
        ));
        assert!(matches!(
            step_with(&mut state, &policy),
            Action::SkipPhase { .. }
        ));
        assert_eq!(
            step_with(&mut state, &policy),
            Action::StartPhase {
                iter: 1,
                phase: Phase::Feedback
            }
        );
        // Feedback is the clean-up: an open feedback phase is resumed even
        // though the iteration has nothing left.
        assert_eq!(
            step_with(&mut state, &policy),
            Action::ResumePhase {
                iter: 1,
                phase: Phase::Feedback,
                attempt: 2,
                continued: false,
            }
        );
    }

    #[test]
    fn a_phase_budget_applies_to_its_phase_only() {
        let mut budget = BudgetPolicy::default();
        budget.phase[Phase::Build.index()].wall_clock_ms = Some(1000);
        let policy = Policy { budget, ..policy() };
        let second = Usage::from_wall_clock(Duration::from_secs(1));

        let mut state = created();
        step_with(&mut state, &policy);
        step_with(&mut state, &policy);
        charge(&mut state, Some(Phase::Plan), second);
        // Plan has no budget of its own.
        assert!(matches!(
            decide(&state, T0, &policy),
            Action::ResumePhase { .. }
        ));
        finish(&mut state, Phase::Plan, PhaseOutcome::Passed);
        // A phase that has not started is started; noticing that it cannot
        // afford a step is the runner's first act.
        assert_eq!(
            step_with(&mut state, &policy),
            Action::StartPhase {
                iter: 1,
                phase: Phase::Build
            }
        );
        charge(&mut state, Some(Phase::Build), second);
        assert_eq!(
            decide(&state, T0, &policy),
            Action::FailPhase {
                iter: 1,
                phase: Phase::Build,
                reason: FailureKind::BudgetExhausted,
            }
        );
    }

    #[test]
    fn waits_and_pauses_are_recorded_as_such() {
        assert_eq!(
            Action::StartWait {
                until: after(5),
                reason: WAIT_BACKOFF.into()
            }
            .event(),
            Some(Event::WaitSet {
                until: Some(after(5)),
                reason: "backoff".into(),
                iter: None
            })
        );
        assert_eq!(
            Action::Pause {
                reason: "why".into()
            }
            .event(),
            Some(Event::CampaignPaused {
                reason: "why".into()
            })
        );
    }

    #[test]
    fn idle_and_wait_record_nothing() {
        assert_eq!(
            Action::Idle {
                reason: IdleReason::Paused
            }
            .event(),
            None
        );
        assert_eq!(
            Action::Wait {
                until: None,
                reason: "ci".into()
            }
            .event(),
            None
        );
    }

    #[test]
    fn actions_serialize_for_status_output() {
        let action = Action::ResumePhase {
            iter: 7,
            phase: Phase::Build,
            attempt: 2,
            continued: false,
        };
        assert_eq!(
            serde_json::to_value(&action).unwrap(),
            serde_json::json!({
                "action": "resume_phase", "iter": 7, "phase": "build", "attempt": 2,
                "continued": false
            })
        );
    }

    #[test]
    fn a_suspended_phase_goes_on_as_the_same_attempt() {
        let mut state = created();
        step(&mut state);
        step(&mut state);
        let suspend = |state: &mut CampaignState| {
            record(
                state,
                Event::PhaseSuspended {
                    iter: 1,
                    phase: Phase::Plan,
                    reason: "waiting".into(),
                },
            );
        };
        // However often the engine lets go of the phase, it is attempt 1.
        for _ in 0..10 {
            suspend(&mut state);
            assert_eq!(
                step(&mut state),
                Action::ResumePhase {
                    iter: 1,
                    phase: Phase::Plan,
                    attempt: 1,
                    continued: true,
                }
            );
        }
        // A death in between still counts, and only deaths do.
        assert_eq!(
            step(&mut state),
            Action::ResumePhase {
                iter: 1,
                phase: Phase::Plan,
                attempt: 2,
                continued: false,
            }
        );
        suspend(&mut state);
        assert_eq!(
            step(&mut state),
            Action::ResumePhase {
                iter: 1,
                phase: Phase::Plan,
                attempt: 2,
                continued: true,
            }
        );
        assert_eq!(
            step(&mut state),
            Action::ResumePhase {
                iter: 1,
                phase: Phase::Plan,
                attempt: 3,
                continued: false,
            }
        );
        // Suspended at the last attempt: it still goes on.
        suspend(&mut state);
        assert_eq!(
            step(&mut state),
            Action::ResumePhase {
                iter: 1,
                phase: Phase::Plan,
                attempt: 3,
                continued: true,
            }
        );
        assert_eq!(
            step(&mut state),
            Action::FailPhase {
                iter: 1,
                phase: Phase::Plan,
                reason: FailureKind::ResumeLimit,
            }
        );
    }

    #[test]
    fn the_two_ways_of_resuming_say_which_they_are() {
        let died = Action::ResumePhase {
            iter: 1,
            phase: Phase::Build,
            attempt: 2,
            continued: false,
        };
        let went_on = Action::ResumePhase {
            iter: 1,
            phase: Phase::Build,
            attempt: 2,
            continued: true,
        };
        let cause = |action: &Action| match action.event() {
            Some(Event::PhaseResumed { cause, .. }) => cause,
            other => panic!("not a resume: {other:?}"),
        };
        assert!(cause(&died).contains("no finish record"));
        assert!(cause(&went_on).contains("suspended"));
    }

    fn lanes(lanes: u32) -> Policy {
        Policy { lanes, ..policy() }
    }

    #[test]
    fn an_iteration_goes_by_its_own_limits_and_the_campaign_by_its_own() {
        let mut state = created();
        for iter in [1, 2] {
            record(&mut state, Event::IterationStarted { iter });
            let phase = Phase::Plan;
            record(
                &mut state,
                Event::PhaseStarted {
                    iter,
                    phase,
                    attempt: 1,
                },
            );
        }
        let strict = Policy {
            max_phase_attempts: 1,
            ..lanes(2)
        };
        let patient = Policy {
            max_phase_attempts: 3,
            ..lanes(5)
        };
        let fails = |action: &Action| matches!(action, Action::FailPhase { .. });
        let all = decide_all(&state, T0, &strict);
        assert!(all.len() == 2 && all.iter().all(fails), "{all:?}");
        let each = decide_each(&state, T0, &strict, &BTreeMap::from([(2, patient)]));
        assert!(fails(&each[0]), "{each:?}");
        assert!(
            matches!(each[1], Action::ResumePhase { iter: 2, .. }),
            "{each:?}"
        );
        // The number of lanes is the campaign's.
        assert_eq!(each.len(), 2, "{each:?}");
    }

    /// Carries out the one action that `decide_all` has for the iteration
    /// `iter` and returns it.
    fn step_in(state: &mut CampaignState, iter: u64, policy: &Policy) -> Action {
        let action = decide_all(state, T0, policy)
            .into_iter()
            .find(|action| {
                matches!(
                    action,
                    Action::StartPhase { iter: of, .. }
                    | Action::ResumePhase { iter: of, .. }
                    | Action::FailPhase { iter: of, .. }
                    | Action::SkipPhase { iter: of, .. }
                    | Action::FinishIteration { iter: of, .. } if *of == iter
                )
            })
            .unwrap_or_else(|| panic!("nothing to do in iteration {iter}"));
        record(state, action.event().unwrap());
        action
    }

    /// Takes the open iteration `iter` to its end. The plan fails or
    /// everything passes; `disposition` is what becomes of the change.
    fn run_out(
        state: &mut CampaignState,
        iter: u64,
        policy: &Policy,
        plan: &PhaseOutcome,
        disposition: Option<Disposition>,
    ) {
        loop {
            match step_in(state, iter, policy) {
                Action::StartPhase { phase, .. } | Action::ResumePhase { phase, .. } => {
                    if phase == Phase::Feedback
                        && let Some(disposition) = disposition
                    {
                        record(state, Event::ChangeDisposed { iter, disposition });
                    }
                    let outcome = if phase == Phase::Plan {
                        plan.clone()
                    } else {
                        PhaseOutcome::Passed
                    };
                    record(
                        state,
                        Event::PhaseFinished {
                            iter,
                            phase,
                            outcome,
                        },
                    );
                }
                Action::FinishIteration { .. } => return,
                _ => {}
            }
        }
    }

    /// Starts iterations until `count` are open.
    fn open(state: &mut CampaignState, count: usize, policy: &Policy) {
        while state.open.len() < count {
            let actions = decide_all(state, T0, policy);
            let start = actions.last().unwrap();
            assert!(
                matches!(start, Action::StartIteration { .. }),
                "{actions:?}"
            );
            record(state, start.event().unwrap());
        }
    }

    #[test]
    fn a_free_lane_starts_the_next_iteration_beside_the_open_ones() {
        let policy = lanes(3);
        let mut state = created();
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::StartIteration { iter: 1 }]
        );
        open(&mut state, 1, &policy);
        let plan = |iter| Action::StartPhase {
            iter,
            phase: Phase::Plan,
        };
        assert_eq!(
            decide_all(&state, T0, &policy),
            [plan(1), Action::StartIteration { iter: 2 }]
        );
        open(&mut state, 3, &policy);
        // Three lanes, three iterations: nothing more starts.
        assert_eq!(decide_all(&state, T0, &policy), [plan(1), plan(2), plan(3)]);
        // With one lane the same state has one thing to do: the first.
        assert_eq!(decide(&state, T0, &policy), plan(1));

        // Each iteration goes its own way.
        step_in(&mut state, 2, &policy);
        record(
            &mut state,
            Event::PhaseFinished {
                iter: 2,
                phase: Phase::Plan,
                outcome: PhaseOutcome::Passed,
            },
        );
        assert_eq!(
            decide_all(&state, T0, &policy),
            [
                plan(1),
                Action::StartPhase {
                    iter: 2,
                    phase: Phase::Build
                },
                plan(3)
            ]
        );

        // A lane that comes free is filled again, with the next number.
        run_out(
            &mut state,
            1,
            &policy,
            &PhaseOutcome::Passed,
            Some(Disposition::Merged),
        );
        let actions = decide_all(&state, T0, &policy);
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[2], Action::StartIteration { iter: 4 });
    }

    #[test]
    fn no_lanes_and_one_lane_are_the_same() {
        for policy in [lanes(0), lanes(1)] {
            let mut state = created();
            open(&mut state, 1, &policy);
            assert_eq!(
                decide_all(&state, T0, &policy),
                [Action::StartPhase {
                    iter: 1,
                    phase: Phase::Plan
                }]
            );
        }
    }

    #[test]
    fn a_tripped_breaker_lets_open_iterations_finish_and_then_halts() {
        let policy = Policy {
            breaker_threshold: 1,
            ..lanes(3)
        };
        let mut state = created();
        open(&mut state, 2, &policy);
        run_out(&mut state, 1, &policy, &fail(), None);
        // The breaker has tripped. Iteration 2 goes on; the two free lanes
        // stay empty, and the campaign is not halted under its feet.
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::StartPhase {
                iter: 2,
                phase: Phase::Plan
            }]
        );
        run_out(
            &mut state,
            2,
            &policy,
            &PhaseOutcome::Passed,
            Some(Disposition::Merged),
        );
        // A merge is a success: the streak is over and work starts again.
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::StartIteration { iter: 3 }]
        );

        open(&mut state, 2, &policy);
        run_out(&mut state, 3, &policy, &fail(), None);
        run_out(&mut state, 4, &policy, &fail(), None);
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::Halt {
                reason: HaltReason::Breaker {
                    consecutive_failures: 2
                }
            }]
        );
    }

    #[test]
    fn the_pause_after_a_failure_waits_for_the_open_iterations() {
        let policy = Policy {
            breaker_threshold: 0,
            lanes: 2,
            ..Policy::default()
        };
        let mut state = created();
        open(&mut state, 2, &policy);
        run_out(&mut state, 1, &policy, &fail(), None);
        // No wait is recorded: a wait is the whole campaign's, and it
        // would hold iteration 2 back as well.
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::StartPhase {
                iter: 2,
                phase: Phase::Plan
            }]
        );
        run_out(&mut state, 2, &policy, &fail(), None);
        let actions = decide_all(&state, T0, &policy);
        assert!(
            matches!(&actions[..], [Action::StartWait { reason, .. }] if reason == WAIT_BACKOFF),
            "{actions:?}"
        );
    }

    #[test]
    fn a_broken_base_branch_pauses_a_campaign_whose_iterations_need_it() {
        let policy = lanes(2);
        let mut state = created();
        open(&mut state, 2, &policy);
        run_out(
            &mut state,
            1,
            &policy,
            &PhaseOutcome::Passed,
            Some(Disposition::Broken),
        );
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::Pause {
                reason: broken_base_reason(1)
            }]
        );
        // Somebody has looked at the branch, and it goes on where it was.
        for event in [
            Event::CampaignPaused {
                reason: "broken".to_owned(),
            },
            Event::CampaignResumed {},
        ] {
            state.apply(T0, &event).unwrap();
        }
        assert_eq!(
            decide_all(&state, T0, &policy)[0],
            Action::StartPhase {
                iter: 2,
                phase: Phase::Plan
            }
        );
    }

    #[test]
    fn work_that_does_not_need_the_base_branch_goes_on_beside_a_broken_one() {
        let policy = lanes(2);
        let mut state = created();
        open(&mut state, 2, &policy);
        for event in [
            Event::PhaseStarted {
                iter: 2,
                phase: Phase::Plan,
                attempt: 1,
            },
            Event::PhaseFinished {
                iter: 2,
                phase: Phase::Plan,
                outcome: PhaseOutcome::Passed,
            },
        ] {
            state.apply(T0, &event).unwrap();
        }
        run_out(
            &mut state,
            1,
            &policy,
            &PhaseOutcome::Passed,
            Some(Disposition::Broken),
        );
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::StartPhase {
                iter: 2,
                phase: Phase::Build
            }]
        );
    }

    #[test]
    fn nothing_builds_on_a_merge_whose_undoing_lies_with_a_person() {
        let policy = lanes(3);
        let mut state = created();
        state.apply(T0, &Event::LanesSet { lanes: 3 }).unwrap();
        open(&mut state, 2, &policy);
        run_out(
            &mut state,
            1,
            &policy,
            &PhaseOutcome::Passed,
            Some(Disposition::Escalated),
        );
        let wait = |reason: &str| Event::WaitSet {
            until: None,
            reason: reason.to_owned(),
            iter: Some(1),
        };
        // A change that is not merged is in nobody's way.
        let mut beside = state.clone();
        beside.apply(T0, &wait(WAIT_REVIEW)).unwrap();
        assert_eq!(
            decide_all(&beside, T0, &policy),
            [
                Action::StartPhase {
                    iter: 2,
                    phase: Phase::Plan
                },
                Action::StartIteration { iter: 3 }
            ]
        );
        state.apply(T0, &wait(WAIT_REVERT)).unwrap();
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::Wait {
                until: None,
                reason: WAIT_REVERT.to_owned()
            }]
        );
    }

    #[test]
    fn each_iteration_has_its_own_budget() {
        let policy = Policy {
            budget: BudgetPolicy {
                iteration: Limits {
                    agent_runs: Some(2),
                    ..Limits::NONE
                },
                ..BudgetPolicy::default()
            },
            ..lanes(2)
        };
        let mut state = created();
        open(&mut state, 2, &policy);
        step_in(&mut state, 1, &policy);
        step_in(&mut state, 2, &policy);
        record(
            &mut state,
            Event::BudgetCharged {
                iter: Some(2),
                phase: Some(Phase::Plan),
                usage: Usage {
                    agent_runs: 2,
                    ..Usage::ZERO
                },
                estimated: false,
                source: "test".into(),
            },
        );
        // What iteration 2 spent is not held against iteration 1.
        assert_eq!(
            decide_all(&state, T0, &policy),
            [
                Action::ResumePhase {
                    iter: 1,
                    phase: Phase::Plan,
                    attempt: 2,
                    continued: false
                },
                Action::FailPhase {
                    iter: 2,
                    phase: Phase::Plan,
                    reason: FailureKind::BudgetExhausted
                }
            ]
        );
    }

    #[test]
    fn a_budget_of_iterations_keeps_the_lanes_empty_and_pauses_at_the_end() {
        let policy = Policy {
            budget: BudgetPolicy {
                total: Limits {
                    iterations: Some(2),
                    ..Limits::NONE
                },
                ..BudgetPolicy::default()
            },
            ..lanes(3)
        };
        let mut state = created();
        open(&mut state, 2, &policy);
        // Two were paid for and both go on; the third lane stays empty.
        let plan = |iter| Action::StartPhase {
            iter,
            phase: Phase::Plan,
        };
        assert_eq!(decide_all(&state, T0, &policy), [plan(1), plan(2)]);
        run_out(
            &mut state,
            1,
            &policy,
            &PhaseOutcome::Passed,
            Some(Disposition::Merged),
        );
        assert_eq!(decide_all(&state, T0, &policy), [plan(2)]);
        run_out(
            &mut state,
            2,
            &policy,
            &PhaseOutcome::Passed,
            Some(Disposition::Merged),
        );
        let actions = decide_all(&state, T0, &policy);
        assert!(
            matches!(&actions[..], [Action::Pause { .. }]),
            "{actions:?}"
        );
    }

    #[test]
    fn a_used_up_day_lets_iterations_settle_what_costs_nothing_before_the_wait() {
        let policy = Policy {
            budget: BudgetPolicy {
                daily: Limits {
                    cost_micros: Some(100),
                    ..Limits::NONE
                },
                ..BudgetPolicy::default()
            },
            ..lanes(3)
        };
        let mut state = created();
        open(&mut state, 2, &policy);
        // Iteration 1 is through its phases; iteration 2 has not begun.
        loop {
            match step_in(&mut state, 1, &policy) {
                Action::StartPhase { phase, .. } if phase == Phase::Feedback => {
                    record(
                        &mut state,
                        Event::BudgetCharged {
                            iter: Some(1),
                            phase: Some(Phase::Feedback),
                            usage: cost(100),
                            estimated: false,
                            source: "test".into(),
                        },
                    );
                    record(
                        &mut state,
                        Event::PhaseFinished {
                            iter: 1,
                            phase,
                            outcome: PhaseOutcome::Passed,
                        },
                    );
                    break;
                }
                Action::StartPhase { phase, .. } => record(
                    &mut state,
                    Event::PhaseFinished {
                        iter: 1,
                        phase,
                        outcome: fail(),
                    },
                ),
                _ => {}
            }
        }
        // Closing iteration 1 needs no budget. Iteration 2 would start its
        // plan, and no new iteration starts either.
        let actions = decide_all(&state, T0, &policy);
        assert!(
            matches!(&actions[..], [Action::FinishIteration { iter: 1, .. }]),
            "{actions:?}"
        );
        record(&mut state, actions[0].event().unwrap());
        let actions = decide_all(&state, T0, &policy);
        assert!(
            matches!(&actions[..], [Action::StartWait { reason, .. }] if reason == WAIT_DAILY_BUDGET),
            "{actions:?}"
        );
    }

    #[test]
    fn a_wait_and_a_pause_are_the_whole_campaigns() {
        let policy = lanes(2);
        let mut state = created();
        open(&mut state, 2, &policy);
        record(
            &mut state,
            Event::WaitSet {
                until: Some(after(60)),
                reason: "rate_limit".into(),
                iter: None,
            },
        );
        assert!(matches!(
            &decide_all(&state, T0, &policy)[..],
            [Action::Wait { .. }]
        ));
        assert_eq!(
            decide_all(&state, after(60), &policy),
            [Action::ClearWait { iter: None }]
        );
        record(
            &mut state,
            Event::WaitCleared {
                iter: None,
                change: None,
            },
        );
        record(
            &mut state,
            Event::CampaignPaused {
                reason: "operator".into(),
            },
        );
        assert_eq!(
            decide_all(&state, T0, &policy),
            [Action::Idle {
                reason: IdleReason::Paused
            }]
        );
    }

    #[test]
    fn an_iteration_that_waits_leaves_the_others_alone() {
        let policy = lanes(2);
        let mut state = created();
        open(&mut state, 2, &policy);
        let wait = |iter, until| Event::WaitSet {
            until,
            reason: "error".into(),
            iter: Some(iter),
        };
        record(&mut state, wait(1, Some(after(60))));
        assert!(matches!(
            &decide_all(&state, T0, &policy)[..],
            [Action::StartPhase { iter: 2, .. }]
        ));
        // It is taken up again when its own time has come.
        assert_eq!(
            decide_all(&state, after(60), &policy),
            [Action::ClearWait { iter: Some(1) }]
        );

        // Both wait: the campaign does, for the one that ends first. That
        // can be told without the policy once the ledger knows how many
        // lanes there are.
        record(&mut state, wait(2, Some(after(30))));
        let both = Action::Wait {
            until: Some(after(30)),
            reason: "error".into(),
        };
        assert_eq!(decide_all(&state, T0, &policy), std::slice::from_ref(&both));
        record(&mut state, Event::LanesSet { lanes: 2 });
        assert_eq!(rest(&state, T0), Some(both));
        // A third lane has nothing to wait for.
        record(&mut state, Event::LanesSet { lanes: 3 });
        assert_eq!(rest(&state, T0), None);
        assert!(matches!(
            &decide_all(&state, T0, &lanes(3))[..],
            [Action::StartIteration { iter: 3 }]
        ));

        record(
            &mut state,
            Event::WaitCleared {
                iter: Some(2),
                change: None,
            },
        );
        assert!(state.waits.contains_key(&1));
        assert!(!state.waits.contains_key(&2));
    }

    #[test]
    fn a_change_that_lies_with_a_person_holds_one_lane() {
        let mut state = created();
        disposed_iteration(&mut state, &policy(), Disposition::Escalated);
        assert!(state.current().is_none());
        record(
            &mut state,
            Event::WaitSet {
                until: None,
                reason: "human_review".into(),
                iter: Some(1),
            },
        );
        let waits = Action::Wait {
            until: None,
            reason: "human_review".into(),
        };
        assert_eq!(decide_all(&state, T0, &lanes(1)), [waits]);
        record(&mut state, Event::LanesSet { lanes: 2 });
        assert_eq!(
            decide_all(&state, T0, &lanes(2)),
            [Action::StartIteration { iter: 2 }]
        );
        record(&mut state, Event::IterationStarted { iter: 2 });
        // Two lanes, and both are in use.
        assert!(matches!(
            &decide_all(&state, T0, &lanes(2))[..],
            [Action::StartPhase { iter: 2, .. }]
        ));
        record(
            &mut state,
            Event::WaitCleared {
                iter: Some(1),
                change: None,
            },
        );
        assert!(matches!(
            &decide_all(&state, T0, &lanes(2))[..],
            [
                Action::StartPhase { iter: 2, .. },
                Action::StartIteration { iter: 3 }
            ]
        ));
    }

    #[test]
    fn rest_is_what_decide_says_before_it_reads_the_policy() {
        let mut state = CampaignState::new();
        let agree = |state: &CampaignState| {
            let rested = rest(state, T0);
            if let Some(action) = &rested {
                assert_eq!(&decide(state, T0, &policy()), action);
            }
            rested
        };
        assert_eq!(
            agree(&state),
            Some(Action::Idle {
                reason: IdleReason::NotCreated
            })
        );
        record(
            &mut state,
            Event::CampaignCreated {
                name: "demo".into(),
                mission: "build a thing".into(),
            },
        );
        assert_eq!(agree(&state), None);

        record(
            &mut state,
            Event::WaitSet {
                until: None,
                reason: WAIT_REVIEW.into(),
                iter: None,
            },
        );
        assert_eq!(
            agree(&state),
            Some(Action::Wait {
                until: None,
                reason: "human_review".into()
            })
        );
        record(
            &mut state,
            Event::WaitCleared {
                iter: None,
                change: None,
            },
        );
        record(
            &mut state,
            Event::WaitSet {
                until: Some(T0),
                reason: WAIT_BACKOFF.into(),
                iter: None,
            },
        );
        assert_eq!(agree(&state), Some(Action::ClearWait { iter: None }));
        record(
            &mut state,
            Event::WaitCleared {
                iter: None,
                change: None,
            },
        );

        record(&mut state, Event::CampaignPaused { reason: "x".into() });
        assert_eq!(
            agree(&state),
            Some(Action::Idle {
                reason: IdleReason::Paused
            })
        );
    }
}
