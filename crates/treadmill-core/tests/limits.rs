//! Property tests for everything that keeps a campaign finite below the top
//! level: budgets, the pause after failures, no-progress detection, output
//! normalization and the configuration parser.

use std::time::Duration;

use proptest::prelude::*;
use treadmill_core::{
    Action, Attempt, Backoff, BudgetPolicy, BudgetState, CampaignState, Config, DAILY_WINDOW,
    Dimension, Disposition, Event, FailureKind, Fingerprint, Limits, NoProgressPolicy, Phase,
    PhaseOutcome, Policy, Scope, Stall, Timestamp, Tracker, Usage, WAIT_DAILY_BUDGET, decide,
    detect_stall, normalize_output, parse_duration, parse_size,
};

const T0: Timestamp = Timestamp::UNIX_EPOCH;

fn after(base: Timestamp, duration: Duration) -> Timestamp {
    base.checked_add(duration)
        .expect("the simulation stays far from year 9999")
}

// ---------------------------------------------------------------------------
// Budgets: a fake engine spends at random and follows the two rules of
// docs/plan/03-loop-control.md, section 4.2: ask before every step, and cut
// the step's deadline to the time that is left.
// ---------------------------------------------------------------------------

/// The most one step can use in each dimension.
const STEP_MAX: Usage = Usage {
    wall_clock_ms: 20 * 60 * 1000,
    tokens_in: 4000,
    tokens_out: 1000,
    cost_micros: 250_000,
    agent_runs: 1,
    iterations: 0,
};

/// A tiny deterministic generator, so that one seed replays one run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % sides.max(1)
    }
}

/// Checks that no budget is overshot by more than one step, and wall-clock
/// time and the iteration count not at all.
fn check_budgets(
    state: &CampaignState,
    now: Timestamp,
    budget: &BudgetPolicy,
) -> Result<(), TestCaseError> {
    let scopes = [Scope::Total, Scope::Daily, Scope::Iteration]
        .into_iter()
        .chain(Phase::ALL.into_iter().map(Scope::Phase));
    for scope in scopes {
        let used = state.usage(scope, state.current().map(|open| open.iter), now);
        for dimension in Dimension::ALL {
            let Some(limit) = budget.limits(scope).get(dimension) else {
                continue;
            };
            let slack = match dimension {
                // Known before the step, so never overshot.
                Dimension::WallClock | Dimension::Iterations => 0,
                // Known after the step: the step that crosses the line is
                // the last one.
                _ => STEP_MAX.get(dimension) - 1,
            };
            prop_assert!(
                used.get(dimension) <= limit + slack,
                "{scope} {dimension}: used {} of {limit} (one step is at most {})",
                used.get(dimension),
                STEP_MAX.get(dimension)
            );
        }
    }
    Ok(())
}

struct BudgetRun {
    state: CampaignState,
    now: Timestamp,
    steps: u64,
}

/// Runs the engine loop for `rounds` decisions.
fn simulate_budgets(seed: u64, rounds: usize, policy: &Policy) -> Result<BudgetRun, TestCaseError> {
    let mut dice = Dice(seed);
    let mut state = CampaignState::new();
    let mut now = T0;
    let mut steps = 0_u64;
    let record = |state: &mut CampaignState, now: Timestamp, event: Event| {
        state
            .apply(now, &event)
            .map_err(|error| TestCaseError::fail(format!("{event:?} was rejected: {error}")))
    };
    record(
        &mut state,
        now,
        Event::CampaignCreated {
            name: "sim".into(),
            mission: "spend carefully".into(),
        },
    )?;

    let mut daily_wait_just_ended = false;
    for _ in 0..rounds {
        let action = decide(&state, now, policy);
        match &action {
            Action::Idle { .. } => {
                return Err(TestCaseError::fail("nobody paused this campaign"));
            }
            // The total budget is gone. That is the end of this run.
            Action::Pause { reason } => {
                prop_assert!(reason.contains("total"), "{reason}");
                break;
            }
            Action::Wait {
                until: Some(deadline),
                ..
            } => {
                now = *deadline;
                continue;
            }
            Action::Wait { until: None, .. } => {
                return Err(TestCaseError::fail(
                    "nothing sets a wait without a deadline",
                ));
            }
            Action::StartWait { until, reason } => {
                prop_assert!(*until > now);
                if reason == WAIT_DAILY_BUDGET {
                    // Waiting once must be enough: a wait that ends while the
                    // budget is still used up would spin.
                    prop_assert!(!daily_wait_just_ended, "the daily wait was too short");
                }
            }
            _ => {}
        }
        daily_wait_just_ended = matches!(action, Action::ClearWait { .. })
            && state
                .wait
                .as_ref()
                .is_some_and(|wait| wait.reason == WAIT_DAILY_BUDGET);

        if let Some(event) = action.event() {
            record(&mut state, now, event)?;
        }
        check_budgets(&state, now, &policy.budget)?;

        let (Action::StartPhase { iter, phase } | Action::ResumePhase { iter, phase, .. }) = action
        else {
            continue;
        };

        // The phase runs: a few steps, each one asked for and then paid for.
        let mut outcome = Some(PhaseOutcome::Passed);
        for _ in 0..=dice.roll(4) {
            if let Some(exhausted) = policy.budget.check(&state, now, iter, phase) {
                outcome = match exhausted.scope {
                    // The campaign as a whole has to stop or wait. The phase
                    // stays open and is taken over afterwards.
                    Scope::Total | Scope::Daily => None,
                    // Feedback ends without spending more; any other phase
                    // fails for lack of budget.
                    _ if phase == Phase::Feedback => Some(PhaseOutcome::Passed),
                    _ => Some(PhaseOutcome::Failed {
                        reason: FailureKind::BudgetExhausted,
                        detail: exhausted.to_string(),
                    }),
                };
                break;
            }

            let wanted_ms = dice.roll(STEP_MAX.wall_clock_ms + 1);
            let allowed = policy
                .budget
                .remaining_wall_clock(&state, now, iter, phase)
                .map_or(wanted_ms, |left| {
                    wanted_ms.min(u64::try_from(left.as_millis()).unwrap_or(u64::MAX))
                });
            let usage = Usage {
                wall_clock_ms: allowed,
                tokens_in: dice.roll(STEP_MAX.tokens_in + 1),
                tokens_out: dice.roll(STEP_MAX.tokens_out + 1),
                cost_micros: dice.roll(STEP_MAX.cost_micros + 1),
                agent_runs: dice.roll(STEP_MAX.agent_runs + 1),
                iterations: 0,
            };
            now = after(now, Duration::from_millis(allowed));
            record(
                &mut state,
                now,
                Event::BudgetCharged {
                    iter: Some(iter),
                    phase: Some(phase),
                    usage,
                    estimated: false,
                    source: "step".into(),
                },
            )?;
            steps += 1;
            check_budgets(&state, now, &policy.budget)?;
        }

        // Now and then a phase fails for reasons of its own.
        if outcome == Some(PhaseOutcome::Passed) && dice.roll(6) == 0 {
            outcome = Some(PhaseOutcome::Failed {
                reason: FailureKind::GateFailed,
                detail: String::new(),
            });
        }
        if let Some(outcome) = outcome {
            if phase == Phase::Feedback {
                let disposition = if dice.roll(3) == 0 {
                    Disposition::Closed
                } else {
                    Disposition::Merged
                };
                let undisposed = state
                    .current()
                    .is_some_and(|iteration| iteration.disposition.is_none());
                if undisposed {
                    record(&mut state, now, Event::ChangeDisposed { iter, disposition })?;
                }
            }
            record(
                &mut state,
                now,
                Event::PhaseFinished {
                    iter,
                    phase,
                    outcome,
                },
            )?;
        }
        check_budgets(&state, now, &policy.budget)?;
    }
    Ok(BudgetRun { state, now, steps })
}

/// Limits between "a couple of steps" and "many steps", or none.
fn any_limits(steps: std::ops::Range<u64>, iterations: bool) -> impl Strategy<Value = Limits> {
    let scaled =
        move |per_step: u64| prop::option::of(steps.clone().prop_map(move |n| n * per_step));
    (
        scaled(STEP_MAX.wall_clock_ms / 2),
        scaled((STEP_MAX.tokens_in + STEP_MAX.tokens_out) / 2),
        scaled(STEP_MAX.cost_micros / 2),
        scaled(1),
        prop::option::of(1_u64..6),
    )
        .prop_map(
            move |(wall_clock_ms, tokens, cost_micros, agent_runs, count)| Limits {
                wall_clock_ms,
                tokens,
                cost_micros,
                agent_runs,
                iterations: count.filter(|_| iterations),
            },
        )
}

fn any_budget() -> impl Strategy<Value = BudgetPolicy> {
    (
        any_limits(1..6, false),
        any_limits(1..6, false),
        any_limits(2..20, false),
        any_limits(5..60, true),
        any_limits(20..400, true),
    )
        .prop_map(|(plan, build, iteration, daily, total)| BudgetPolicy {
            phase: [plan, build, Limits::NONE, Limits::NONE],
            iteration,
            daily,
            total,
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// However the limits are set and whatever the steps cost, no budget is
    /// overshot by more than one step, and the engine never proposes a
    /// transition that the state refuses.
    #[test]
    fn a_budget_is_overshot_by_one_step_at_most(
        seed in any::<u64>(),
        budget in any_budget(),
        with_backoff in any::<bool>(),
    ) {
        let policy = Policy {
            breaker_threshold: 0,
            backoff: if with_backoff { Policy::default().backoff } else { Backoff::DISABLED },
            budget,
            ..Policy::default()
        };
        simulate_budgets(seed, 400, &policy)?;
    }

    /// A daily budget slows a campaign down; it does not stop it. Given
    /// enough rounds the campaign waits out the window and keeps finishing
    /// iterations, while never starting more of them per day than allowed.
    #[test]
    fn a_daily_budget_throttles_without_stopping(
        seed in any::<u64>(),
        per_day in 1_u64..5,
    ) {
        let policy = Policy {
            breaker_threshold: 0,
            backoff: Backoff::DISABLED,
            budget: BudgetPolicy {
                daily: Limits { iterations: Some(per_day), ..Limits::NONE },
                ..BudgetPolicy::default()
            },
            ..Policy::default()
        };
        let run = simulate_budgets(seed, 600, &policy)?;
        // Seven decisions finish an iteration; waits take three more per day.
        prop_assert!(run.state.totals.iterations >= 20, "only {} iterations", run.state.totals.iterations);
        prop_assert!(run.steps > 0);
        let days = (run.now.as_micros() / 86_400_000_000).cast_unsigned() + 1;
        prop_assert!(
            run.state.budget.total.iterations <= (days + 1) * per_day,
            "{} iterations in {days} days at {per_day} a day",
            run.state.budget.total.iterations
        );
    }

    /// The daily window remembers every charge for at least 24 hours and
    /// for at most 24 hours and five minutes.
    #[test]
    fn the_window_never_forgets_early_and_not_much_late(
        gaps in prop::collection::vec((0_u64..7200, 1_u64..1000), 1..200),
        look_ahead in 0_u64..100_000,
    ) {
        let mut state = created();
        let mut charges = Vec::new();
        let mut at = T0;
        for (gap_seconds, cost_micros) in gaps {
            at = after(at, Duration::from_secs(gap_seconds));
            charges.push((at, cost_micros));
            state.apply(at, &charge(cost_micros)).expect("a plain charge is always legal");
        }
        let budget: &BudgetState = &state.budget;
        let now = after(at, Duration::from_secs(look_ahead));
        let spent_since = |window: Duration| -> u64 {
            charges
                .iter()
                .filter(|(charged_at, _)| after(*charged_at, window) > now)
                .map(|(_, cost)| cost)
                .sum()
        };
        let measured = budget.daily(now).cost_micros;
        prop_assert!(measured >= spent_since(DAILY_WINDOW));
        prop_assert!(measured <= spent_since(DAILY_WINDOW + Duration::from_secs(300)));
        prop_assert_eq!(budget.total.cost_micros, charges.iter().map(|(_, cost)| cost).sum::<u64>());

        // The release time is exact: enough at that instant, not before.
        let limits = Limits { cost_micros: Some(measured.max(1)), ..Limits::NONE };
        if let Some(release) = budget.daily_release(&limits, &Dimension::ALL, now) {
            prop_assert!(release > now);
            prop_assert!(limits.exhausted(&budget.daily(release), &Dimension::ALL).is_none());
            let just_before = Timestamp::from_micros(release.as_micros() - 1).expect("in range");
            prop_assert!(limits.exhausted(&budget.daily(just_before), &Dimension::ALL).is_some());
        } else {
            prop_assert!(measured < limits.cost_micros.unwrap_or(0));
        }
    }

    /// The pause after a failure always lies in the upper half below a
    /// ceiling that doubles and is capped.
    #[test]
    fn the_pause_after_failures_is_bounded(
        initial_ms in 1_u64..3_600_000,
        max_ms in 1_u64..86_400_000,
        failures in 1_u32..200,
        seed in any::<u64>(),
    ) {
        let backoff = Backoff {
            initial: Duration::from_millis(initial_ms),
            max: Duration::from_millis(max_ms),
        };
        let cap = backoff.initial.max(backoff.max);
        let ceiling = backoff
            .initial
            .checked_mul(1_u32.checked_shl(failures - 1).unwrap_or(u32::MAX))
            .map_or(cap, |doubled| doubled.min(cap));
        let delay = backoff.delay(failures, seed);
        prop_assert!(delay <= ceiling, "{delay:?} above {ceiling:?}");
        prop_assert!(delay >= ceiling / 2, "{delay:?} below half of {ceiling:?}");
        prop_assert_eq!(delay, backoff.delay(failures, seed));
    }
}

fn created() -> CampaignState {
    let mut state = CampaignState::new();
    state
        .apply(
            T0,
            &Event::CampaignCreated {
                name: "w".into(),
                mission: "m".into(),
            },
        )
        .expect("creating an empty campaign always works");
    state
}

fn charge(cost_micros: u64) -> Event {
    Event::BudgetCharged {
        iter: None,
        phase: None,
        usage: Usage {
            cost_micros,
            ..Usage::ZERO
        },
        estimated: false,
        source: "t".into(),
    }
}

// ---------------------------------------------------------------------------
// No-progress detection.
// ---------------------------------------------------------------------------

fn tree(index: u8) -> Fingerprint {
    Fingerprint::of(&[[b't', index]])
}

fn failure(index: u8) -> Fingerprint {
    Fingerprint::of(&[[b'f', index]])
}

/// Attempts whose trees come from `kinds` different states and whose
/// failures never repeat, so that only the tree rules can fire.
fn attempts_over(kinds: u8, length: usize) -> impl Strategy<Value = Vec<Attempt>> {
    prop::collection::vec(0..kinds, length).prop_map(|trees| {
        trees
            .into_iter()
            .enumerate()
            .map(|(position, index)| Attempt {
                tree: tree(index),
                failure: Some(Fingerprint::of(&[position.to_le_bytes()])),
            })
            .collect()
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// An agent that moves among `kinds` versions of the tree cannot keep
    /// going: it is stopped within `kinds × unchanged_tree` attempts,
    /// whatever order it visits them in.
    #[test]
    fn a_loop_over_finitely_many_trees_is_always_stopped(
        (kinds, attempts) in (1_u8..7).prop_flat_map(|kinds| (Just(kinds), attempts_over(kinds, 40))),
        unchanged_tree in 1_u32..5,
    ) {
        let policy = NoProgressPolicy { unchanged_tree, same_failure: 0, oscillation: true };
        // The loop starts on one of the same trees.
        let stall = detect_stall(policy, tree(0), &attempts);
        let bound = u32::from(kinds) * unchanged_tree;
        prop_assert!(
            matches!(stall, Some((attempt, _)) if attempt <= bound),
            "{kinds} trees, threshold {unchanged_tree}: {stall:?}"
        );
    }

    /// Going back to a tree that was left is reported at that very attempt,
    /// unless a rule fired earlier.
    #[test]
    fn a_return_to_an_earlier_tree_is_caught_when_it_happens(
        attempts in attempts_over(6, 30),
    ) {
        let policy = NoProgressPolicy::default();
        let mut history = vec![tree(0)];
        let mut first_return = None;
        for (position, attempt) in attempts.iter().enumerate() {
            let previous = history.last().copied();
            if previous != Some(attempt.tree) && history.contains(&attempt.tree) {
                first_return = Some(u32::try_from(position + 1).expect("small"));
                break;
            }
            history.push(attempt.tree);
        }
        let stall = detect_stall(policy, tree(0), &attempts);
        if let Some(expected) = first_return {
            let Some((attempt, rule)) = stall else {
                return Err(TestCaseError::fail("the return went unnoticed"));
            };
            prop_assert!(attempt <= expected);
            if attempt == expected {
                prop_assert!(matches!(rule, Stall::Oscillation { .. }), "{rule:?}");
            }
        }
    }

    /// Attempts that always change the tree to something new and always
    /// fail differently are never called stuck.
    #[test]
    fn real_progress_is_never_stopped(length in 0_usize..200) {
        let attempts: Vec<Attempt> = (0..length)
            .map(|position| Attempt {
                tree: Fingerprint::of(&[position.to_le_bytes()]),
                failure: Some(Fingerprint::of(&[b"f".as_slice(), &position.to_le_bytes()])),
            })
            .collect();
        prop_assert_eq!(detect_stall(NoProgressPolicy::default(), tree(0), &attempts), None);
    }

    /// The tracker and the one-shot function agree, and a tracker rebuilt
    /// from the recorded attempts continues exactly like the original.
    #[test]
    fn a_rebuilt_tracker_continues_like_the_original(
        trees in prop::collection::vec(0_u8..5, 0..30),
        failures in prop::collection::vec(prop::option::of(0_u8..3), 30),
        cut in 0_usize..30,
        unchanged_tree in 0_u32..4,
        same_failure in 0_u32..4,
        oscillation in any::<bool>(),
    ) {
        let policy = NoProgressPolicy { unchanged_tree, same_failure, oscillation };
        let attempts: Vec<Attempt> = trees
            .iter()
            .zip(&failures)
            .map(|(tree_index, failure_index)| Attempt {
                tree: tree(*tree_index),
                failure: failure_index.map(failure),
            })
            .collect();

        let mut original = Tracker::new(policy, tree(0));
        let verdicts: Vec<Option<Stall>> =
            attempts.iter().map(|attempt| original.observe(attempt)).collect();
        let first = verdicts
            .iter()
            .position(Option::is_some)
            .map(|position| (u32::try_from(position + 1).expect("small"), verdicts[position].expect("is some")));
        prop_assert_eq!(detect_stall(policy, tree(0), &attempts), first);

        let cut = cut.min(attempts.len());
        let mut rebuilt = Tracker::new(policy, tree(0));
        for attempt in &attempts[..cut] {
            rebuilt.observe(attempt);
        }
        let continued: Vec<Option<Stall>> =
            attempts[cut..].iter().map(|attempt| rebuilt.observe(attempt)).collect();
        prop_assert_eq!(&continued[..], &verdicts[cut..]);
        prop_assert_eq!(rebuilt, original);
    }
}

// ---------------------------------------------------------------------------
// Output normalization.
// ---------------------------------------------------------------------------

/// A line of output with holes where a run-specific value goes.
fn any_template() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec("[a-zA-Z_:./'(){}=,-]{1,12}", 1..12)
}

/// Fills the holes between the pieces of `template` with numbers, wraps
/// some pieces in colour codes and pads with blanks.
fn render(template: &[String], numbers: &[u32], colours: &[bool], padding: &[u8]) -> String {
    let mut out = String::new();
    for (index, piece) in template.iter().enumerate() {
        let pick = |values: &[u32]| values[index % values.len()];
        out.push_str(&" ".repeat(usize::from(padding[index % padding.len()] % 4) + 1));
        if colours[index % colours.len()] {
            out.push_str("\u{1b}[1;31m");
            out.push_str(piece);
            out.push_str("\u{1b}[0m");
        } else {
            out.push_str(piece);
        }
        out.push(' ');
        out.push_str(&pick(numbers).to_string());
        out.push_str(if index % 3 == 2 { "\r\n" } else { " " });
    }
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// Normalizing is idempotent and total, and its result has none of the
    /// things it promises to remove.
    #[test]
    fn normalized_output_is_clean_and_stable(text in "\\PC{0,200}|[\\x00-\\x7f]{0,200}") {
        let once = normalize_output(&text, &[]);
        prop_assert_eq!(&normalize_output(&once, &[]), &once);
        prop_assert!(!once.chars().any(|character| character.is_control() && character != '\n'));
        for line in once.lines() {
            prop_assert!(!line.is_empty());
            prop_assert_eq!(line.trim(), line);
            prop_assert!(!line.contains("  "), "{line:?}");
        }
        prop_assert!(!once.ends_with('\n'));
    }

    /// Two runs that differ only in numbers, colours and spacing normalize
    /// to the same text.
    #[test]
    fn what_varies_between_runs_does_not_survive(
        template in any_template(),
        first in (prop::collection::vec(any::<u32>(), 1..6), prop::collection::vec(any::<bool>(), 1..6), prop::collection::vec(any::<u8>(), 1..6)),
        second in (prop::collection::vec(any::<u32>(), 1..6), prop::collection::vec(any::<bool>(), 1..6), prop::collection::vec(any::<u8>(), 1..6)),
    ) {
        let one = render(&template, &first.0, &first.1, &first.2);
        let two = render(&template, &second.0, &second.1, &second.2);
        prop_assert_eq!(normalize_output(&one, &[]), normalize_output(&two, &[]));
    }

    /// A different word is a different text: normalizing does not blur
    /// what the output says.
    #[test]
    fn different_words_stay_different(
        before in "[a-z]{1,8}",
        after in "[a-z]{1,8}",
        number in any::<u16>(),
    ) {
        prop_assume!(before != after);
        let line = |word: &str| format!("test {word} failed after {number} ms");
        prop_assert_ne!(
            normalize_output(&line(&before), &[]),
            normalize_output(&line(&after), &[])
        );
    }

    /// Replacing a root directory never panics and never invents text.
    #[test]
    fn roots_are_replaced_safely(
        text in "[a-z/. ]{0,60}",
        root in "(/[a-z]{1,3}){1,3}/?",
    ) {
        let with_root = normalize_output(&text, &[&root]);
        let without = normalize_output(&text, &[]);
        prop_assert!(with_root.len() <= without.len());
    }
}

// ---------------------------------------------------------------------------
// The configuration parser: nothing it is given makes it panic.
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn arbitrary_text_is_parsed_or_refused(text in "\\PC{0,300}") {
        let _ = Config::from_toml_str(&text);
        let _ = parse_duration(&text);
        let _ = parse_size(&text);
    }

    /// Text that is close to a real file: valid structure, arbitrary values.
    #[test]
    fn arbitrary_values_are_parsed_or_refused(
        name in "\\PC{0,20}",
        duration in "[0-9a-z .]{0,12}",
        cost in prop_oneof![
            any::<i64>().prop_map(|value| value.to_string()),
            any::<f64>().prop_map(|value| format!("{value:?}")),
            Just("nan".to_owned()),
            Just("-inf".to_owned()),
        ],
        count in any::<i64>(),
    ) {
        let text = format!(
            "version = 1\n[campaign]\nname = {name:?}\n\
             [budget.daily]\nwall_clock = {duration:?}\ncost_usd = {cost}\ntokens = {count}\n\
             [loop]\nbackoff_initial = {duration:?}\nmax_phase_attempts = {count}\n\
             [[gate]]\nname = {name:?}\nrun = {name:?}\ntimeout = {duration:?}\nretries = {count}\n"
        );
        if let Ok(config) = Config::from_toml_str(&text) {
            // Whatever was accepted is usable: no zero limits, no zero timeouts.
            let daily = config.policy.budget.limits(Scope::Daily);
            for dimension in Dimension::ALL {
                prop_assert!(daily.get(dimension) != Some(0));
            }
            prop_assert!(config.policy.max_phase_attempts >= 1);
            for gate in &config.gates {
                prop_assert!(!gate.timeout.is_zero());
                prop_assert!(!gate.run.trim().is_empty());
            }
        }
    }

    /// A duration written from parts reads back as the sum of the parts.
    #[test]
    fn durations_round_trip(hours in 0_u64..1000, minutes in 0_u64..1000, seconds in 0_u64..1000, millis in 0_u64..1000) {
        let text = format!("{hours}h{minutes}m{seconds}s{millis}ms");
        let expected = Duration::from_millis(((hours * 60 + minutes) * 60 + seconds) * 1000 + millis);
        prop_assert_eq!(parse_duration(&text), Ok(expected));
    }
}
