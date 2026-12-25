//! Campaigns with several lanes.
//!
//! In most of these tests the lanes take turns in an order that a seed
//! decides, so that a failure can be looked at again. What holds for one
//! lane is checked by the same checker, record by record: it knows which
//! iteration is where. What a death leaves behind cannot be held against a
//! run without one, as it is with one lane, because the lanes go on in
//! another order afterwards. What is looked at instead is that every
//! iteration still comes to the end its script asks for, once.

use std::collections::BTreeSet;
use std::time::Duration;

use treadmill_core::{Event, FailureKind, IdleReason, IterationOutcome, Phase, WAIT_REVIEW};
use treadmill_engine::TickEnd;
use treadmill_engine::ports::{Host, Ledger};

use crate::agents::{self, Act};
use crate::{Dice, End, Run, config, drawn, steered, with_metrics, with_mirror};

/// `config` with `lanes` lanes.
fn with_lanes(config: &str, lanes: u32) -> String {
    let changed = config.replace("[loop]\n", &format!("[loop]\nlanes = {lanes}\n"));
    assert_ne!(changed, config);
    changed
}

fn plain(lanes: u32) -> String {
    with_lanes(
        &config("breaker_threshold = 0\nmax_phase_attempts = 1000", ""),
        lanes,
    )
}

/// A campaign whose lanes take turns by `seed`.
fn taking_turns(
    config: &str,
    seed: u64,
    script: impl Fn(u64) -> Act + Send + Sync + 'static,
) -> Run {
    let mut run = Run::new(config, script);
    run.options.turns = Some(seed);
    run
}

/// How the iterations up to `last` ended.
fn ends(run: &Run, last: u64) -> Vec<IterationOutcome> {
    (1..=last)
        .map(|iter| run.ledger.checker().ended[&iter])
        .collect()
}

/// Every one of the iterations was merged, once, and nothing is left.
fn all_merged_once(run: &Run, iterations: u64) {
    let last = usize::try_from(iterations).unwrap();
    assert_eq!(
        ends(run, iterations),
        vec![IterationOutcome::Merged; last],
        "{}",
        run.story(30)
    );
    run.assert_tidy();
    assert_eq!(run.sim.wrong_with_base(), None);
    let inner = run.sim.inner.borrow();
    assert_eq!(inner.audit.merges.len(), last);
    assert_eq!(inner.audit.changes_opened.len(), last);
    assert!(inner.audit.changes_opened.values().all(|count| *count == 1));
}

#[test]
fn three_lanes_work_on_three_iterations_at_a_time() {
    for seed in 0..20 {
        let mut run = taking_turns(&plain(3), seed, |_| Act::Good);
        assert_eq!(run.drive(12), End::Finished, "seed {seed}");
        all_merged_once(&run, 12);
        let checker = run.ledger.checker();
        assert_eq!(checker.most_open, 3, "seed {seed}");
        assert!(checker.most_at_work >= 2, "seed {seed}");
        assert_eq!(run.ticks, 1, "seed {seed}: one tick does it all");
    }
}

#[test]
fn the_same_turns_make_the_same_records() {
    let story = |seed| {
        let mut run = taking_turns(&plain(4), seed, drawn(7));
        run.drive(12);
        run.story(usize::MAX)
    };
    assert_eq!(story(3), story(3));
    assert_ne!(story(3), story(4));
}

#[test]
fn no_two_lanes_take_the_same_item() {
    let items: Vec<String> = (0..9).map(|number| format!("item-{number}")).collect();
    let backlog: Vec<(&str, &str, &str)> = items
        .iter()
        .map(|id| (id.as_str(), "feature", ""))
        .collect();
    for seed in 0..20 {
        // Some planners take the first item they see, whatever they are
        // told. The checker looks at what is accepted.
        let mut run = Run::with_backlog(&plain(4), &backlog, |iter| {
            if iter % 3 == 0 {
                Act::PlanHeedsOrderOnSecondTry
            } else {
                Act::Good
            }
        });
        run.options.turns = Some(seed);
        assert_eq!(run.drive(10), End::Finished, "seed {seed}");
        all_merged_once(&run, 10);
        let planned: BTreeSet<String> = (1..=10).filter_map(|iter| run.planned(iter)).collect();
        assert_eq!(planned.len(), 10, "seed {seed}: {planned:?}");
    }
}

#[test]
fn every_mixture_of_scripts_keeps_the_rules() {
    for seed in 0..60 {
        let lanes = 2 + u32::try_from(seed % 4).unwrap();
        let mut run = taking_turns(&plain(lanes), seed, drawn(seed));
        run.sim.attentive.set(seed % 2 == 0);
        assert_eq!(
            run.drive(24),
            End::Finished,
            "seed {seed}\n{}",
            run.story(30)
        );
        run.assert_tidy();
    }
}

#[test]
fn a_campaign_with_lanes_that_measures_is_steered_and_copied_keeps_the_rules() {
    for (name, config) in [
        ("measures", with_metrics()),
        ("steered", steered()),
        ("copied", with_mirror()),
    ] {
        for seed in 0..20 {
            let mut run = taking_turns(&with_lanes(&config, 3), seed, drawn(seed + 500));
            assert_eq!(
                run.drive(15),
                End::Finished,
                "{name}, seed {seed}\n{}",
                run.story(30)
            );
            run.assert_tidy();
        }
    }
}

#[test]
fn lanes_that_never_rest_still_leave_a_copy_of_the_journal_now_and_then() {
    let mut run = taking_turns(&with_lanes(&with_mirror(), 3), 8, |_| Act::Good);
    run.options.max_iterations = Some(140);
    let started = run.sim.now();
    let report = run.tick().unwrap();
    assert_eq!(report.iterations, 140);
    let hours = (run.sim.now().as_micros() - started.as_micros()) / 3_600_000_000;
    assert!(hours >= 3, "{hours} hours are too few to say");
    // The first look, the last word, and one for about every hour between.
    let pushes = i64::try_from(run.sim.inner.borrow().mirror_pushes).unwrap();
    assert!(
        (hours..=hours + 3).contains(&pushes),
        "{pushes} copies in {hours} hours"
    );
    assert!(run.ledger.checker().most_open == 3);
    all_merged_once(&run, 140);
}

#[test]
fn dying_anywhere_with_three_lanes_loses_nothing_and_does_nothing_twice() {
    let mut reference = taking_turns(&plain(3), 11, |_| Act::Good);
    assert_eq!(reference.drive(5), End::Finished);
    let points = reference.sim.faults.points();
    assert!(points > 500, "{points} points are too few");
    for point in 1..=points {
        let mut run = taking_turns(&plain(3), 11, |_| Act::Good);
        run.sim.faults.die_at(point);
        assert_eq!(run.drive(5), End::Died, "no death at point {point}");
        let died_with = run.story(6);
        run.sim.faults.revive();
        assert_eq!(
            run.drive(5),
            End::Finished,
            "after dying at point {point}\n{died_with}"
        );
        all_merged_once(&run, 5);
        // As many phases are taken over as were being worked on.
        assert!(run.ledger.checker().takeovers <= 3, "point {point}");
    }
}

#[test]
fn dying_again_and_again_with_lanes_breaks_no_rule() {
    for seed in 0..40 {
        let mut dice = Dice::new(seed + 9_000);
        let mut run = taking_turns(&plain(4), seed, drawn(seed));
        run.sim.attentive.set(seed % 2 == 1);
        let mut deaths = 0;
        loop {
            run.sim.faults.die_at(1 + dice.roll(150));
            match run.drive(16) {
                End::Died => {
                    deaths += 1;
                    run.sim.faults.revive();
                }
                End::Finished => break,
                other => panic!("seed {seed}: {other:?}\n{}", run.story(30)),
            }
        }
        assert!(deaths > 10, "seed {seed}: only {deaths} deaths");
        run.assert_tidy();
    }
}

#[test]
fn a_world_that_stumbles_breaks_no_rule_with_lanes() {
    for config in [
        plain(3),
        with_lanes(&with_metrics(), 3),
        with_lanes(&steered(), 3),
    ] {
        for seed in 0..15 {
            let mut run = taking_turns(&config, seed, drawn(seed));
            run.stumbling = true;
            run.sim.faults.stumble(seed + 77, 30);
            assert_eq!(
                run.drive(15),
                End::Finished,
                "seed {seed}\n{}",
                run.story(30)
            );
            run.sim.faults.stumble(0, 0);
            run.stumbling = false;
            assert_eq!(
                run.drive(18),
                End::Finished,
                "seed {seed}\n{}",
                run.story(30)
            );
        }
    }
}

#[test]
fn a_change_that_lies_with_a_person_keeps_one_lane_and_no_more() {
    let mut run = taking_turns(&plain(2), 5, |iter| {
        if iter == 1 {
            Act::BuildDeletesTest
        } else {
            Act::Good
        }
    });
    run.options.max_iterations = Some(6);
    // Nobody decides, and the other lane goes on.
    let report = run.tick().unwrap();
    assert_eq!(report.end, TickEnd::IterationLimit, "{}", run.story(20));
    assert_eq!(report.iterations, 6);
    let state = run.ledger.state();
    assert_eq!(state.waits[&1].reason, WAIT_REVIEW);
    assert_eq!(state.lanes_in_use(), 1);
    // Once the person has decided, the lane is free again.
    run.people_decide();
    run.sim.advance(Duration::from_secs(600));
    assert_eq!(run.drive(9), End::Finished);
    assert!(run.ledger.state().waits.is_empty());
    run.assert_tidy();
}

#[test]
fn nothing_is_built_on_a_merge_whose_undoing_lies_with_a_person() {
    // The rule is the checker's (I14). Here is what comes of it: the
    // iterations beside the broken merge are held up and not turned down.
    for seed in 0..20 {
        let mut run = taking_turns(&plain(3), seed, |iter| {
            if iter == 2 {
                Act::LandsBrokenUndoStuck
            } else {
                Act::Good
            }
        });
        assert_eq!(run.drive(8), End::Finished, "seed {seed}");
        let mut expected = vec![IterationOutcome::Merged; 8];
        expected[1] = IterationOutcome::Escalated;
        assert_eq!(ends(&run, 8), expected, "seed {seed}\n{}", run.story(40));
        assert_eq!(run.sim.wrong_with_base(), None);
    }
}

#[test]
fn a_merge_that_cannot_be_undone_stops_the_lanes_until_somebody_repairs_the_branch() {
    for seed in 0..20 {
        let mut run = taking_turns(&plain(3), seed, |iter| {
            if iter == 2 {
                Act::LandsBrokenUndoRefused
            } else {
                Act::Good
            }
        });
        assert_eq!(
            run.drive(8),
            End::Idle(IdleReason::Paused),
            "seed {seed}\n{}",
            run.story(30)
        );
        assert_eq!(run.ledger.state().broken_base, Some(2));
        let clash = agents::clashing_file(2);
        run.sim.person_prunes(|path| path != clash);
        run.resume();
        assert_eq!(run.drive(8), End::Finished, "seed {seed}");
        let mut expected = vec![IterationOutcome::Merged; 8];
        expected[1] = IterationOutcome::Broken;
        assert_eq!(ends(&run, 8), expected, "seed {seed}\n{}", run.story(40));
    }
}

#[test]
fn a_usage_limit_of_one_iteration_holds_up_no_other() {
    let mut run = taking_turns(&plain(2), 3, |iter| {
        if iter == 1 {
            Act::BuildLimitedOnce
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(5), End::Finished);
    let events = run.ledger.events.as_ref().unwrap();
    let at = |wanted: &dyn Fn(&Event) -> bool| events.iter().position(wanted).unwrap();
    let set = at(&|event| matches!(event, Event::WaitSet { iter: Some(1), .. }));
    let cleared = at(&|event| matches!(event, Event::WaitCleared { iter: Some(1) }));
    assert!(
        events[set..cleared]
            .iter()
            .any(|event| matches!(event, Event::PhaseFinished { iter: 2, .. })),
        "{}",
        run.story(80)
    );
    all_merged_once(&run, 5);
}

#[test]
fn a_pause_and_a_limit_of_time_are_heard_by_every_lane() {
    for seed in 0..20 {
        let mut run = taking_turns(&plain(3), seed, |iter| {
            if iter == 3 {
                Act::PausedDuringBuild
            } else {
                Act::Good
            }
        });
        assert_eq!(run.drive(8), End::Paused, "seed {seed}");
        // Every phase that was let go of was let go of on purpose.
        run.resume();
        run.options.time_limit = Some(Duration::from_secs(90));
        assert_eq!(run.drive(8), End::Finished, "seed {seed}");
        assert!(run.time_limits > 0, "seed {seed}");
        assert_eq!(run.ledger.checker().takeovers, 0, "seed {seed}");
        all_merged_once(&run, 8);
    }
}

#[test]
fn an_iteration_that_uses_up_its_budget_takes_nothing_from_the_others() {
    let config = with_lanes(
        &config(
            "breaker_threshold = 0",
            "[budget.iteration]\nagent_runs = 3\n",
        ),
        3,
    );
    let mut run = taking_turns(&config, 9, |iter| {
        if iter == 2 {
            Act::BuildAlwaysBroken
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(6), End::Finished);
    assert_eq!(
        run.failure(2, Phase::Build),
        Some(FailureKind::BudgetExhausted)
    );
    let merged = ends(&run, 6)
        .iter()
        .filter(|outcome| **outcome == IterationOutcome::Merged)
        .count();
    assert_eq!(merged, 5);
}

#[test]
fn the_number_of_lanes_follows_the_base_branch() {
    let before = plain(4);
    let mut run = taking_turns(&before, 2, |_| Act::Good);
    assert_eq!(run.drive(8), End::Finished);
    assert_eq!(run.ledger.checker().most_open, 4);
    run.sim
        .person_pushes("treadmill.toml", &before.replace("lanes = 4", "lanes = 1"));
    let records = run.ledger.events.as_ref().unwrap().len();
    assert_eq!(run.drive(11), End::Finished);
    assert_eq!(run.ledger.state().lanes, 1);
    let mut open = 0;
    for event in &run.ledger.events.as_ref().unwrap()[records..] {
        match event {
            Event::IterationStarted { .. } => open += 1,
            Event::IterationFinished { .. } => open -= 1,
            _ => {}
        }
        assert!(open <= 1);
    }
}

// ---------------------------------------------------------------------------
// At the same time
// ---------------------------------------------------------------------------

/// Runs three lanes that really work at the same time, with agents that
/// take a moment. Returns the most agents that were at work at once.
fn at_the_same_time(executor_keys: &str) -> u32 {
    let config = plain(3).replace(
        "argv = [\"fake-agent\"]\n",
        &format!("argv = [\"fake-agent\"]\n{executor_keys}"),
    );
    let mut run = Run::new(&config, |_| Act::Good);
    run.options.max_iterations = Some(9);
    run.sim.takes.set(Duration::from_millis(60));
    let report = run.tick().unwrap();
    assert_eq!(report.end, TickEnd::IterationLimit);
    all_merged_once(&run, 9);
    run.sim.busy.get().1
}

#[test]
fn agents_work_at_the_same_time() {
    assert!(at_the_same_time("") >= 2);
}

#[test]
fn an_executor_is_called_no_more_often_at_once_than_it_may_be() {
    assert_eq!(at_the_same_time("max_concurrent = 1\n"), 1);
}

#[test]
fn a_panic_in_a_lane_reaches_whoever_ticks() {
    let mut run = taking_turns(&plain(3), 1, |iter| {
        assert!(iter != 2, "the script of iteration 2 does not exist");
        Act::Good
    });
    run.options.max_iterations = Some(5);
    let ticked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run.tick()));
    assert!(ticked.is_err());
    // What the others did is on record, and they let go on purpose.
    let state = run.ledger.state();
    assert!(!state.open.is_empty());
}
