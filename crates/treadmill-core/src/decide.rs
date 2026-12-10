//! Choosing the next action from the state alone.
//!
//! [`decide()`] is the whole control flow of a campaign in one pure function.
//! It never performs anything; it names what the engine should do next. The
//! engine records the action's start event, does the work, records the end,
//! and asks again.

use serde::Serialize;

use crate::event::{Event, FailureKind, HaltReason, IterationOutcome, PhaseOutcome};
use crate::phase::Phase;
use crate::state::{CampaignState, CampaignStatus, PhaseState};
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
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            breaker_threshold: 3,
            max_phase_attempts: 3,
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
    ClearWait,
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
    /// Take over a phase whose previous attempt died.
    ResumePhase {
        /// The open iteration.
        iter: u64,
        /// The phase to resume.
        phase: Phase,
        /// The new attempt number.
        attempt: u32,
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
            Self::ClearWait => Event::WaitCleared {},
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
            } => Event::PhaseResumed {
                iter: *iter,
                phase: *phase,
                attempt: *attempt,
                cause: "the previous attempt left no finish record".to_owned(),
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
/// 3. With no open iteration, the breaker is checked, then an iteration starts.
/// 4. In an open iteration, the first unsettled phase is resumed, failed,
///    skipped or started.
/// 5. With all phases settled, the iteration finishes.
#[must_use]
pub fn decide(state: &CampaignState, now: Timestamp, policy: &Policy) -> Action {
    if state.campaign.is_none() {
        return Action::Idle {
            reason: IdleReason::NotCreated,
        };
    }
    match state.status {
        CampaignStatus::Active => {}
        CampaignStatus::Paused { .. } => {
            return Action::Idle {
                reason: IdleReason::Paused,
            };
        }
        CampaignStatus::Halted { .. } => {
            return Action::Idle {
                reason: IdleReason::Halted,
            };
        }
    }

    if let Some(wait) = &state.wait {
        return match wait.until {
            Some(deadline) if now >= deadline => Action::ClearWait,
            until => Action::Wait {
                until,
                reason: wait.reason.clone(),
            },
        };
    }

    let Some(iteration) = &state.current else {
        let threshold = if state.breaker.probation {
            1
        } else {
            policy.breaker_threshold
        };
        let failures = state.breaker.consecutive_failures;
        if threshold > 0 && failures >= threshold {
            return Action::Halt {
                reason: HaltReason::Breaker {
                    consecutive_failures: failures,
                },
            };
        }
        return Action::StartIteration {
            iter: state.next_iter,
        };
    };

    let iter = iteration.iter;
    let mut all_passed_so_far = true;
    for phase in Phase::ALL {
        match iteration.phase(phase) {
            PhaseState::Finished { outcome, .. } => all_passed_so_far &= outcome.passed(),
            PhaseState::Skipped { .. } => all_passed_so_far = false,
            PhaseState::Running { attempt, .. } => {
                return if *attempt >= policy.max_phase_attempts {
                    Action::FailPhase {
                        iter,
                        phase,
                        reason: FailureKind::ResumeLimit,
                    }
                } else {
                    Action::ResumePhase {
                        iter,
                        phase,
                        attempt: attempt.saturating_add(1),
                    }
                };
            }
            PhaseState::Pending => {
                return if all_passed_so_far || phase == Phase::Feedback {
                    Action::StartPhase { iter, phase }
                } else {
                    Action::SkipPhase { iter, phase }
                };
            }
        }
    }
    Action::FinishIteration {
        iter,
        outcome: iteration.derive_outcome(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::event::Disposition;

    const T0: Timestamp = Timestamp::UNIX_EPOCH;

    fn policy() -> Policy {
        Policy::default()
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
        let iter = state.current.as_ref().unwrap().iter;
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
            }
        );
        assert_eq!(
            step(&mut state),
            Action::ResumePhase {
                iter: 1,
                phase: Phase::Plan,
                attempt: 3,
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
        assert_eq!(decide(&state, deadline, &policy()), Action::ClearWait);
        record(&mut state, Event::WaitCleared {});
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
            ..Policy::default()
        };
        for _ in 0..5 {
            failed_iteration(&mut state, &policy);
        }
        assert!(matches!(
            decide(&state, T0, &policy),
            Action::StartIteration { iter: 6 }
        ));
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
        };
        assert_eq!(
            serde_json::to_value(&action).unwrap(),
            serde_json::json!({"action": "resume_phase", "iter": 7, "phase": "build", "attempt": 2})
        );
    }
}
