//! Property tests for the state machine and the timestamp codec.
//!
//! The invariant numbers (I3, I4, ...) refer to docs/plan/09-testing.md.

use std::time::Duration;

use proptest::prelude::*;
use serde_json::Value;
use treadmill_core::{
    Action, Backoff, CampaignState, CampaignStatus, Disposition, Event, FailureKind, HaltReason,
    IdleReason, IterationOutcome, Phase, PhaseOutcome, PhaseState, Policy, StepState, Timestamp,
    Usage, WAIT_REVIEW, decide, decide_all,
};

const T0: Timestamp = Timestamp::UNIX_EPOCH;

fn created() -> CampaignState {
    let mut state = CampaignState::new();
    state
        .apply(
            T0,
            &Event::CampaignCreated {
                name: "sim".into(),
                mission: "property test".into(),
            },
        )
        .expect("creating an empty campaign always works");
    state
}

/// Structural invariants that must hold after every accepted event.
fn check_invariants(state: &CampaignState) -> Result<(), TestCaseError> {
    // A state that is written down and read back is the same state: an
    // engine may continue from the copy in place of replaying the journal.
    let write = |state: &CampaignState| {
        serde_json::to_string(state).map_err(|error| TestCaseError::fail(error.to_string()))
    };
    let written = write(state)?;
    let read: CampaignState = serde_json::from_str(&written)
        .map_err(|error| TestCaseError::fail(format!("{written} is not read back: {error}")))?;
    prop_assert_eq!(&read, state);
    prop_assert_eq!(write(&read)?, written);

    // No two open iterations work on one backlog item.
    let mut taken: Vec<&str> = state.taken_items().map(|(item, _)| item).collect();
    let all = taken.len();
    taken.sort_unstable();
    taken.dedup();
    prop_assert_eq!(taken.len(), all, "an item is taken twice");

    let totals = state.totals;
    prop_assert_eq!(
        totals.iterations,
        totals.merged
            + totals.rejected
            + totals.abandoned
            + totals.escalated
            + totals.reverted
            + totals.broken
    );
    if state.campaign.is_none() {
        prop_assert!(state.current().is_none());
        prop_assert_eq!(totals.iterations, 0);
        return Ok(());
    }
    // Iteration numbers are contiguous: every one that started took the
    // next number, and each is either finished or open.
    let open = state.open.len() as u64;
    prop_assert_eq!(state.next_iter, totals.iterations + open + 1);

    // The budget books agree with each other. Every started iteration was
    // counted once; the window is in time order and never holds more than
    // the total; an iteration never spent more than the campaign, nor a
    // phase more than its iteration.
    let spent = &state.budget;
    prop_assert_eq!(spent.total.iterations, totals.iterations + open);
    prop_assert!(
        spent
            .window
            .iter()
            .zip(spent.window.iter().skip(1))
            .all(|(earlier, later)| earlier.at <= later.at)
    );
    let windowed = spent
        .window
        .iter()
        .fold(Usage::ZERO, |sum, entry| sum.saturating_add(entry.usage));
    prop_assert!(windowed.cost_micros <= spent.total.cost_micros);
    prop_assert!(windowed.iterations <= spent.total.iterations);

    for (number, iteration) in &state.open {
        prop_assert!(iteration.usage.cost_micros <= spent.total.cost_micros);
        let by_phase: u64 = iteration
            .phase_usage
            .iter()
            .map(|usage| usage.cost_micros)
            .sum();
        prop_assert!(by_phase <= iteration.usage.cost_micros);
        // I5: an open iteration is filed under its own number, which was
        // given out already.
        prop_assert_eq!(iteration.iter, *number);
        prop_assert!(iteration.iter < state.next_iter);

        // I4: at most one phase has a start without a finish.
        let running = iteration
            .phases
            .iter()
            .filter(|phase| matches!(phase, PhaseState::Running { .. }))
            .count();
        prop_assert!(running <= 1, "{running} phases are running");

        // I3: phases are touched strictly in order.
        for phase in Phase::ALL {
            let state_of = iteration.phase(phase);
            let earlier = &iteration.phases[..phase.index()];
            if !matches!(state_of, PhaseState::Pending) {
                prop_assert!(
                    earlier.iter().all(PhaseState::is_settled),
                    "{phase} is {} before its predecessors settled",
                    state_of.name()
                );
            }
            match state_of {
                PhaseState::Running { .. } | PhaseState::Finished { .. }
                    if phase != Phase::Feedback =>
                {
                    prop_assert!(
                        earlier.iter().all(PhaseState::has_passed),
                        "{phase} ran although an earlier phase did not pass"
                    );
                }
                PhaseState::Skipped { .. } => {
                    prop_assert!(phase != Phase::Feedback, "feedback was skipped");
                    prop_assert!(
                        !earlier.iter().all(PhaseState::has_passed),
                        "{phase} was skipped although everything before it passed"
                    );
                }
                _ => {}
            }
        }

        if iteration.disposition.is_some() {
            prop_assert!(!matches!(
                iteration.phase(Phase::Feedback),
                PhaseState::Pending
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Simulation: a fake engine follows `decide` while things go wrong at random.
// ---------------------------------------------------------------------------

/// Drives a campaign with one byte of randomness per engine step.
/// The shape of what `decide_all` returns: something for the whole
/// campaign alone, or one action for each open iteration in the order of
/// their numbers and then, at most, the start of the next one.
fn check_actions(
    state: &CampaignState,
    actions: &[Action],
    lanes: usize,
) -> Result<(), TestCaseError> {
    prop_assert!(!actions.is_empty());
    let of_the_campaign = |action: &Action| {
        matches!(
            action,
            Action::Idle { .. }
                | Action::Wait { .. }
                | Action::ClearWait { .. }
                | Action::StartWait { .. }
                | Action::Pause { .. }
                | Action::Halt { .. }
        )
    };
    if actions.iter().any(of_the_campaign) {
        prop_assert_eq!(actions.len(), 1, "{:?}", actions);
        return Ok(());
    }
    let (start, of_iterations) = match actions.split_last() {
        Some((Action::StartIteration { iter }, rest)) => {
            prop_assert_eq!(*iter, state.next_iter);
            prop_assert!(state.lanes_in_use() < lanes, "{:?}", actions);
            (true, rest)
        }
        _ => (false, actions),
    };
    let numbers: Vec<u64> = of_iterations
        .iter()
        .filter_map(|action| match action {
            Action::StartPhase { iter, .. }
            | Action::ResumePhase { iter, .. }
            | Action::FailPhase { iter, .. }
            | Action::SkipPhase { iter, .. }
            | Action::FinishIteration { iter, .. } => Some(*iter),
            _ => None,
        })
        .collect();
    // An iteration that waits for itself is left alone, and so is one that
    // would plan on or merge into a base branch known to be broken.
    let needs_the_base = |phase: Phase| matches!(phase, Phase::Plan | Phase::Feedback);
    let sound = state.base_is_sound();
    prop_assert!(sound || !start, "{:?}", actions);
    for action in of_iterations {
        if let Action::StartPhase { phase, .. } | Action::ResumePhase { phase, .. } = action {
            prop_assert!(sound || !needs_the_base(*phase), "{:?}", actions);
        }
    }
    let open: Vec<u64> = state
        .open
        .values()
        .filter(|open| !state.waits.contains_key(&open.iter))
        .filter(|open| {
            let next = Phase::ALL
                .into_iter()
                .find(|phase| !open.phase(*phase).is_settled());
            sound || numbers.contains(&open.iter) || !next.is_some_and(needs_the_base)
        })
        .map(|open| open.iter)
        .collect();
    prop_assert_eq!(&numbers, &open, "{:?}", actions);
    prop_assert_eq!(numbers.len(), of_iterations.len(), "{:?}", actions);
    // A full campaign does not start more, and neither does it sit idle.
    prop_assert!(start || !open.is_empty());
    Ok(())
}

fn simulate(choices: &[u8], policy: Policy) -> Result<CampaignState, TestCaseError> {
    let mut state = created();
    let mut now = T0;
    let mut phase_actions: std::collections::BTreeMap<u64, u32> = std::collections::BTreeMap::new();
    let lanes = usize::try_from(policy.lanes.max(1)).unwrap_or(usize::MAX);
    // I13 in miniature: each phase may be acted on at most this many times.
    let phase_action_limit = 4 * (policy.max_phase_attempts + 1);

    let record = |state: &mut CampaignState, now: Timestamp, event: Event| {
        state
            .apply(now, &event)
            .map_err(|error| TestCaseError::fail(format!("{event:?} was rejected: {error}")))
    };

    if policy.lanes > 1 {
        let lanes = policy.lanes;
        record(&mut state, now, Event::LanesSet { lanes })?;
    }

    for &choice in choices {
        // An operator pauses now and then.
        if choice % 23 == 0 && matches!(state.status, CampaignStatus::Active) {
            record(
                &mut state,
                now,
                Event::CampaignPaused {
                    reason: "operator".into(),
                },
            )?;
        }

        let actions = decide_all(&state, now, &policy);
        check_actions(&state, &actions, lanes)?;
        // With one lane there is one thing to do, and `decide` says it.
        prop_assert_eq!(&decide(&state, now, &policy), &actions[0]);
        if lanes == 1 {
            prop_assert_eq!(actions.len(), 1);
        }
        // The engine may take up any of them. Which one is up to chance.
        let action = actions[usize::from(choice / 7) % actions.len()].clone();

        // I12: a stopped campaign never proposes work.
        if !matches!(state.status, CampaignStatus::Active) {
            prop_assert!(
                matches!(action, Action::Idle { .. }),
                "{action:?} proposed while {}",
                state.status.name()
            );
        }

        match &action {
            Action::Idle {
                reason: IdleReason::NotCreated,
            } => {
                return Err(TestCaseError::fail(
                    "a created campaign reported not created",
                ));
            }
            Action::Idle { .. } => {
                // The operator comes back.
                record(&mut state, now, Event::CampaignResumed {})?;
            }
            Action::Wait {
                until: Some(deadline),
                ..
            } => now = *deadline,
            Action::Wait { until: None, .. } => {
                // The external condition is met.
                let (iter, wait) = state
                    .nearest_wait()
                    .expect("a campaign that waits has a wait");
                prop_assert_eq!(wait.until, None);
                record(&mut state, now, Event::WaitCleared { iter, change: None })?;
            }
            Action::StartWait { until, .. } => {
                // The pause after a failed iteration: it lies in the future
                // and only ever comes between iterations.
                prop_assert!(*until > now);
                prop_assert!(state.current().is_none());
                prop_assert!(state.breaker.backoff_due);
            }
            Action::Pause { .. } => {
                // Without budgets the engine pauses for one reason only: a
                // merge it could not undo. What is open beside it waits
                // to plan or to merge.
                prop_assert!(
                    state.broken_base.is_some(),
                    "a campaign without budgets and with a sound base branch was paused by the \
                     engine"
                );
                let going = state.open.values();
                for iteration in going.filter(|open| !state.waits.contains_key(&open.iter)) {
                    let plan = iteration.phase(Phase::Plan);
                    let feedback_is_next = [Phase::Plan, Phase::Build, Phase::Experiment]
                        .into_iter()
                        .all(|phase| iteration.phase(phase).is_settled());
                    prop_assert!(!plan.is_settled() || feedback_is_next);
                }
            }
            Action::Halt {
                reason:
                    HaltReason::Breaker {
                        consecutive_failures,
                    },
            } => {
                // I10: the breaker trips exactly when the streak reaches the threshold.
                let threshold = if state.breaker.probation {
                    1
                } else {
                    policy.breaker_threshold
                };
                prop_assert!(threshold > 0 && *consecutive_failures >= threshold);
            }
            Action::StartIteration { .. } => {
                let threshold = if state.breaker.probation {
                    1
                } else {
                    policy.breaker_threshold
                };
                prop_assert!(threshold == 0 || state.breaker.consecutive_failures < threshold);
                // Neither the pause after a failure nor a broken base
                // branch lets new work start beside what is open.
                prop_assert!(!state.breaker.backoff_due || policy.backoff == Backoff::DISABLED);
                prop_assert!(state.broken_base.is_none());
                // The engine looks at the changes of the iterations that
                // ended before it starts another. Now and then one still
                // lies with a person, and that holds the lane.
                let unseen = state
                    .undecided
                    .keys()
                    .copied()
                    .find(|iter| !state.waits.contains_key(iter));
                if choice % 5 == 0
                    && let Some(ended) = unseen
                {
                    let used = state.lanes_in_use();
                    record(
                        &mut state,
                        now,
                        Event::WaitSet {
                            until: None,
                            reason: WAIT_REVIEW.to_owned(),
                            iter: Some(ended),
                        },
                    )?;
                    prop_assert_eq!(state.lanes_in_use(), used + 1);
                    continue;
                }
            }
            // Going on with a suspended phase is not counted: nothing died,
            // and what bounds it is the thing it waited for.
            Action::ResumePhase {
                continued: true, ..
            } => {}
            Action::StartPhase { iter, .. }
            | Action::ResumePhase { iter, .. }
            | Action::FailPhase { iter, .. }
            | Action::SkipPhase { iter, .. } => {
                let count = phase_actions.entry(*iter).or_insert(0);
                *count += 1;
                prop_assert!(
                    *count <= phase_action_limit,
                    "an iteration needed more than {phase_action_limit} phase actions"
                );
            }
            _ => {}
        }

        // Whatever `decide` proposes must be a legal transition.
        if let Some(event) = action.event() {
            record(&mut state, now, event)?;
        }
        check_invariants(&state)?;
        prop_assert!(
            state.lanes_in_use() <= lanes,
            "{} lanes of {lanes} are in use",
            state.lanes_in_use()
        );

        // The phase "runs" and something happens to it.
        if let Action::StartPhase { iter, phase } | Action::ResumePhase { iter, phase, .. } = action
        {
            match choice % 7 {
                // The engine dies. The phase keeps its start record only.
                0 => {}
                // The engine dies after announcing a step.
                1 => {
                    record(
                        &mut state,
                        now,
                        Event::StepIntent {
                            iter,
                            key: format!("{phase}.effect"),
                            detail: Value::Null,
                        },
                    )?;
                }
                // The agent hits a rate limit; the engine records a wait,
                // lets go of the phase and exits. Now and then it dies
                // between the two records.
                2 => {
                    let until = now.checked_add(Duration::from_secs(u64::from(choice)));
                    record(
                        &mut state,
                        now,
                        Event::WaitSet {
                            until,
                            reason: "rate_limit".into(),
                            // Mostly the iteration waits, and sometimes
                            // the whole campaign has to.
                            iter: (choice % 4 != 0).then_some(iter),
                        },
                    )?;
                    if choice % 3 != 0 {
                        record(
                            &mut state,
                            now,
                            Event::PhaseSuspended {
                                iter,
                                phase,
                                reason: "rate_limit".into(),
                            },
                        )?;
                    }
                }
                // The phase fails.
                3 => {
                    record(
                        &mut state,
                        now,
                        Event::PhaseFinished {
                            iter,
                            phase,
                            outcome: PhaseOutcome::Failed {
                                reason: FailureKind::GateFailed,
                                detail: String::new(),
                            },
                        },
                    )?;
                }
                // The phase passes, with a confirmed step along the way.
                _ => {
                    let key = format!("{phase}.effect");
                    let already_done = state
                        .iteration(iter)
                        .and_then(|iteration| iteration.steps.get(&key))
                        .is_some_and(|step| matches!(step, StepState::Done { .. }));
                    if !already_done {
                        record(
                            &mut state,
                            now,
                            Event::StepIntent {
                                iter,
                                key: key.clone(),
                                detail: Value::Null,
                            },
                        )?;
                        record(
                            &mut state,
                            now,
                            Event::StepDone {
                                iter,
                                key,
                                result: Value::Null,
                            },
                        )?;
                    }
                    let undisposed = state
                        .iteration(iter)
                        .is_some_and(|iteration| iteration.disposition.is_none());
                    if phase == Phase::Feedback && undisposed {
                        let disposition = match choice % 4 {
                            0 | 1 => Some(Disposition::Merged),
                            2 => Some(Disposition::Closed),
                            _ if choice % 8 == 3 => Some(Disposition::Escalated),
                            _ if choice % 16 == 7 => Some(Disposition::Reverted),
                            _ if choice % 32 == 15 => Some(Disposition::Broken),
                            _ => None,
                        };
                        if let Some(disposition) = disposition {
                            record(&mut state, now, Event::ChangeDisposed { iter, disposition })?;
                        }
                    }
                    record(
                        &mut state,
                        now,
                        Event::PhaseFinished {
                            iter,
                            phase,
                            outcome: PhaseOutcome::Passed,
                        },
                    )?;
                }
            }
            check_invariants(&state)?;
        }
    }
    Ok(state)
}

// ---------------------------------------------------------------------------
// Arbitrary events: the state machine must reject nonsense without damage.
// ---------------------------------------------------------------------------

fn any_phase() -> impl Strategy<Value = Phase> {
    prop::sample::select(Phase::ALL.to_vec())
}

fn any_outcome() -> impl Strategy<Value = PhaseOutcome> {
    prop_oneof![
        Just(PhaseOutcome::Passed),
        Just(PhaseOutcome::Failed {
            reason: FailureKind::NoProgress,
            detail: "stuck".into(),
        }),
    ]
}

fn any_event() -> impl Strategy<Value = Event> {
    let iter = 0_u64..4;
    let attempt = 0_u32..5;
    let key = prop::sample::select(vec!["plan.a", "build.b", "feedback.c", "Bad Key", ""]);
    prop_oneof![
        Just(Event::CampaignCreated {
            name: "x".into(),
            mission: "y".into(),
        }),
        Just(Event::CampaignPaused { reason: "p".into() }),
        Just(Event::CampaignResumed {}),
        Just(Event::CampaignHalted {
            reason: HaltReason::Breaker {
                consecutive_failures: 3,
            },
        }),
        Just(Event::CampaignHalted {
            reason: HaltReason::Operator { note: "n".into() },
        }),
        iter.clone()
            .prop_map(|iter| Event::IterationStarted { iter }),
        (iter.clone(), any_phase(), attempt.clone()).prop_map(|(iter, phase, attempt)| {
            Event::PhaseStarted {
                iter,
                phase,
                attempt,
            }
        }),
        (iter.clone(), any_phase(), attempt).prop_map(|(iter, phase, attempt)| {
            Event::PhaseResumed {
                iter,
                phase,
                attempt,
                cause: "c".into(),
            }
        }),
        (iter.clone(), any_phase()).prop_map(|(iter, phase)| Event::PhaseSuspended {
            iter,
            phase,
            reason: "r".into(),
        }),
        Just(Event::CampaignAttached {
            repo: "/srv/demo.git".into(),
            base: "main".into(),
        }),
        (iter.clone(), any_phase(), any_outcome()).prop_map(|(iter, phase, outcome)| {
            Event::PhaseFinished {
                iter,
                phase,
                outcome,
            }
        }),
        (iter.clone(), any_phase()).prop_map(|(iter, phase)| Event::PhaseSkipped {
            iter,
            phase,
            reason: "r".into(),
        }),
        (iter.clone(), key.clone()).prop_map(|(iter, key)| Event::StepIntent {
            iter,
            key: key.into(),
            detail: Value::Null,
        }),
        (iter.clone(), key.clone()).prop_map(|(iter, key)| Event::StepDone {
            iter,
            key: key.into(),
            result: Value::Null,
        }),
        (iter.clone(), key).prop_map(|(iter, key)| Event::StepFailed {
            iter,
            key: key.into(),
            error: "e".into(),
        }),
        (
            iter.clone(),
            prop::sample::select(vec![
                Disposition::Merged,
                Disposition::Closed,
                Disposition::Escalated,
                Disposition::Reverted,
                Disposition::Broken,
            ])
        )
            .prop_map(|(iter, disposition)| Event::ChangeDisposed { iter, disposition }),
        (
            iter,
            prop::sample::select(vec![
                IterationOutcome::Merged,
                IterationOutcome::Rejected,
                IterationOutcome::Abandoned,
                IterationOutcome::Escalated,
                IterationOutcome::Reverted,
                IterationOutcome::Broken,
            ])
        )
            .prop_map(|(iter, outcome)| Event::IterationFinished { iter, outcome }),
        (
            prop::option::of(0_u64..4),
            prop::sample::select(vec!["w", WAIT_REVIEW])
        )
            .prop_map(|(iter, reason)| Event::WaitSet {
                until: None,
                reason: reason.into(),
                iter,
            }),
        prop::option::of(0_u64..4).prop_map(|iter| Event::WaitCleared { iter, change: None }),
        (0_u32..3).prop_map(|lanes| Event::LanesSet { lanes }),
        (0_u32..3).prop_map(|merged| Event::CampaignStalled { merged }),
        (
            prop::option::of(0_u64..4),
            prop::option::of(any_phase()),
            0_u64..3,
            0_u64..2,
        )
            .prop_map(
                |(iter, phase, cost_micros, iterations)| Event::BudgetCharged {
                    iter,
                    phase,
                    usage: Usage {
                        cost_micros,
                        iterations,
                        ..Usage::ZERO
                    },
                    estimated: false,
                    source: "s".into(),
                }
            ),
        Just(Event::WaitSet {
            until: Some(Timestamp::UNIX_EPOCH),
            reason: treadmill_core::WAIT_BACKOFF.into(),
            iter: None
        }),
        Just(Event::LedgerRepaired { dropped_bytes: 1 }),
        Just(Event::LedgerRewound {
            known_seq: 9,
            known_hash: String::new(),
            head_seq: 4,
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// `decide` only proposes legal transitions, the invariants hold after
    /// every step, and no iteration can absorb unbounded phase actions.
    #[test]
    fn the_engine_loop_never_breaks_an_invariant(
        choices in prop::collection::vec(any::<u8>(), 0..600),
        breaker_threshold in 0_u32..5,
        max_phase_attempts in 1_u32..5,
        with_backoff in any::<bool>(),
        lanes in 0_u32..5,
    ) {
        let policy = Policy {
            lanes,
            breaker_threshold,
            max_phase_attempts,
            // Half the runs pause after a failed iteration, half do not.
            backoff: if with_backoff { Policy::default().backoff } else { Backoff::DISABLED },
            ..Policy::default()
        };
        simulate(&choices, policy)?;
    }

    /// With nothing going wrong for long enough, iterations do finish.
    #[test]
    fn a_healthy_run_makes_progress(length in 40_usize..400) {
        // Choice 4 passes every phase and merges every change.
        let state = simulate(&vec![4; length], Policy::default())?;
        // One iteration takes six engine steps: start the iteration, start
        // each of the four phases, finish the iteration.
        prop_assert_eq!(state.totals.merged, (length / 6) as u64);
        prop_assert_eq!(state.totals.iterations, state.totals.merged);
    }

    /// A rejected event leaves the state untouched; an accepted one keeps the
    /// invariants. Nothing panics on arbitrary input.
    #[test]
    fn arbitrary_events_are_applied_atomically(
        events in prop::collection::vec(any_event(), 0..120),
    ) {
        let mut state = CampaignState::new();
        for event in &events {
            let before = state.clone();
            match state.apply(T0, event) {
                Ok(()) => check_invariants(&state)?,
                Err(_) => prop_assert_eq!(&state, &before, "{:?} left a trace", event),
            }
        }
        // Whatever state the sequence reached, `decide` copes with it.
        let action = decide(&state, T0, &Policy::default());
        if let Some(event) = action.event() {
            prop_assert!(
                state.apply(T0, &event).is_ok(),
                "{:?} is not applicable to a reachable state", action
            );
        }
    }

    /// Replaying the same events always produces the same state.
    #[test]
    fn replay_is_deterministic(events in prop::collection::vec(any_event(), 0..120)) {
        let fold = |events: &[Event]| {
            let mut state = CampaignState::new();
            for event in events {
                let _ = state.apply(T0, event);
            }
            state
        };
        prop_assert_eq!(fold(&events), fold(&events));
    }

    /// Text form and value agree in both directions, and text order is time order.
    #[test]
    fn timestamps_round_trip_and_sort_as_text(
        a in Timestamp::MIN.as_micros()..=Timestamp::MAX.as_micros(),
        b in Timestamp::MIN.as_micros()..=Timestamp::MAX.as_micros(),
    ) {
        let (a, b) = (
            Timestamp::from_micros(a).expect("in range"),
            Timestamp::from_micros(b).expect("in range"),
        );
        let (text_a, text_b) = (a.to_rfc3339(), b.to_rfc3339());
        prop_assert_eq!(text_a.len(), 27);
        prop_assert_eq!(Timestamp::parse_rfc3339(&text_a), Ok(a));
        prop_assert_eq!(a.cmp(&b), text_a.cmp(&text_b));
    }

    /// The parser never panics, whatever it is given.
    #[test]
    fn timestamp_parsing_never_panics(text in "\\PC{0,40}") {
        let _ = Timestamp::parse_rfc3339(&text);
    }
}
