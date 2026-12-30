//! The engine in a world made of maps.
//!
//! Everything the engine touches is replaced here: the clock, the ledger,
//! the repository, the forge, the agents and the gates (see [`world`]). A
//! simulated iteration takes well under a millisecond, which buys three
//! kinds of test that real processes are too slow for:
//!
//! * **Every way an iteration can go**, each with what must come of it.
//! * **Dying everywhere.** A run is repeated once for every point at which
//!   the engine could be killed, and killed there. The next engine has to
//!   bring the world to exactly the state of the run that was not killed.
//! * **Long runs** with scripts drawn at random, in which the rules of the
//!   plan (docs/plan/09-testing.md, section 1) are checked on every record
//!   and every merge, and the engine must neither stand still nor grow.
//!
//! What is real in these tests is the engine: the tick, the four phase
//! runners, the state machine and the policies of `treadmill-core`.

#![allow(clippy::unwrap_used, reason = "test code")]

mod agents;
mod checks;
mod lanes;
mod shared;
mod world;

use std::fmt::Write as _;
use std::time::Duration;

use treadmill_core::{
    CampaignStatus, Config, Event, FailureKind, HaltReason, IdleReason, IterationOutcome, Phase,
    PhaseOutcome, Timestamp, WAIT_CHECKS, WAIT_ERROR, WAIT_RATE_LIMIT, WAIT_REVERT, WAIT_REVIEW,
    WAIT_STOP, waits_for_a_person,
};
use treadmill_engine::ports::{Host, Ledger};
use treadmill_engine::{EngineError, TickEnd, TickOptions, TickReport, World, tick};
use treadmill_proc::Cancel;

use agents::Act;
use world::{BASE, Files, JournalCopy, Sim, SimLedger, put};

// ---------------------------------------------------------------------------
// The campaign every test runs
// ---------------------------------------------------------------------------

/// The configuration on the base branch. `extra` is appended.
fn config(loop_keys: &str, extra: &str) -> String {
    format!(
        r#"version = 1

[campaign]
name = "sim"

[loop]
max_agent_attempts = 4
backoff_initial = "1m"
backoff_max = "8m"
{loop_keys}

[[gate]]
name = "build"
run = "refuse BROKEN; leave build.log; leave cache/objects"

[[gate]]
name = "test"
stage = "experiment"
run = "refuse FAILS_TEST; unique claims; leave test-report.xml"

[executor.fake]
kind = "command"
argv = ["fake-agent"]

[merge]
mode = "auto"
ci_timeout = "30m"

# The simulated forge has checks of its own, as GitHub does.
[forge]
kind = "github"
{extra}
"#
    )
}

/// No circuit breaker: scripts full of failures run to their end.
fn plain_config() -> String {
    config("breaker_threshold = 0", "")
}

/// [`plain_config`] for a campaign whose engine proposes the undoing of a
/// merge and leaves the merging of it to a person.
fn without_auto_revert() -> String {
    let config = plain_config();
    let with_key = config.replace(
        "mode = \"auto\"\n",
        "mode = \"auto\"\nauto_revert = false\n",
    );
    assert_ne!(with_key, config);
    with_key
}

/// [`plain_config`] with the campaign's choice about dependency files.
fn with_dependencies(choice: &str) -> String {
    let config = plain_config();
    let with_key = config.replace(
        "mode = \"auto\"\n",
        &format!("mode = \"auto\"\ndependencies = \"{choice}\"\n"),
    );
    assert_ne!(with_key, config);
    with_key
}

fn seed(config: &str) -> Files {
    let mut files = Files::new();
    put(&mut files, "treadmill.toml", config);
    put(&mut files, "README.md", "# A simulated project\n");
    put(&mut files, "src/lib.txt", agents::LIBRARY);
    put(
        &mut files,
        "tests/base_test.txt",
        "a test that was there before\n",
    );
    put(
        &mut files,
        ".treadmill/backlog/first.md",
        "+++\nid = \"first\"\ntitle = \"The first piece of work\"\nkind = \"feature\"\n\
         status = \"open\"\n+++\n\nBegin.\n",
    );
    files
}

/// Whether a warning of a tick is about the place the campaign is steered
/// from: the engine's note there could not be written, or the place could
/// not be read in a tick that had nothing to start.
fn about_steering(warning: &str) -> bool {
    warning.starts_with("the engine's note on ")
        || warning.starts_with("the place the campaign is steered from ")
}

/// How a call of [`Run::drive`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
enum End {
    /// As many iterations finished as were asked for.
    Finished,
    /// The campaign rests until a person acts.
    Idle(IdleReason),
    /// An operator's request was honoured.
    Paused,
    /// The world died.
    Died,
}

/// A world and the ledger of the campaign in it.
struct Run {
    sim: Sim,
    ledger: SimLedger,
    options: TickOptions,
    /// Whether the world fails at random, so that a tick may fail.
    stumbling: bool,
    ticks: u64,
    /// Ticks that ended because their time was up.
    time_limits: u64,
}

impl Run {
    fn new(config: &str, script: impl Fn(u64) -> Act + Send + Sync + 'static) -> Self {
        Self::build(config, script, true)
    }

    fn build(
        config: &str,
        script: impl Fn(u64) -> Act + Send + Sync + 'static,
        keep_events: bool,
    ) -> Self {
        Self::from_files(&seed(config), config, script, keep_events)
    }

    /// A campaign whose backlog holds these items beside the one every
    /// campaign starts with. An item is its identifier, its kind, and the
    /// other lines of its head.
    fn with_backlog(
        config: &str,
        items: &[(&str, &str, &str)],
        script: impl Fn(u64) -> Act + Send + Sync + 'static,
    ) -> Self {
        let mut files = seed(config);
        for (id, kind, head) in items {
            put(
                &mut files,
                &format!(".treadmill/backlog/{id}.md"),
                format!(
                    "+++\nid = \"{id}\"\ntitle = \"The work of {id}\"\nkind = \"{kind}\"\n\
                     status = \"open\"\n{head}+++\n\nDo the work of {id}.\n"
                ),
            );
        }
        Self::from_files(&files, config, script, true)
    }

    fn from_files(
        files: &Files,
        config: &str,
        script: impl Fn(u64) -> Act + Send + Sync + 'static,
        keep_events: bool,
    ) -> Self {
        let parsed = Config::from_toml_str(config).unwrap();
        let sim = Sim::new(files, &parsed, script);
        let ledger = SimLedger::new(
            sim.faults.clone(),
            sim.journal.clone(),
            sim.signals.clone(),
            parsed.policy.breaker_threshold,
            parsed.selection.item_max_attempts,
            keep_events,
        );
        Self {
            sim,
            ledger,
            options: TickOptions {
                time_limit: None,
                max_iterations: Some(1),
                turns: None,
            },
            stumbling: false,
            ticks: 0,
            time_limits: 0,
        }
    }

    fn tick(&mut self) -> Result<TickReport, EngineError> {
        let cancel = Cancel::new();
        self.ticks += 1;
        self.ledger.new_tick();
        let finished = self.finished();
        let looks = self.sim.inner.borrow().control.looks;
        let result = tick(
            World {
                host: &self.sim,
                ledger: &mut self.ledger,
                workspace: &self.sim,
                runner: &self.sim,
                forges: &self.sim,
                mirror: &self.sim,
                cancel: &cancel,
            },
            &self.options,
        );
        if self.finished() > finished {
            self.check_base();
        }
        if let Ok(report) = &result {
            self.check_mirror(report);
            self.check_note(report, looks);
        }
        result
    }

    /// The note at the place the campaign is steered from says what the
    /// engine last found there, after every tick that looked and did not
    /// say that the note could not be written. A person who gives the
    /// signal reads there whether it was taken.
    fn check_note(&self, report: &TickReport, looks_before: u64) {
        let inner = self.sim.inner.borrow();
        let control = &inner.control;
        if !control.there {
            assert!(control.notes.is_empty(), "a note without a place for it");
            return;
        }
        if control.looks == looks_before
            || report
                .warnings
                .iter()
                .any(|warning| about_steering(warning))
        {
            return;
        }
        let note = control.notes.values().next().cloned().unwrap_or_default();
        let expected = match control.seen {
            Some(true) => "**Resting.**",
            _ => "**Not held back from here.**",
        };
        assert!(
            note.contains(expected),
            "the engine last found the stop signal {:?}, and its note says:\n{note}\n{}",
            control.seen,
            self.story(10)
        );
        // A tick that ends resting for that signal found it, and a tick
        // that found it ends waiting: for the signal to go, or for the
        // person it was waiting for anyway.
        let resting = matches!(
            &report.end,
            TickEnd::Waiting { until: None, reason } if reason == WAIT_STOP
        );
        let waiting = matches!(
            &report.end,
            TickEnd::Waiting { until: None, reason } if waits_for_a_person(reason)
        );
        let found = control.seen == Some(true);
        assert!(
            (!resting || found) && (!found || waiting),
            "the engine last found the stop signal {:?}, and the tick ended {:?}\n{}",
            control.seen,
            report.end,
            self.story(10)
        );
    }

    /// I16, looked at after every tick: a campaign that keeps a copy of its
    /// journal has all of it there whenever a tick has finished an
    /// iteration and come to rest between two, unless it said that the copy
    /// could not be written or that it holds another history. (That the
    /// copy is never written in the middle of an iteration, and never by a
    /// campaign that keeps none, the world checks at the source.)
    fn check_mirror(&self, report: &TickReport) {
        let inner = self.sim.inner.borrow();
        let copy = inner.mirror.unwrap_or_default();
        let records = self.sim.journal.records.get();
        assert!(
            copy.ours <= records,
            "I16: the copy holds {} of the journal's records, and the journal has {records}",
            copy.ours
        );
        // What a tick warns of is the copy or the note at the place the
        // campaign is steered from, and the two have nothing to do with
        // each other.
        let about_the_copy: Vec<&String> = report
            .warnings
            .iter()
            .filter(|warning| !about_steering(warning))
            .collect();
        if inner.mirror_branch.is_none() {
            assert_eq!(inner.mirror, None, "a campaign without a mirror has a copy");
            assert_eq!(about_the_copy, Vec::<&String>::new());
            return;
        }
        if report.iterations > 0
            && about_the_copy.is_empty()
            && self.ledger.state().current().is_none()
            && copy.foreign == 0
        {
            assert_eq!(
                copy.ours,
                records,
                "I16: a tick finished an iteration and left the copy of the journal behind\n{}",
                self.story(10)
            );
        }
    }

    /// I14, looked at whenever an iteration has ended: the base branch
    /// passes the gates, or the iteration says that it does not and what
    /// became of that. A tick ends with the iteration it finishes, so the
    /// base branch is still as that iteration left it.
    fn check_base(&self) {
        let Some(wrong) = self.sim.wrong_with_base() else {
            return;
        };
        if self.ledger.state().lanes > 1 {
            // Several iterations may have ended since the last look, and
            // one may be in the middle of its merge.
            let state = self.ledger.state();
            let inner = self.sim.inner.borrow();
            let undoing = inner
                .remote
                .keys()
                .filter_map(|name| world::revert_of(name))
                .any(|iter| state.undecided.contains_key(&iter));
            assert!(
                state.broken_base.is_some() || undoing || self.ledger.checker().one_is_landing(),
                "I14: a base branch that fails the gates ({wrong}) is left, and nobody says \
                 so\n{}",
                self.story(30)
            );
            return;
        }
        let iter = self.finished();
        let reverting = self
            .sim
            .inner
            .borrow()
            .remote
            .contains_key(&treadmill_engine::names::revert_branch(iter));
        match self.outcomes().last() {
            // Nobody may start work on it: the campaign pauses.
            Some(IterationOutcome::Broken) => {
                assert_eq!(self.ledger.state().broken_base, Some(iter));
            }
            // The undoing is proposed, and a person has the word.
            Some(IterationOutcome::Escalated) if reverting => {}
            other => panic!(
                "I14: iteration {iter} ended {other:?} and left a base branch that fails the \
                 gates ({wrong})\n{}",
                self.story(30)
            ),
        }
    }

    fn finished(&self) -> u64 {
        self.ledger.state().totals.iterations
    }

    /// The copy of the journal at the remote.
    fn copy(&self) -> JournalCopy {
        self.sim.inner.borrow().mirror.unwrap_or_default()
    }

    /// How many records the journal holds.
    fn records(&self) -> u64 {
        self.sim.journal.records.get()
    }

    /// Ticks, as a scheduler would, until `iterations` iterations have
    /// finished or the campaign cannot go on by itself. A wait is jumped
    /// over, and a change that waits for a person gets its decision.
    fn drive(&mut self, iterations: u64) -> End {
        let limit = self.ticks + 400 * iterations + 1_000;
        loop {
            if self.ledger.state().current().is_none() && self.finished() >= iterations {
                return End::Finished;
            }
            assert!(
                self.ticks < limit,
                "the campaign does not get anywhere:\n{}",
                self.story(30)
            );
            let before = self.ledger.recorded;
            if self.options.turns.is_some() {
                // Several lanes finish several iterations in a tick.
                self.options.max_iterations = Some(iterations.saturating_sub(self.finished()));
            }
            let result = self.tick();
            if self.sim.faults.is_dead() {
                return End::Died;
            }
            let report = match result {
                Ok(report) => report,
                Err(error) => {
                    assert!(
                        self.stumbling,
                        "a tick failed in a world without faults: {error}\n{}",
                        self.story(30)
                    );
                    self.sim.advance(Duration::from_secs(60));
                    continue;
                }
            };
            // A tick that has done its iteration still writes down what
            // comes of it. Nobody has reacted to that yet.
            if self.ledger.state().current().is_none() && self.finished() >= iterations {
                return End::Finished;
            }
            match &report.end {
                TickEnd::Idle { reason } => return End::Idle(*reason),
                TickEnd::Paused { .. } => return End::Paused,
                TickEnd::Waiting {
                    until: Some(until), ..
                } => {
                    self.sim.wait_until(*until);
                    continue;
                }
                TickEnd::Waiting {
                    until: None,
                    reason,
                } => {
                    assert!(waits_for_a_person(reason), "{reason}");
                    if reason == WAIT_STOP {
                        // The person who asked the campaign to rest has
                        // seen it rest, and lets it go on.
                        self.sim.person_lets_it_go_on();
                    } else {
                        self.people_decide();
                    }
                    continue;
                }
                TickEnd::IterationLimit => continue,
                TickEnd::TimeLimit => self.time_limits += 1,
                TickEnd::Interrupted => {}
            }
            assert!(
                self.ledger.recorded > before,
                "a tick ended with {:?} and recorded nothing: the campaign stands still\n{}",
                report.end,
                self.story(30)
            );
        }
    }

    /// The people the changes lie with decide about all of them.
    fn people_decide(&self) {
        let lying = self.sim.journal.with_a_person.borrow().clone();
        for (iter, reason) in lying {
            self.sim.person_decides(iter, &reason);
        }
    }

    /// An operator resumes the campaign.
    fn resume(&mut self) {
        let now = self.sim.now();
        self.ledger.operator(now, &Event::CampaignResumed {});
        self.sim.inner.borrow_mut().stop = None;
    }

    /// A person lets an item that was set aside be planned again.
    fn release(&mut self, item: &str) {
        let now = self.sim.now();
        self.ledger.operator(
            now,
            &Event::ItemReleased {
                item: item.to_owned(),
            },
        );
    }

    /// The item of the plan an iteration accepted, if it accepted one.
    fn planned(&self, iter: u64) -> Option<String> {
        let accepted = self.step_result(iter, "plan.accept")?;
        accepted["item"].as_str().map(str::to_owned)
    }

    fn outcomes(&self) -> &[IterationOutcome] {
        &self.ledger.checker().outcomes
    }

    /// The last records, for the message of a failed assertion.
    fn story(&self, last: usize) -> String {
        let Some(events) = &self.ledger.events else {
            return String::new();
        };
        let mut text = String::new();
        for event in events.iter().skip(events.len().saturating_sub(last)) {
            let line = serde_json::to_string(event).unwrap();
            let _ = writeln!(text, "  {}", &line[..line.len().min(300)]);
        }
        text
    }

    /// Everything that must be the same whether or not an engine died on
    /// the way.
    fn picture(&self) -> String {
        let state = self.ledger.state();
        let mut text = self.sim.picture();
        let _ = writeln!(text, "status {}", state.status.name());
        let _ = writeln!(text, "totals {:?}", state.totals);
        let _ = writeln!(text, "breaker {:?}", state.breaker);
        let _ = writeln!(text, "outcomes {:?}", self.outcomes());
        text
    }

    /// What must hold whenever no iteration is open: nothing of a finished
    /// iteration is left lying around, apart from what a person still has
    /// to look at.
    fn assert_tidy(&self) {
        let inner = self.sim.inner.borrow();
        let state = self.ledger.state();
        let ended = &self.ledger.checker().ended;
        assert!(
            inner.worktrees.is_empty(),
            "working trees are left: {:?}",
            inner.worktrees.keys().collect::<Vec<_>>()
        );
        for branch in inner.remote.keys() {
            if branch == BASE {
                continue;
            }
            // The change of an iteration may be waiting for a person: the
            // one with its work, or the one that undoes its merge.
            let iter = world::iteration_of(branch)
                .or_else(|| world::revert_of(branch))
                .unwrap();
            assert!(
                state.undecided.contains_key(&iter)
                    && ended.get(&iter) == Some(&IterationOutcome::Escalated),
                "the remote still has the branch {branch}"
            );
        }
        for (iter, outcome) in ended.clone() {
            let kept = inner.local.contains_key(&iter);
            match outcome {
                // The work is in the history of the base branch.
                IterationOutcome::Merged
                | IterationOutcome::Reverted
                | IterationOutcome::Broken => {
                    assert!(!kept, "the branch of the merged iteration {iter} is left")
                }
                _ => {}
            }
        }
    }

    /// The reason the given phase of the last finished iteration failed
    /// with, read from the records.
    fn failure(&self, iter: u64, phase: Phase) -> Option<FailureKind> {
        self.ledger
            .events
            .as_ref()?
            .iter()
            .find_map(|event| match event {
                Event::PhaseFinished {
                    iter: of,
                    phase: which,
                    outcome: PhaseOutcome::Failed { reason, .. },
                } if *of == iter && *which == phase => Some(*reason),
                _ => None,
            })
    }

    fn step_result(&self, iter: u64, key: &str) -> Option<serde_json::Value> {
        self.ledger
            .events
            .as_ref()?
            .iter()
            .find_map(|event| match event {
                Event::StepDone {
                    iter: of,
                    key: which,
                    result,
                } if *of == iter && which == key => Some(result.clone()),
                _ => None,
            })
    }

    fn calls(&self, iter: u64, phase: Phase) -> u32 {
        self.sim
            .inner
            .borrow()
            .audit
            .agent_calls
            .get(&(iter, phase.as_str()))
            .copied()
            .unwrap_or(0)
    }
}

/// The first line in which two pictures differ, with what is around it.
fn difference(expected: &str, actual: &str) -> String {
    let (expected, actual): (Vec<&str>, Vec<&str>) =
        (expected.lines().collect(), actual.lines().collect());
    let at = expected
        .iter()
        .zip(&actual)
        .position(|(left, right)| left != right)
        .unwrap_or(expected.len().min(actual.len()));
    let around = |lines: &[&str]| {
        lines[at.saturating_sub(2)..lines.len().min(at + 3)]
            .iter()
            .map(|line| format!("    {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "line {at}\n  without dying:\n{}\n  after dying:\n{}",
        around(&expected),
        around(&actual)
    )
}

// ---------------------------------------------------------------------------
// Every way an iteration can go
// ---------------------------------------------------------------------------

/// Runs three iterations: a good one, one that goes as `act` says, and a
/// good one again, which shows that the campaign carries on.
fn around(act: Act) -> Run {
    let mut run = Run::new(
        &plain_config(),
        move |iter| {
            if iter == 2 { act } else { Act::Good }
        },
    );
    assert_eq!(run.drive(3), End::Finished, "{act:?}\n{}", run.story(40));
    assert_eq!(run.outcomes()[0], IterationOutcome::Merged, "{act:?}");
    assert_eq!(run.outcomes()[2], IterationOutcome::Merged, "{act:?}");
    run.assert_tidy();
    run
}

fn base_has(run: &Run, path: &str) -> bool {
    run.sim.base_files().contains_key(path)
}

#[test]
fn a_good_iteration_is_merged_with_its_plan_its_work_and_its_report() {
    let run = around(Act::Good);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    let base = run.sim.base_files();
    for path in [
        "src/first.txt",
        ".treadmill/iterations/000001/plan.json",
        ".treadmill/iterations/000001/plan.md",
        ".treadmill/iterations/000001/report.md",
        // The first item was done in iteration 1; the planner made new ones.
        "src/task-000002.txt",
        "src/task-000003.txt",
    ] {
        assert!(
            base.contains_key(path),
            "{path} is missing on the base branch"
        );
    }
    // Nothing a gate left behind reached the base branch.
    for path in ["build.log", "test-report.xml", "cache/objects"] {
        assert!(!base.contains_key(path), "{path} was merged");
    }
    let item = world::text(&base, ".treadmill/backlog/first.md").unwrap();
    assert!(item.contains("status = \"done\""), "{item}");

    // One call per phase, one change per iteration, one merge each.
    for iter in 1..=3 {
        for phase in [Phase::Plan, Phase::Build, Phase::Feedback] {
            assert_eq!(run.calls(iter, phase), 1, "iteration {iter}, {phase}");
        }
    }
    let inner = run.sim.inner.borrow();
    assert_eq!(inner.audit.merges.len(), 3);
    assert!(inner.audit.changes_opened.values().all(|count| *count == 1));
    assert_eq!(run.ledger.checker().highest_attempt, 1);
}

#[test]
fn a_plan_that_cannot_be_read_is_sent_back_with_what_is_wrong() {
    let run = around(Act::PlanFixedOnSecondTry);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(run.calls(2, Phase::Plan), 2);
}

#[test]
fn a_planner_that_never_writes_a_plan_costs_one_iteration() {
    let run = around(Act::PlanHopeless);
    assert_eq!(run.outcomes()[1], IterationOutcome::Abandoned);
    assert_eq!(
        run.failure(2, Phase::Plan),
        Some(FailureKind::InvalidOutput)
    );
    assert_eq!(run.calls(2, Phase::Plan), 4);
    assert_eq!(run.calls(2, Phase::Build), 0);
    // The item was not done, so the next iteration took it up again.
    assert!(base_has(&run, "src/task-000002.txt") || base_has(&run, "src/task-000003.txt"));
}

#[test]
fn a_planner_that_writes_code_is_not_accepted() {
    let run = around(Act::PlanTouchesCode);
    assert_eq!(run.outcomes()[1], IterationOutcome::Abandoned);
    assert_eq!(
        run.failure(2, Phase::Plan),
        Some(FailureKind::InvalidOutput)
    );
    assert!(!base_has(&run, "src/sneaked-in.txt"));
}

#[test]
fn a_criterion_that_is_not_met_rejects_the_change() {
    let run = around(Act::PlanWantsTheImpossible);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    assert_eq!(
        run.failure(2, Phase::Experiment),
        Some(FailureKind::AcceptanceUnmet)
    );
}

#[test]
fn a_criterion_that_is_met_before_the_work_is_sent_back_to_the_planner() {
    let run = around(Act::PlanPromisesWhatIsThere);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(run.calls(2, Phase::Plan), 2);
    let inner = run.sim.inner.borrow();
    let told = &inner.audit.prompts[&(2, "plan")];
    assert!(
        told.contains("which exists already; name a gate, or a file that the work will add"),
        "{told}"
    );
}

#[test]
fn a_builder_that_changes_nothing_is_stopped_early() {
    let run = around(Act::BuildNothing);
    assert_eq!(run.outcomes()[1], IterationOutcome::Abandoned);
    assert_eq!(run.failure(2, Phase::Build), Some(FailureKind::NoProgress));
    // Two attempts that change nothing are enough; four were allowed.
    assert_eq!(run.calls(2, Phase::Build), 2);
}

#[test]
fn a_builder_that_goes_back_and_forth_is_stopped_early() {
    let run = around(Act::BuildFlipFlop);
    assert_eq!(run.outcomes()[1], IterationOutcome::Abandoned);
    assert_eq!(run.failure(2, Phase::Build), Some(FailureKind::NoProgress));
    assert_eq!(run.calls(2, Phase::Build), 3);
}

#[test]
fn a_builder_that_fails_the_same_way_every_time_is_stopped_early() {
    let run = around(Act::BuildAlwaysBroken);
    assert_eq!(run.outcomes()[1], IterationOutcome::Abandoned);
    assert_eq!(run.failure(2, Phase::Build), Some(FailureKind::NoProgress));
    assert_eq!(run.calls(2, Phase::Build), 3);
    // Nothing was pushed, and no change was opened.
    assert!(
        !run.sim
            .inner
            .borrow()
            .audit
            .changes_opened
            .contains_key("treadmill/i000002")
    );
}

#[test]
fn a_second_attempt_can_finish_what_the_first_left_half_done() {
    let run = around(Act::BuildFixedOnSecondTry);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(run.calls(2, Phase::Build), 2);
    // What the gates left behind after the first attempt is not part of
    // what the second attempt built.
    assert!(!base_has(&run, "build.log"));
}

#[test]
fn a_builder_that_only_moves_things_about_is_sent_back() {
    let run = around(Act::BuildShufflesFirst);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(run.calls(2, Phase::Build), 3);
    let told = |attempt: u32| {
        let judged = run
            .step_result(2, &format!("build.check.{attempt}"))
            .unwrap();
        judged["summary"].as_str().unwrap_or_default().to_owned()
    };
    assert!(told(1).contains("blank lines"), "{}", told(1));
    assert!(told(2).contains("another name"), "{}", told(2));
    assert!(!base_has(&run, "src/library.txt"));
}

#[test]
fn moving_things_about_is_what_some_kinds_of_work_are() {
    let refactor = [("tidy", "refactor", "priority = 1\n")];
    let mut run = Run::with_backlog(&plain_config(), &refactor, |iter| {
        if iter == 1 {
            Act::BuildShufflesFirst
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(1), End::Finished);
    assert_eq!(run.planned(1).as_deref(), Some("tidy"));
    // The first attempt is taken as it is. That the plan asked for a file
    // too is for its criteria to say.
    assert_eq!(run.calls(1, Phase::Build), 1);
}

#[test]
fn a_new_item_does_not_repeat_one_that_is_there() {
    let mut run = around(Act::PlanRepeatsAnItem);
    assert_eq!(run.calls(2, Phase::Plan), 2);
    assert_eq!(run.planned(2).as_deref(), Some("task-000002"));
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    // What the first call wrote is still in the backlog. It says that it
    // is not to be done, and nobody takes it up.
    let again = ".treadmill/backlog/again-000002.md";
    let left = String::from_utf8_lossy(&run.sim.base_files()[again].bytes).into_owned();
    assert!(left.contains("status = \"dropped\""), "{left}");
    let tidied = run.step_result(2, "feedback.report").unwrap();
    assert_eq!(tidied["repeated"], serde_json::json!([again]));
    assert_eq!(run.drive(4), End::Finished);
    assert_eq!(run.planned(3).as_deref(), Some("task-000003"));
    assert_eq!(run.planned(4).as_deref(), Some("task-000004"));
}

#[test]
fn work_that_fails_the_slow_gate_is_rejected_and_its_change_closed() {
    let run = around(Act::BuildFailsExperiment);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    assert_eq!(
        run.failure(2, Phase::Experiment),
        Some(FailureKind::GateFailed)
    );
    let inner = run.sim.inner.borrow();
    assert_eq!(
        inner.audit.changes_closed.get("treadmill/i000002"),
        Some(&1)
    );
    // The work stays on the local branch for whoever wants to look.
    assert!(inner.local.contains_key(&2));
}

#[test]
fn a_change_to_a_protected_path_is_left_to_a_person() {
    let run = around(Act::BuildTouchesProtected);
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    // The person turned it down, and the next iteration went ahead.
    assert!(!base_has(&run, ".github/workflows/ci.yml"));
}

#[test]
fn a_change_of_dependencies_is_left_to_a_person_unless_the_campaign_says_otherwise() {
    let run = around(Act::BuildAddsDependency);
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    assert_eq!(
        run.step_result(2, "feedback.policy.1").unwrap()["decision"],
        "escalate"
    );
    assert_eq!(
        run.step_result(2, "feedback.comment").unwrap()["reason"],
        format!(
            "it changes what the project depends on: {}",
            agents::DEPENDENCY_FILE
        )
    );
    // The person turned it down, and the next iteration went ahead.
    assert!(!base_has(&run, agents::DEPENDENCY_FILE));
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
}

/// Runs three iterations, the second of which adds a dependency, in a
/// campaign that made `choice` about dependency files.
fn adding_a_dependency_where_they_are(choice: &str) -> Run {
    let mut run = Run::new(&with_dependencies(choice), |iter| {
        if iter == 2 {
            Act::BuildAddsDependency
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(40));
    run.assert_tidy();
    run
}

#[test]
fn a_campaign_that_takes_no_dependencies_closes_a_change_of_them() {
    let run = adding_a_dependency_where_they_are("deny");
    assert_eq!(
        run.outcomes(),
        [
            IterationOutcome::Merged,
            IterationOutcome::Rejected,
            IterationOutcome::Merged
        ]
    );
    // The policy's answer is on record with its reason, and the change is
    // closed with it: nobody is asked.
    let policy = run.step_result(2, "feedback.policy.1").unwrap();
    assert_eq!(policy["decision"], "reject");
    assert_eq!(
        run.step_result(2, "feedback.close").unwrap()["reason"],
        format!(
            "the campaign does not take a change like this: it changes what the project depends \
             on: {}",
            agents::DEPENDENCY_FILE
        )
    );
    assert!(run.step_result(2, "feedback.comment").is_none());
    let inner = run.sim.inner.borrow();
    assert_eq!(
        inner.audit.changes_closed.get("treadmill/i000002"),
        Some(&1)
    );
    assert_eq!(inner.audit.merges.len(), 2);
    // The planner and the builder had been told.
    for phase in ["plan", "build"] {
        let prompt = &inner.audit.prompts[&(2, phase)];
        assert!(
            prompt.contains("the change is closed unmerged, whoever looks at it"),
            "{phase}: {prompt}"
        );
    }
    drop(inner);
    assert!(!base_has(&run, agents::DEPENDENCY_FILE));
    assert!(!base_has(&run, &agents::work_file("task-000002")));
}

#[test]
fn a_campaign_that_allows_dependencies_merges_a_change_of_them() {
    let run = adding_a_dependency_where_they_are("allow");
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    assert_eq!(
        run.step_result(2, "feedback.policy.1").unwrap()["decision"],
        "merge"
    );
    assert!(base_has(&run, agents::DEPENDENCY_FILE));
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 3);
}

#[test]
fn a_change_that_deletes_a_test_is_left_to_a_person() {
    let run = around(Act::BuildDeletesTest);
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    // The person merged it by hand; the engine noticed and went on from
    // the new base.
    assert!(!base_has(&run, "tests/base_test.txt"));
    assert!(base_has(&run, "src/task-000002.txt"));
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
}

#[test]
fn something_shaped_like_a_credential_never_leaves_the_machine() {
    let run = around(Act::BuildLeaksSecret);
    assert_eq!(run.outcomes()[1], IterationOutcome::Abandoned);
    assert_eq!(run.failure(2, Phase::Build), Some(FailureKind::SecretFound));
    let inner = run.sim.inner.borrow();
    assert!(!inner.audit.changes_opened.contains_key("treadmill/i000002"));
    // Not even the local branch is kept.
    assert!(!inner.local.contains_key(&2));
    // And the record of the finding does not repeat what was found.
    let events = serde_json::to_string(run.ledger.events.as_ref().unwrap()).unwrap();
    assert!(!events.contains(&agents::token()));
    assert!(events.contains("github-token"));
}

#[test]
fn a_usage_limit_is_waited_out_and_the_same_call_made_again() {
    let run = around(Act::BuildLimitedOnce);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(run.calls(2, Phase::Build), 2);
    // Waiting is not a new attempt of the phase.
    assert_eq!(run.ledger.checker().highest_attempt, 1);
    assert_eq!(run.ledger.checker().suspensions, 1);
}

#[test]
fn a_model_server_that_is_away_is_waited_for_and_costs_nothing_but_time() {
    let run = around(Act::BuildServerAway);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    // Eight calls found nobody and the ninth did the work, as the first
    // attempt at it.
    assert_eq!(run.calls(2, Phase::Build), 9);
    assert!(run.step_result(2, "build.agent.2").is_none());
    assert_eq!(run.ledger.checker().highest_attempt, 1);
    let events = run.ledger.events.as_ref().unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::StepFailed { .. }))
    );
    let waits = events
        .iter()
        .filter(|event| matches!(event, Event::WaitSet { reason, .. } if reason == WAIT_ERROR))
        .count();
    assert_eq!(waits, 8);
}

#[test]
fn a_model_server_that_keeps_breaking_off_is_given_up_after_a_while() {
    let run = around(Act::BuildServerBreaksOff);
    assert_eq!(run.outcomes()[1], IterationOutcome::Abandoned);
    assert_eq!(
        run.failure(2, Phase::Build),
        Some(FailureKind::ExecutorError)
    );
    assert_eq!(run.calls(2, Phase::Build), 5);
}

#[test]
fn an_agent_that_cannot_be_started_is_tried_again_later() {
    let run = around(Act::BuildCannotStartOnce);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(run.ledger.checker().highest_attempt, 1);
    let failed = run
        .ledger
        .events
        .as_ref()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, Event::StepFailed { .. }))
        .count();
    assert_eq!(failed, 1);
    // The program repeated the key it was given. The record of the failure
    // says that something was taken out, and not what (I17 looks at every
    // record of every run for the key itself).
    let events = serde_json::to_string(run.ledger.events.as_ref().unwrap()).unwrap();
    assert!(!events.contains(&agents::token()));
    assert!(events.contains(treadmill_core::REMOVED_SECRET));
}

#[test]
fn the_engine_writes_the_report_when_no_agent_does() {
    for act in [Act::FeedbackSilent, Act::FeedbackLimited] {
        let run = around(act);
        assert_eq!(run.outcomes()[1], IterationOutcome::Merged, "{act:?}");
        let report = world::text(
            &run.sim.base_files(),
            ".treadmill/iterations/000002/report.md",
        )
        .unwrap();
        assert!(report.contains("The engine wrote this report"), "{report}");
    }
}

#[test]
fn code_changed_after_the_experiment_is_judged_again_before_it_is_merged() {
    let run = around(Act::FeedbackTouchesCode);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert!(run.step_result(2, "feedback.gates.1").is_some());
    let work = world::text(&run.sim.base_files(), "src/task-000002.txt").unwrap();
    assert!(work.ends_with("polished\n"));
    // A good iteration needs no second judgement: only its books changed.
    assert!(run.step_result(1, "feedback.gates.1").is_none());
}

#[test]
fn code_broken_after_the_experiment_is_not_merged() {
    let run = around(Act::FeedbackBreaksCode);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    assert!(
        !base_has(&run, "src/task-000002.txt") || {
            let work = world::text(&run.sim.base_files(), "src/task-000002.txt").unwrap();
            !work.contains("BROKEN")
        }
    );
}

#[test]
fn a_report_with_something_shaped_like_a_credential_closes_the_change() {
    let run = around(Act::FeedbackLeaksSecret);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    let inner = run.sim.inner.borrow();
    assert!(!inner.local.contains_key(&2));
    assert!(!inner.remote.contains_key("treadmill/i000002"));
}

#[test]
fn work_removed_after_the_experiment_is_not_merged() {
    let run = around(Act::FeedbackRemovesWork);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    // The gates had nothing against the final commit; the plan had.
    let judged = run.step_result(2, "feedback.gates.1").unwrap();
    assert_eq!(judged["verdict"], "pass");
    assert_eq!(judged["unmet"], 1);
    let closed = run.step_result(2, "feedback.close").unwrap();
    assert!(
        closed["reason"]
            .as_str()
            .unwrap()
            .contains("acceptance criteria are not met on the final commit"),
        "{closed}"
    );
    assert!(!base_has(&run, "src/task-000002.txt"));
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
}

#[test]
fn a_base_branch_that_moved_is_taken_in_and_judged_again() {
    let run = around(Act::BaseMoves);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(
        run.step_result(2, "feedback.merge.1").unwrap()["result"],
        "behind"
    );
    assert_eq!(
        run.step_result(2, "feedback.merge.2").unwrap()["result"],
        "merged"
    );
    assert!(run.step_result(2, "feedback.gates.2").is_some());
    assert!(base_has(&run, "docs/elsewhere.md"));
    assert!(base_has(&run, "src/task-000002.txt"));
}

#[test]
fn a_change_that_conflicts_with_the_base_branch_is_closed() {
    let run = around(Act::BaseConflicts);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    let work = world::text(&run.sim.base_files(), "src/task-000002.txt").unwrap();
    assert_eq!(work, "somebody else got here first\n");
}

#[test]
fn a_change_a_person_holds_is_not_merged() {
    let run = around(Act::Held);
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
}

#[test]
fn a_hold_placed_while_a_merge_waits_to_be_tried_again_is_kept() {
    let run = around(Act::HeldWhileMergeWaits);
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    // The policy had let the change through before anybody held it.
    assert_eq!(
        run.step_result(2, "feedback.policy.1").unwrap()["decision"],
        "merge"
    );
    assert_eq!(
        run.step_result(2, "feedback.merge.1").unwrap()["result"],
        "held"
    );
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
}

#[test]
fn a_merge_that_breaks_the_base_branch_is_undone() {
    let run = around(Act::LandsBroken);
    assert_eq!(run.outcomes()[1], IterationOutcome::Reverted);

    // The gates had passed on the change, and the forge was asked to merge
    // exactly that. What it put on the base branch was something else.
    assert_eq!(
        run.step_result(2, "feedback.merge.1").unwrap()["result"],
        "merged"
    );
    let verified = run.step_result(2, "feedback.verify").unwrap();
    assert_eq!(verified["result"], "failed");
    assert_eq!(verified["failed"], serde_json::json!(["test"]));
    assert_eq!(
        run.step_result(2, "feedback.revert.push").unwrap()["result"],
        "pushed"
    );
    assert_eq!(
        run.step_result(2, "feedback.revert.checks").unwrap()["state"],
        "passed"
    );
    let undone = run.step_result(2, "feedback.revert.merge").unwrap();
    assert_eq!(undone["result"], "merged");
    assert_eq!(
        undone["reason"],
        "the merge was undone: the gates did not pass on the base branch with the merged change \
         (- `build`: passed; - `test`: FAILED (exited with code 1))"
    );

    // What the other person pushed is there, and the work is not: the
    // base branch holds what it held before the merge, and what came after.
    assert!(base_has(&run, &agents::clashing_file(2)));
    assert!(!base_has(&run, &agents::work_file("task-000002")));
    assert!(!base_has(&run, ".treadmill/iterations/000002/plan.json"));
    assert!(base_has(&run, &agents::work_file("task-000003")));
    assert_eq!(run.sim.wrong_with_base(), None);

    // Two changes, and both merged: the work and its undoing. A merge that
    // was undone is a failed iteration.
    let inner = run.sim.inner.borrow();
    let merged: Vec<&str> = inner
        .audit
        .merges
        .iter()
        .map(|merge| merge.head_branch.as_str())
        .collect();
    assert_eq!(
        merged,
        [
            "treadmill/i000001",
            "treadmill/i000002",
            "treadmill/revert-i000002",
            "treadmill/i000003"
        ]
    );
    assert_eq!(inner.audit.changes_opened["treadmill/revert-i000002"], 1);
    let totals = run.ledger.state().totals;
    assert_eq!((totals.merged, totals.reverted), (2, 1));
    assert_eq!(run.ledger.state().broken_base, None);

    // An iteration whose merge holds what was judged runs no gates for it.
    assert_eq!(
        run.step_result(1, "feedback.verify").unwrap()["result"],
        "judged"
    );
    assert!(run.step_result(1, "feedback.revert.push").is_none());
}

#[test]
fn a_merge_whose_answer_was_lost_is_looked_at_and_undone_like_any_other() {
    // The forge merged, and the engine was told that the request failed.
    // When it asks again, the change shows as merged: by the engine's own
    // request, which it has on record as begun. Taking that for a person's
    // merge would end the iteration without the look at the base branch.
    let run = around(Act::LandsBrokenAnswerLost);
    let told_it_failed = run.ledger.events.as_ref().unwrap().iter().any(|event| {
        matches!(
            event,
            Event::StepFailed { iter: 2, key, error }
                if key == "feedback.merge.1" && error.contains("the answer of the forge")
        )
    });
    assert!(told_it_failed, "{}", run.story(80));
    assert_eq!(run.outcomes()[1], IterationOutcome::Reverted);
    assert_eq!(
        run.step_result(2, "feedback.merge.1").unwrap()["result"],
        "merged"
    );
    assert_eq!(
        run.step_result(2, "feedback.verify").unwrap()["result"],
        "failed"
    );
    assert_eq!(
        run.step_result(2, "feedback.revert.merge").unwrap()["result"],
        "merged"
    );
    assert!(!base_has(&run, &agents::work_file("task-000002")));
    assert_eq!(run.sim.wrong_with_base(), None);
    // One request reached the forge and merged; the second found that out.
    let inner = run.sim.inner.borrow();
    let merges = |branch: &str| {
        inner
            .audit
            .merges
            .iter()
            .filter(|merge| merge.head_branch == branch)
            .count()
    };
    assert_eq!(merges("treadmill/i000002"), 1);
    assert_eq!(merges("treadmill/revert-i000002"), 1);
}

#[test]
fn the_undoing_of_a_merge_waits_for_a_person_when_the_engine_may_not_merge_it() {
    let mut run = Run::new(&without_auto_revert(), |iter| {
        if iter == 2 {
            Act::LandsBroken
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(2), End::Finished, "{}", run.story(40));
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    let reason = run.step_result(2, "feedback.comment").unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        reason.starts_with(
            "the change that undoes the merge is left for a person: merge.auto_revert is off; \
             the gates did not pass on the base branch with the merged change"
        ),
        "{reason}"
    );
    assert!(run.step_result(2, "feedback.revert.merge").is_none());
    // The base branch is as the merge left it, and the undoing is proposed
    // and open. Nothing else of the iteration is left.
    assert!(run.sim.wrong_with_base().is_some());
    run.assert_tidy();
    {
        let inner = run.sim.inner.borrow();
        assert!(inner.remote.contains_key("treadmill/revert-i000002"));
        assert!(!inner.remote.contains_key("treadmill/i000002"));
        assert!(!inner.local.contains_key(&2));
    }

    // No iteration starts while that change is open.
    for _ in 0..3 {
        let end = run.tick().unwrap().end;
        assert!(
            matches!(&end, TickEnd::Waiting { until: None, reason } if reason == WAIT_REVERT),
            "{end:?}"
        );
        assert_eq!(run.finished(), 2);
        run.sim.advance(Duration::from_secs(600));
    }

    // The person merges it, and the campaign goes on from a base branch
    // that passes the gates again.
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(40));
    assert_eq!(run.outcomes()[2], IterationOutcome::Merged);
    assert_eq!(run.sim.wrong_with_base(), None);
    assert!(!base_has(&run, &agents::work_file("task-000002")));
    run.assert_tidy();
}

#[test]
fn a_merge_that_cannot_be_undone_pauses_the_campaign_until_the_base_branch_is_repaired() {
    let mut run = Run::new(&plain_config(), |iter| {
        if iter == 2 {
            Act::LandsBrokenThenMoves
        } else {
            Act::Good
        }
    });
    // The engine pauses the campaign by itself; no operator asked.
    assert_eq!(
        run.drive(3),
        End::Idle(IdleReason::Paused),
        "{}",
        run.story(40)
    );
    assert_eq!(
        run.outcomes(),
        [IterationOutcome::Merged, IterationOutcome::Broken]
    );
    // Somebody had built on the merge before the engine could undo it, so
    // it undid nothing and said so on the change.
    let pushed = run.step_result(2, "feedback.revert.push").unwrap();
    assert_eq!(pushed["result"], "moved");
    assert!(run.step_result(2, "feedback.revert.change").is_none());
    let reason = run.step_result(2, "feedback.comment").unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        reason.starts_with(
            "the merge was not undone: the base branch has moved on since the merge, and \
             putting back what was there before the merge would undo that as well; the gates \
             did not pass on the base branch with the merged change"
        ),
        "{reason}"
    );
    assert!(base_has(&run, "docs/after-2.md"));
    assert!(base_has(&run, &agents::work_file("task-000002")));
    assert!(run.sim.wrong_with_base().is_some());
    run.assert_tidy();
    match &run.ledger.state().status {
        CampaignStatus::Paused { reason, .. } => assert!(
            reason.starts_with("the merge of iteration 2 left the base branch failing the gates"),
            "{reason}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(run.ledger.state().broken_base, Some(2));
    assert_eq!(run.ledger.state().totals.broken, 1);

    // A paused campaign does nothing, however often it is ticked.
    let recorded = run.ledger.recorded;
    assert_eq!(run.drive(3), End::Idle(IdleReason::Paused));
    assert_eq!(run.ledger.recorded, recorded);

    // A person repairs the base branch and resumes the campaign.
    let clash = agents::clashing_file(2);
    run.sim.person_prunes(|path| path != clash);
    assert_eq!(run.sim.wrong_with_base(), None);
    run.resume();
    assert_eq!(run.ledger.state().broken_base, None);
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(40));
    assert_eq!(run.outcomes()[2], IterationOutcome::Merged);
    run.assert_tidy();
}

#[test]
fn a_merge_whose_undoing_fails_for_good_pauses_the_campaign() {
    let mut run = Run::new(&plain_config(), |iter| {
        if iter == 2 {
            Act::LandsBrokenUndoRefused
        } else {
            Act::Good
        }
    });
    assert_eq!(
        run.drive(3),
        End::Idle(IdleReason::Paused),
        "{}",
        run.story(40)
    );
    // The gates failed on what the merge left, and the step that pushes
    // the undoing failed as often as a step may. The iteration does not
    // end as one that left the base branch alone.
    assert_eq!(
        run.outcomes(),
        [IterationOutcome::Merged, IterationOutcome::Broken]
    );
    assert_eq!(
        run.step_result(2, "feedback.verify").unwrap()["result"],
        "failed"
    );
    assert!(run.step_result(2, "feedback.revert.push").is_none());
    let gave_up = run.step_result(2, "feedback.gave_up").unwrap();
    assert_eq!(gave_up["result"], "broken");
    assert_eq!(
        gave_up["reason"],
        "the step feedback.revert.push kept failing, last with: the remote refused the \
         branch that undoes the merge"
    );
    let reason = run.step_result(2, "feedback.comment").unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        reason.starts_with(
            "the merge was not undone: the engine could not finish what follows a merge (the \
             step feedback.revert.push kept failing, last with: the remote refused the branch \
             that undoes the merge); the gates did not pass on the base branch with the merged \
             change"
        ),
        "{reason}"
    );
    // The phase came to its end all the same, and cleared up.
    assert_eq!(run.failure(2, Phase::Feedback), None);
    assert!(run.sim.wrong_with_base().is_some());
    run.assert_tidy();
    assert_eq!(run.ledger.state().broken_base, Some(2));
    assert_eq!(run.ledger.state().totals.broken, 1);

    // A person repairs the base branch and resumes the campaign.
    let clash = agents::clashing_file(2);
    run.sim.person_prunes(|path| path != clash);
    run.resume();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(40));
    assert_eq!(run.outcomes()[2], IterationOutcome::Merged);
    run.assert_tidy();
}

#[test]
fn an_undoing_the_forge_fails_to_merge_is_left_to_a_person() {
    let mut run = Run::new(&plain_config(), |iter| {
        if iter == 2 {
            Act::LandsBrokenUndoStuck
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(2), End::Finished, "{}", run.story(40));
    // The undoing was pushed and proposed, and its merge failed as often
    // as a step may. That far the records go, so a person has the word.
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    assert!(run.step_result(2, "feedback.revert.change").is_some());
    assert!(run.step_result(2, "feedback.revert.merge").is_none());
    assert_eq!(
        run.step_result(2, "feedback.gave_up").unwrap()["result"],
        "escalated"
    );
    let reason = run.step_result(2, "feedback.comment").unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        reason.starts_with(
            "the change that undoes the merge is left for a person: the engine could not \
             finish what follows a merge (the step feedback.revert.merge kept failing, last \
             with:"
        ),
        "{reason}"
    );
    assert_eq!(run.failure(2, Phase::Feedback), None);
    assert!(run.sim.wrong_with_base().is_some());
    run.assert_tidy();
    assert!(
        run.sim
            .inner
            .borrow()
            .remote
            .contains_key("treadmill/revert-i000002")
    );

    // No iteration starts until the person has merged it.
    let end = run.tick().unwrap().end;
    assert!(
        matches!(&end, TickEnd::Waiting { until: None, reason } if reason == WAIT_REVERT),
        "{end:?}"
    );
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(40));
    assert_eq!(run.outcomes()[2], IterationOutcome::Merged);
    assert_eq!(run.sim.wrong_with_base(), None);
    run.assert_tidy();
}

#[test]
fn a_merge_the_engine_dies_looking_at_every_time_pauses_the_campaign() {
    let mut run = Run::new(&plain_config(), |iter| {
        if iter == 2 {
            Act::LandsBrokenLookKills
        } else {
            Act::Good
        }
    });
    let mut deaths = 0;
    let end = loop {
        match run.drive(3) {
            End::Died => {
                deaths += 1;
                assert!(deaths < 10, "the engine keeps walking into the same death");
                run.sim.faults.revive();
            }
            end => break end,
        }
    };
    // Three attempts are allowed by default; each of them died. The phase
    // is given up, and nothing in it got to say what became of the merge.
    assert_eq!(deaths, 3);
    assert_eq!(
        run.failure(2, Phase::Feedback),
        Some(FailureKind::ResumeLimit)
    );
    // Nobody knows whether the base branch passes the gates with the
    // merge, so nobody builds on it until a person has looked.
    assert_eq!(end, End::Idle(IdleReason::Paused), "{}", run.story(40));
    assert_eq!(
        run.outcomes(),
        [IterationOutcome::Merged, IterationOutcome::Broken]
    );
    assert!(run.step_result(2, "feedback.verify").is_none());
    assert_eq!(run.ledger.state().broken_base, Some(2));

    let clash = agents::clashing_file(2);
    run.sim.person_prunes(|path| path != clash);
    run.resume();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(40));
    assert_eq!(run.outcomes()[2], IterationOutcome::Merged);
}

/// The waits of the given kind that iteration `iter` went through, or the
/// whole campaign, as the time each was set and the time it was to end.
fn waits(run: &Run, iter: Option<u64>, reason: &str) -> Vec<(Timestamp, Timestamp)> {
    let mut found = Vec::new();
    for (at, event) in run.ledger.timed_events() {
        match event {
            Event::WaitSet {
                until: Some(until),
                reason: set,
                iter: of,
            } if *of == iter && set == reason => found.push((at, *until)),
            _ => {}
        }
    }
    found
}

#[test]
fn the_forges_checks_are_waited_for_before_a_merge() {
    let run = around(Act::ChecksSlow);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(
        run.step_result(2, "feedback.checks.1").unwrap()["state"],
        "passed"
    );
    // Nothing had reported at the first look, which is not a pass.
    let waits = waits(&run, Some(2), WAIT_CHECKS);
    assert!(waits.len() >= 3, "{waits:?}");
    // The engine asks again after half a minute at first, and less often
    // the longer it has waited.
    let seconds =
        |(from, to): &(Timestamp, Timestamp)| (to.as_micros() - from.as_micros()) / 1_000_000;
    assert_eq!(seconds(&waits[0]), 30);
    assert!(
        waits
            .windows(2)
            .all(|pair| seconds(&pair[0]) <= seconds(&pair[1])),
        "{waits:?}"
    );
    let waited = waits.last().unwrap().1.as_micros() - waits[0].0.as_micros();
    assert!(waited >= i64::try_from(world::SLOW_CHECKS.as_micros()).unwrap());
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 3);
}

#[test]
fn a_check_of_the_forge_that_fails_closes_the_change() {
    let run = around(Act::ChecksFail);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    assert_eq!(
        run.step_result(2, "feedback.close").unwrap()["reason"],
        "the forge's checks failed on the final commit: ci / test"
    );
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
    assert!(!base_has(&run, &agents::work_file("task-000002")));
}

#[test]
fn checks_that_never_report_leave_the_change_to_a_person() {
    let run = around(Act::ChecksNeverReport);
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    let reason = run.step_result(2, "feedback.comment").unwrap()["reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        reason,
        "the forge's checks did not finish within 30m (no check has reported on the commit); if \
         the repository has no checks, set merge.require_ci = false"
    );
    // The whole of the time allowed was waited, and not more than one
    // look beyond it.
    let waits = waits(&run, Some(2), WAIT_CHECKS);
    let waited = waits.last().unwrap().1.as_micros() - waits[0].0.as_micros();
    assert!(
        (1_800_000_000..1_800_000_000 + 1_000_000).contains(&waited),
        "{waited}"
    );
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
}

#[test]
fn a_check_that_hangs_leaves_the_change_to_a_person() {
    let run = around(Act::ChecksHang);
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    assert_eq!(
        run.step_result(2, "feedback.comment").unwrap()["reason"],
        "the forge's checks did not finish within 30m (still running: ci / test)"
    );
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
}

#[test]
fn a_forge_that_takes_no_more_requests_is_left_alone_and_asked_again() {
    let run = around(Act::ForgeLimitedOnce);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    let waits = waits(&run, Some(2), WAIT_RATE_LIMIT);
    assert_eq!(waits.len(), 1, "{waits:?}");
    let seconds = (waits[0].1.as_micros() - waits[0].0.as_micros()) / 1_000_000;
    // What the forge asked for, and a little more.
    assert_eq!(
        seconds,
        i64::try_from(world::LIMITED_FOR.as_secs()).unwrap() + 5
    );
    // A limit is not a failure: nothing was counted against the step.
    assert!(run.ledger.state().totals.iterations == 3);
    assert!(
        !run.ledger
            .timed_events()
            .any(|(_, event)| matches!(event, Event::StepFailed { .. })),
        "{}",
        run.story(40)
    );
}

#[test]
fn a_forge_out_of_requests_between_two_iterations_is_waited_for() {
    // `around` fails on a tick that ends in an error, which is what a limit
    // met between two iterations must not be.
    let run = around(Act::ForgeLimitedBetween);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    // The wait is on record, so no tick asks the forge before its end.
    let waits = waits(&run, None, WAIT_RATE_LIMIT);
    assert_eq!(waits.len(), 1, "{waits:?}\n{}", run.story(40));
    let seconds = (waits[0].1.as_micros() - waits[0].0.as_micros()) / 1_000_000;
    assert_eq!(
        seconds,
        i64::try_from(world::LIMITED_FOR.as_secs()).unwrap() + 5
    );
}

#[test]
fn a_forge_out_of_requests_during_a_review_is_left_alone_and_nothing_is_forgotten() {
    let mut run = Run::new(&plain_config(), |iter| {
        if iter == 1 {
            Act::BuildDeletesTest
        } else {
            Act::Good
        }
    });
    // The first look after the iteration finds the change open. The second,
    // the one of the wait for a person, finds the forge out of requests.
    run.sim.limit_look_after_the_end(1, 2);
    let until = loop {
        match run.tick().unwrap().end {
            TickEnd::Waiting {
                until: Some(until),
                reason,
            } if reason == WAIT_REVIEW => break until,
            TickEnd::Waiting {
                until: Some(until), ..
            } => run.sim.wait_until(until),
            TickEnd::IterationLimit => {}
            other => panic!("{other:?}\n{}", run.story(30)),
        }
    };
    assert_eq!(run.outcomes(), [IterationOutcome::Escalated]);
    let seconds = (until.as_micros() - run.sim.now().as_micros()) / 1_000_000;
    assert_eq!(
        seconds,
        i64::try_from(world::LIMITED_FOR.as_secs()).unwrap() + 5
    );

    // Whatever a timer does, a tick before that time asks nobody.
    let (looks, recorded) = (run.sim.inner.borrow().forge_looks, run.ledger.recorded);
    for _ in 0..3 {
        run.sim.advance(Duration::from_secs(10));
        let end = run.tick().unwrap().end;
        assert!(
            matches!(&end, TickEnd::Waiting { until: Some(same), reason }
                if *same == until && reason == WAIT_REVIEW),
            "{end:?}"
        );
    }
    assert_eq!(run.sim.inner.borrow().forge_looks, looks);
    assert_eq!(run.ledger.recorded, recorded);

    // The person decides in the meantime. After that time the engine looks
    // again, finds the decision and clears the change away as it would
    // have without the limit.
    run.sim.person_merges(1);
    run.sim.wait_until(until);
    assert_eq!(run.drive(2), End::Finished, "{}", run.story(40));
    assert_eq!(
        run.outcomes(),
        [IterationOutcome::Escalated, IterationOutcome::Merged]
    );
    run.assert_tidy();
}

// ---------------------------------------------------------------------------
// Metrics
// ---------------------------------------------------------------------------

/// The metric with a ratchet in [`with_metrics`].
const SCORE: &str = "quality.score";

/// [`plain_config`] for a campaign that measures what it merges. Its
/// experiment scores the tree (see `reported` in [`world`]). The score may
/// fall by five points from one merge to the next and never below eighty.
/// The number of files is only written down.
fn with_metrics() -> String {
    config(
        "breaker_threshold = 0",
        r#"
[[experiment]]
name = "quality"
run = "sum SCORE; fail NO_SCORE; leave bench.out; leave cache/bench"
trials = 2

[[metric]]
name = "quality.score"
direction = "up"
ratchet = true
tolerance = 5
at_least = 80

[[metric]]
name = "quality.files"
direction = "down"
"#,
    )
}

/// [`around`] in a campaign that measures. The iterations around `act` are
/// good ones, and what becomes of the one in the middle is the caller's to
/// say.
fn measuring(act: Act) -> Run {
    let mut run = Run::new(
        &with_metrics(),
        move |iter| {
            if iter == 2 { act } else { Act::Good }
        },
    );
    assert_eq!(run.drive(3), End::Finished, "{act:?}\n{}", run.story(40));
    assert_eq!(run.outcomes()[0], IterationOutcome::Merged, "{act:?}");
    assert_eq!(run.outcomes()[2], IterationOutcome::Merged, "{act:?}");
    run.assert_tidy();
    // What an experiment leaves in the tree is no part of any change.
    assert!(!base_has(&run, "bench.out"));
    run
}

/// What the judging step `key` of an iteration says about a metric.
fn judged_metric(run: &Run, iter: u64, key: &str, name: &str) -> serde_json::Value {
    let judged = run
        .step_result(iter, key)
        .unwrap_or_else(|| panic!("iteration {iter} has no step {key}\n{}", run.story(40)));
    judged["metrics"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|metric| metric["name"] == name)
        .cloned()
        .unwrap_or_else(|| panic!("{key} of iteration {iter} says nothing of {name}: {judged}"))
}

/// How often the experiments ran.
fn measurements(run: &Run) -> usize {
    run.sim.inner.borrow().audit.measurements.len()
}

#[test]
fn a_change_is_measured_against_the_commit_it_would_be_merged_onto() {
    let run = measuring(Act::BuildRaisesScore);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);

    let first = judged_metric(&run, 1, "experiment.gates", SCORE);
    assert_eq!(
        (&first["value"], &first["baseline"]),
        (&100.0.into(), &100.0.into())
    );
    let second = judged_metric(&run, 2, "experiment.gates", SCORE);
    assert_eq!(
        (&second["value"], &second["baseline"]),
        (&110.0.into(), &100.0.into())
    );
    assert!(second["problem"].is_null());
    assert_eq!(
        second["rule"],
        "higher is better, may not fall by more than 5, at least 80"
    );
    // What was merged is the measure of what comes next.
    let third = judged_metric(&run, 3, "experiment.gates", SCORE);
    assert_eq!(
        (&third["value"], &third["baseline"]),
        (&110.0.into(), &110.0.into())
    );
    assert_eq!(run.sim.base_value(SCORE), Some(110.0));

    // A metric nothing was asked of is written down and decides nothing,
    // although every iteration here makes it worse.
    let files = judged_metric(&run, 3, "experiment.gates", "quality.files");
    assert_eq!(
        (&files["value"], &files["baseline"]),
        (&4.0.into(), &3.0.into())
    );
    assert!(files["problem"].is_null());

    // A commit is measured once. The first iteration measures its own and
    // the one the campaign started from. After that the commit a change
    // would be merged onto is the one the last merge left, and what was
    // measured on the way there counts for it.
    assert_eq!(measurements(&run), 4);

    // Whoever looks back is shown the numbers, and whoever plans and
    // builds had been told what the campaign asks of them.
    let inner = run.sim.inner.borrow();
    let prompt = &inner.audit.prompts[&(2, "feedback")];
    assert!(
        prompt.contains("- [x] `quality.score`: 110, was 100 (higher is better"),
        "{prompt}"
    );
    for phase in ["plan", "build"] {
        let prompt = &inner.audit.prompts[&(2, phase)];
        assert!(
            prompt.contains(
                "- `quality.score`: higher is better, may not fall by more than 5, at least 80."
            ),
            "{phase}: {prompt}"
        );
    }
    // A metric that decides nothing is not among the rules. The planner
    // is told where every metric stands on the commit it starts from: the
    // one the first merge left, with the numbers of the first change.
    assert!(!inner.audit.prompts[&(2, "build")].contains("quality.files"));
    let first = &inner.audit.prompts[&(1, "plan")];
    assert!(
        first.contains("has not been measured yet. The campaign measures:"),
        "{first}"
    );
    let second = &inner.audit.prompts[&(2, "plan")];
    assert!(
        second.contains(
            "On the commit this iteration starts from, the campaign measured:\n\n\
             - `quality.score`: 100 (higher is better, may not fall by more than 5, at least \
             80)\n\
             - `quality.files`: 2 (lower is better; recorded, and decides nothing)"
        ),
        "{second}"
    );
}

#[test]
fn a_campaign_without_metrics_runs_no_experiment() {
    let run = around(Act::BuildLowersScore);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    assert_eq!(measurements(&run), 0);
    let judged = run.step_result(2, "experiment.gates").unwrap();
    assert_eq!(judged["metrics"], serde_json::json!([]));
    assert_eq!(judged["worse"], serde_json::json!([]));
}

#[test]
fn a_change_that_fails_a_gate_or_a_criterion_is_not_measured() {
    // An experiment on a tree the gates turned down says little, and costs
    // as much as one on a tree that works.
    for (act, failure) in [
        (Act::BuildFailsExperiment, FailureKind::GateFailed),
        (Act::PlanWantsTheImpossible, FailureKind::AcceptanceUnmet),
    ] {
        let run = measuring(act);
        assert_eq!(run.outcomes()[1], IterationOutcome::Rejected, "{act:?}");
        assert_eq!(run.failure(2, Phase::Experiment), Some(failure), "{act:?}");
        let judged = run.step_result(2, "experiment.gates").unwrap();
        assert_eq!(judged["metrics"], serde_json::json!([]), "{act:?}");
        // Two runs in the first iteration, one in the third, none here.
        assert_eq!(measurements(&run), 3, "{act:?}");
    }
}

#[test]
fn a_change_that_makes_a_metric_worse_is_closed() {
    let run = measuring(Act::BuildLowersScore);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    assert_eq!(
        run.failure(2, Phase::Experiment),
        Some(FailureKind::Regression)
    );
    // The gates had nothing against it.
    let judged = run.step_result(2, "experiment.gates").unwrap();
    assert_eq!(judged["verdict"], "pass");
    assert_eq!(
        judged["worse"],
        serde_json::json!(["quality.score is 90, worse than the 100 it was before by more than 5"])
    );
    let inner = run.sim.inner.borrow();
    assert_eq!(
        inner.audit.changes_closed.get("treadmill/i000002"),
        Some(&1)
    );
    assert_eq!(inner.audit.merges.len(), 2);
    drop(inner);
    assert_eq!(run.sim.base_value(SCORE), Some(100.0));
    assert!(!base_has(&run, &agents::work_file("task-000002")));
    // The next change is measured against what is still there.
    let third = judged_metric(&run, 3, "experiment.gates", SCORE);
    assert_eq!(
        (&third["value"], &third["baseline"]),
        (&100.0.into(), &100.0.into())
    );
    assert_eq!(measurements(&run), 4);
}

#[test]
fn a_change_within_what_the_campaign_allows_is_merged_and_is_the_measure_from_then_on() {
    let run = measuring(Act::BuildNudgesScore);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    let second = judged_metric(&run, 2, "experiment.gates", SCORE);
    assert_eq!(
        (&second["value"], &second["baseline"]),
        (&97.0.into(), &100.0.into())
    );
    let third = judged_metric(&run, 3, "experiment.gates", SCORE);
    assert_eq!(third["baseline"], 97.0);
}

#[test]
fn a_metric_does_not_sink_below_its_floor_however_slowly() {
    // Three points at a time are allowed, every time. The floor is what
    // stops the slide.
    let mut run = Run::new(&with_metrics(), |_| Act::BuildNudgesScore);
    assert_eq!(run.drive(8), End::Finished, "{}", run.story(40));
    let (merged, rejected) = (IterationOutcome::Merged, IterationOutcome::Rejected);
    assert_eq!(
        run.outcomes(),
        [
            merged, merged, merged, merged, merged, merged, rejected, rejected
        ]
    );
    assert_eq!(run.sim.base_value(SCORE), Some(82.0));
    assert_eq!(
        run.step_result(7, "experiment.gates").unwrap()["worse"],
        serde_json::json!(["quality.score is 79, below the least allowed, 80"])
    );
    assert_eq!(
        run.failure(7, Phase::Experiment),
        Some(FailureKind::Regression)
    );
    run.assert_tidy();
}

#[test]
fn an_experiment_that_reports_nothing_turns_the_change_down() {
    let run = measuring(Act::BuildSilencesExperiment);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    assert_eq!(
        run.failure(2, Phase::Experiment),
        Some(FailureKind::Regression)
    );
    let score = judged_metric(&run, 2, "experiment.gates", SCORE);
    assert!(score["value"].is_null());
    assert_eq!(score["baseline"], 100.0);
    assert_eq!(score["problem"], "quality.score has no value");
    assert_eq!(
        score["note"],
        "trial 1 of the experiment quality gave nothing: the command exited with code 1 (found \
         NO_SCORE)"
    );
    // The metric nothing was asked of has no value either, and that
    // decides nothing.
    let files = judged_metric(&run, 2, "experiment.gates", "quality.files");
    assert!(files["value"].is_null() && files["problem"].is_null());
    assert!(!base_has(&run, &agents::work_file("task-000002")));
}

#[test]
fn code_that_scores_worse_after_the_experiment_is_not_merged() {
    let run = measuring(Act::FeedbackLowersScore);
    assert_eq!(run.outcomes()[1], IterationOutcome::Rejected);
    // The experiment phase had judged the work as the builder left it.
    let first = judged_metric(&run, 2, "experiment.gates", SCORE);
    assert_eq!(first["value"], 100.0);
    let again = judged_metric(&run, 2, "feedback.gates.1", SCORE);
    assert_eq!(
        (&again["value"], &again["baseline"]),
        (&90.0.into(), &100.0.into())
    );
    assert_eq!(
        run.step_result(2, "feedback.close").unwrap()["reason"],
        "the campaign's metrics turn the final commit down: quality.score is 90, worse than the \
         100 it was before by more than 5"
    );
    assert_eq!(run.sim.inner.borrow().audit.merges.len(), 2);
    assert_eq!(run.sim.base_value(SCORE), Some(100.0));
}

#[test]
fn a_base_branch_that_moved_is_what_the_change_is_measured_against() {
    let run = measuring(Act::BaseGetsBetter);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    let first = judged_metric(&run, 2, "experiment.gates", SCORE);
    assert_eq!(
        (&first["value"], &first["baseline"]),
        (&97.0.into(), &100.0.into())
    );
    assert_eq!(
        run.step_result(2, "feedback.merge.1").unwrap()["result"],
        "behind"
    );
    // Somebody else's work is in both by now: in what the change would be
    // merged onto, and in the change, which took it in.
    let again = judged_metric(&run, 2, "feedback.gates.2", SCORE);
    assert_eq!(
        (&again["value"], &again["baseline"]),
        (&117.0.into(), &120.0.into())
    );
    assert_eq!(run.sim.base_value(SCORE), Some(117.0));
    let third = judged_metric(&run, 3, "experiment.gates", SCORE);
    assert_eq!(third["baseline"], 117.0);
}

/// What a campaign with the configuration `config` keeps on record about
/// the commit its base branch is at, saying that the score there is
/// `score`.
fn plant_measurement(run: &Run, config: &str, score: f64) {
    let parsed = Config::from_toml_str(config).unwrap();
    let mut inner = run.sim.inner.borrow_mut();
    let commit = inner.remote[BASE].to_string();
    let record = serde_json::json!({
        "commit": commit,
        "fingerprint":
            treadmill_core::measurement_fingerprint(&parsed.experiments, &parsed.metrics)
                .to_string(),
        "metrics": [
            {"name": SCORE, "value": score, "note": null},
            {"name": "quality.files", "value": 1.0, "note": null},
        ],
    });
    inner.records.insert(
        treadmill_engine::names::measurement_file(&commit),
        serde_json::to_vec(&record).unwrap(),
    );
}

#[test]
fn a_measurement_on_record_is_believed_only_when_it_was_taken_the_same_way() {
    // The same experiments and metrics: what is on record stands, absurd
    // as it is, and the commit is not measured again.
    let config = with_metrics();
    let mut run = Run::new(&config, |_| Act::Good);
    plant_measurement(&run, &config, 104.0);
    assert_eq!(run.drive(1), End::Finished, "{}", run.story(40));
    assert_eq!(
        judged_metric(&run, 1, "experiment.gates", SCORE)["baseline"],
        104.0
    );
    assert_eq!(measurements(&run), 1);

    // So it does when the campaign allowed the score less at the time:
    // that changes what is made of the number, not the number.
    let stricter = config.replace("tolerance = 5", "tolerance = 2");
    assert_ne!(stricter, config);
    let mut run = Run::new(&config, |_| Act::Good);
    plant_measurement(&run, &stricter, 104.0);
    assert_eq!(run.drive(1), End::Finished, "{}", run.story(40));
    assert_eq!(
        judged_metric(&run, 1, "experiment.gates", SCORE)["baseline"],
        104.0
    );

    // Taken with another number of trials, it is no record as far as this
    // campaign goes.
    let other = config.replace("trials = 2", "trials = 3");
    assert_ne!(other, config);
    let mut run = Run::new(&config, |_| Act::Good);
    plant_measurement(&run, &other, 104.0);
    assert_eq!(run.drive(1), End::Finished, "{}", run.story(40));
    assert_eq!(
        judged_metric(&run, 1, "experiment.gates", SCORE)["baseline"],
        100.0
    );
    assert_eq!(measurements(&run), 2);
}

// ---------------------------------------------------------------------------
// Dying everywhere
// ---------------------------------------------------------------------------

/// Runs the three iterations of [`around`] once without dying, then once
/// for every point at which the engine could die, dying there. The engine
/// that takes over must leave the world exactly as the first run did.
fn die_everywhere(act: Act) {
    die_everywhere_in(&plain_config(), act, &End::Finished);
}

/// [`die_everywhere`] with a configuration of the caller's, and for a run
/// that ends with `end`.
fn die_everywhere_in(config: &str, act: Act, end: &End) {
    let script = move |iter: u64| if iter == 2 { act } else { Act::Good };

    let mut reference = Run::new(config, script);
    assert_eq!(reference.drive(3), *end);
    let picture = reference.picture();
    let points = reference.sim.faults.points();
    assert!(
        points > 300,
        "{points} points are too few to be all of them"
    );

    for point in 1..=points {
        let mut run = Run::new(config, script);
        run.sim.faults.die_at(point);
        assert_eq!(
            run.drive(3),
            End::Died,
            "{act:?}: no death at point {point}"
        );
        let died_with = run.story(6);

        run.sim.faults.revive();
        assert_eq!(
            run.drive(3),
            *end,
            "{act:?}: after dying at point {point} of {points}"
        );
        run.assert_tidy();
        let after = run.picture();
        assert!(
            after == picture,
            "{act:?}: dying at point {point} of {points} changed the outcome, at {}\n\
             the last records before it died:\n{died_with}",
            difference(&picture, &after)
        );
        // Dying once is one takeover at most, and never a failed phase.
        assert!(run.ledger.checker().takeovers <= 1);
        // An engine that died may have left the copy of the journal one
        // step behind. The next tick makes it whole.
        if run.sim.inner.borrow().mirror_branch.is_some() {
            assert_eq!(run.drive(4), End::Finished, "point {point}");
            assert_eq!(run.copy().ours, run.records(), "point {point}");
        }
    }
}

macro_rules! die_everywhere {
    ($($name:ident: $act:ident,)*) => {
        $(
            #[test]
            fn $name() {
                die_everywhere(Act::$act);
            }
        )*
    };
}

die_everywhere! {
    dying_anywhere_in_a_good_iteration_changes_nothing: Good,
    dying_anywhere_while_a_plan_is_sent_back_changes_nothing: PlanFixedOnSecondTry,
    dying_anywhere_while_planning_fails_changes_nothing: PlanHopeless,
    dying_anywhere_while_a_criterion_is_unmet_changes_nothing: PlanWantsTheImpossible,
    dying_anywhere_while_a_criterion_is_met_already_changes_nothing: PlanPromisesWhatIsThere,
    dying_anywhere_while_nothing_is_built_changes_nothing: BuildNothing,
    dying_anywhere_while_the_builder_goes_back_and_forth_changes_nothing: BuildFlipFlop,
    dying_anywhere_in_a_second_build_attempt_changes_nothing: BuildFixedOnSecondTry,
    dying_anywhere_while_the_model_server_breaks_off_changes_nothing: BuildServerBreaksOff,
    dying_anywhere_while_the_slow_gate_fails_changes_nothing: BuildFailsExperiment,
    dying_anywhere_while_a_change_is_left_to_a_person_changes_nothing: BuildTouchesProtected,
    dying_anywhere_while_a_person_merges_changes_nothing: BuildDeletesTest,
    dying_anywhere_while_a_dependency_is_left_to_a_person_changes_nothing: BuildAddsDependency,
    dying_anywhere_while_a_credential_is_found_changes_nothing: BuildLeaksSecret,
    dying_anywhere_while_the_engine_writes_the_report_changes_nothing: FeedbackSilent,
    dying_anywhere_while_a_lesson_is_written_down_changes_nothing: FeedbackAddsLesson,
    dying_anywhere_while_code_is_judged_again_changes_nothing: FeedbackTouchesCode,
    dying_anywhere_while_broken_code_is_turned_down_changes_nothing: FeedbackBreaksCode,
    dying_anywhere_while_a_report_leaks_changes_nothing: FeedbackLeaksSecret,
    dying_anywhere_while_removed_work_is_turned_down_changes_nothing: FeedbackRemovesWork,
    dying_anywhere_while_the_base_branch_moves_changes_nothing: BaseMoves,
    dying_anywhere_while_the_base_branch_conflicts_changes_nothing: BaseConflicts,
    dying_anywhere_while_a_change_is_held_changes_nothing: Held,
    dying_anywhere_while_a_merge_waits_and_is_held_changes_nothing: HeldWhileMergeWaits,
    dying_anywhere_while_checks_are_waited_for_changes_nothing: ChecksSlow,
    dying_anywhere_while_a_failed_check_closes_a_change_changes_nothing: ChecksFail,
    dying_anywhere_while_checks_never_report_changes_nothing: ChecksNeverReport,
    dying_anywhere_while_a_check_hangs_changes_nothing: ChecksHang,
    dying_anywhere_while_the_forge_is_out_of_requests_changes_nothing: ForgeLimitedOnce,
    dying_anywhere_while_the_forge_is_out_of_requests_between_iterations_changes_nothing:
        ForgeLimitedBetween,
    dying_anywhere_while_a_merge_is_undone_changes_nothing: LandsBroken,
    dying_anywhere_while_the_answer_to_a_merge_is_lost_changes_nothing: LandsBrokenAnswerLost,
}

#[test]
fn dying_anywhere_while_an_undoing_is_left_to_a_person_changes_nothing() {
    die_everywhere_in(&without_auto_revert(), Act::LandsBroken, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_dependency_is_turned_down_changes_nothing() {
    die_everywhere_in(
        &with_dependencies("deny"),
        Act::BuildAddsDependency,
        &End::Finished,
    );
}

#[test]
fn dying_anywhere_while_a_change_is_measured_changes_nothing() {
    die_everywhere_in(&with_metrics(), Act::BuildRaisesScore, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_metric_turns_a_change_down_changes_nothing() {
    die_everywhere_in(&with_metrics(), Act::BuildLowersScore, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_metric_turns_the_final_commit_down_changes_nothing() {
    die_everywhere_in(&with_metrics(), Act::FeedbackLowersScore, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_change_is_measured_against_a_moved_base_changes_nothing() {
    die_everywhere_in(&with_metrics(), Act::BaseGetsBetter, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_measured_merge_is_undone_changes_nothing() {
    die_everywhere_in(&with_metrics(), Act::LandsBroken, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_merge_cannot_be_undone_changes_nothing() {
    die_everywhere_in(
        &plain_config(),
        Act::LandsBrokenThenMoves,
        &End::Idle(IdleReason::Paused),
    );
}

#[test]
fn dying_anywhere_while_an_undoing_cannot_be_merged_changes_nothing() {
    die_everywhere_in(&plain_config(), Act::LandsBrokenUndoStuck, &End::Finished);
}

#[test]
fn dying_anywhere_while_an_undoing_fails_for_good_changes_nothing() {
    die_everywhere_in(
        &plain_config(),
        Act::LandsBrokenUndoRefused,
        &End::Idle(IdleReason::Paused),
    );
}

/// A small generator of numbers that depend on a seed and nothing else.
struct Dice(u64);

impl Dice {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % sides
    }
}

/// A script drawn from a seed: mostly good iterations, and every other way
/// of going now and then.
fn drawn(seed: u64) -> impl Fn(u64) -> Act + Clone + Send + Sync + 'static {
    move |iter| {
        let mut dice = Dice::new(seed ^ iter.wrapping_mul(0x00c2_b2ae_3d27_d4eb));
        dice.roll(7);
        if dice.roll(10) < 6 {
            Act::Good
        } else {
            Act::ORDINARY[usize::try_from(dice.roll(Act::ORDINARY.len() as u64)).unwrap()]
        }
    }
}

#[test]
fn dying_again_and_again_changes_nothing() {
    // Many deaths in one run, at random distances. The limit on attempts
    // of a phase is out of the way here: it has a test of its own.
    dying_again_and_again(&config(
        "breaker_threshold = 0\nmax_phase_attempts = 1000",
        "",
    ));
}

#[test]
fn dying_again_and_again_changes_nothing_in_a_campaign_that_measures() {
    let config = with_metrics();
    let with_key = config.replace(
        "breaker_threshold = 0\n",
        "breaker_threshold = 0\nmax_phase_attempts = 1000\n",
    );
    assert_ne!(with_key, config);
    dying_again_and_again(&with_key);
}

fn dying_again_and_again(config: &str) {
    for seed in 0..40 {
        let iterations = 12;
        let mut reference = Run::new(config, drawn(seed));
        assert_eq!(reference.drive(iterations), End::Finished, "seed {seed}");
        // Whether the stop signal is still on at the end is the person's
        // doing and not the engine's: a person who asked for rest in the
        // last iteration takes the signal off when they see the campaign
        // rest, and an engine that died there rests where one that lived
        // had nothing left to start. Both pictures are taken with it off.
        reference.sim.person_lets_it_go_on();
        let picture = reference.picture();

        let mut dice = Dice::new(seed + 1_000);
        let mut run = Run::new(config, drawn(seed));
        let mut deaths = 0;
        loop {
            run.sim.faults.die_at(1 + dice.roll(120));
            match run.drive(iterations) {
                End::Died => {
                    deaths += 1;
                    run.sim.faults.revive();
                }
                End::Finished => break,
                other => panic!("seed {seed}: {other:?}"),
            }
        }
        assert!(deaths > 20, "seed {seed}: only {deaths} deaths");
        run.assert_tidy();
        run.sim.person_lets_it_go_on();
        // One that died right after its last iteration has yet to write
        // down the pause that follows a failure.
        if run.ledger.state().breaker.backoff_due {
            run.sim.faults.revive();
            let report = run.tick().unwrap();
            assert_eq!(report.iterations, 0, "seed {seed}");
        }
        let after = run.picture();
        assert!(
            after == picture,
            "seed {seed}: {deaths} deaths changed the outcome, at {}",
            difference(&picture, &after)
        );
    }
}

#[test]
fn a_phase_that_kills_the_engine_every_time_is_given_up() {
    let mut run = Run::new(&plain_config(), |iter| {
        if iter == 1 {
            Act::BuildKillsEngine
        } else {
            Act::Good
        }
    });
    let mut deaths = 0;
    while run.drive(2) == End::Died {
        deaths += 1;
        assert!(deaths < 10, "the engine keeps walking into the same death");
        run.sim.faults.revive();
    }
    // Three attempts are allowed by default; each of them died.
    assert_eq!(deaths, 3);
    assert_eq!(run.failure(1, Phase::Build), Some(FailureKind::ResumeLimit));
    assert_eq!(
        run.outcomes(),
        [IterationOutcome::Abandoned, IterationOutcome::Merged]
    );
    run.assert_tidy();
}

// ---------------------------------------------------------------------------
// Limits and the operator
// ---------------------------------------------------------------------------

#[test]
fn failures_in_a_row_halt_the_campaign_until_an_operator_resumes_it() {
    let config = config("breaker_threshold = 3", "");
    let mut run = Run::new(&config, |iter| {
        if iter <= 4 {
            Act::BuildNothing
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(10), End::Idle(IdleReason::Halted));
    assert_eq!(run.finished(), 3);
    assert!(matches!(
        run.ledger.state().status,
        CampaignStatus::Halted { .. }
    ));
    // Ticking a halted campaign does nothing at all.
    let before = run.ledger.recorded;
    assert_eq!(run.drive(10), End::Idle(IdleReason::Halted));
    assert_eq!(run.ledger.recorded, before);

    // Resumed, it is on probation: one more failure halts it again.
    run.resume();
    assert_eq!(run.drive(10), End::Idle(IdleReason::Halted));
    assert_eq!(run.finished(), 4);

    // The fifth iteration is a good one, and the campaign is free again.
    run.resume();
    assert_eq!(run.drive(8), End::Finished);
    assert_eq!(run.outcomes()[4..], [IterationOutcome::Merged; 4]);
}

#[test]
fn an_iteration_does_not_call_agents_beyond_its_budget() {
    let config = config(
        "breaker_threshold = 0",
        "[budget.iteration]\nagent_runs = 3\n",
    );
    let mut run = Run::new(&config, |iter| {
        if iter == 1 {
            Act::BuildAlwaysBroken
        } else {
            Act::Good
        }
    });
    // Same failure three times would stop the builder as well; the budget
    // is tighter: one call to plan, two to build.
    assert_eq!(run.drive(2), End::Finished);
    assert_eq!(
        run.failure(1, Phase::Build),
        Some(FailureKind::BudgetExhausted)
    );
    assert_eq!(run.calls(1, Phase::Plan) + run.calls(1, Phase::Build), 3);
    assert_eq!(run.calls(1, Phase::Feedback), 0);
    // A good iteration needs exactly three calls and gets them.
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
}

#[test]
fn the_daily_budget_makes_the_campaign_wait_for_the_next_day() {
    let config = config("breaker_threshold = 0", "[budget.daily]\niterations = 4\n");
    let mut run = Run::new(&config, |_| Act::Good);
    let start = run.sim.now();
    assert_eq!(run.drive(10), End::Finished);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 10]);
    let days = (run.sim.now().as_micros() - start.as_micros()) / 86_400_000_000;
    assert_eq!(days, 2, "ten iterations at four a day");
}

#[test]
fn a_pause_asked_for_during_a_phase_is_honoured_at_the_next_step() {
    for (act, word) in [
        (Act::PausedDuringBuild, "pause"),
        (Act::StoppedDuringBuild, "stop"),
    ] {
        let mut run = Run::new(&plain_config(), move |_| act);
        assert_eq!(run.drive(1), End::Paused, "{word}");
        assert!(matches!(
            run.ledger.state().status,
            CampaignStatus::Paused { .. }
        ));
        // The request was taken up, and the phase was let go of, not lost.
        assert!(run.sim.inner.borrow().stop.is_none());
        assert_eq!(run.ledger.checker().suspensions, 1);
        // A paused campaign stays paused.
        assert_eq!(run.drive(1), End::Idle(IdleReason::Paused));

        run.resume();
        assert_eq!(run.drive(1), End::Finished);
        assert_eq!(run.outcomes(), [IterationOutcome::Merged]);
        // The builder was not called a second time, and taking the phase
        // up again was not a new attempt.
        assert_eq!(run.calls(1, Phase::Build), 1);
        assert_eq!(run.ledger.checker().highest_attempt, 1);
        assert_eq!(run.ledger.checker().takeovers, 0);
    }
}

#[test]
fn a_request_made_between_ticks_pauses_before_anything_starts() {
    let mut run = Run::new(&plain_config(), |_| Act::Good);
    run.sim.inner.borrow_mut().stop = Some(treadmill_engine::ports::StopRequest {
        action: treadmill_engine::ports::StopAction::Pause,
        reason: "maintenance".to_owned(),
    });
    assert_eq!(run.drive(1), End::Paused);
    assert_eq!(run.finished(), 0);
    assert!(run.ledger.state().current().is_none());
    match &run.ledger.state().status {
        CampaignStatus::Paused { reason, .. } => assert_eq!(reason, "maintenance"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn ticks_with_a_time_limit_get_through_an_iteration_in_pieces() {
    let mut run = Run::new(&plain_config(), |_| Act::Good);
    // An agent call takes forty simulated seconds: a tick of thirty gets
    // one step done and then has to stop.
    run.options.time_limit = Some(Duration::from_secs(30));
    assert_eq!(run.drive(3), End::Finished);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    assert!(
        run.time_limits >= 9,
        "{} ticks ran out of time",
        run.time_limits
    );
    // Running out of time is not a new attempt of the phase.
    assert_eq!(run.ledger.checker().highest_attempt, 1);
    for iter in 1..=3 {
        assert_eq!(run.calls(iter, Phase::Build), 1);
    }
}

#[test]
fn a_tick_comes_further_however_short_its_time_is() {
    // Getting ready takes longer than a tick may: each still takes a step.
    let mut run = Run::new(&plain_config(), |_| Act::Good);
    run.options.time_limit = Some(Duration::ZERO);
    assert_eq!(run.drive(2), End::Finished);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 2]);
    assert!(run.time_limits > 0);
    assert_eq!(run.ledger.checker().highest_attempt, 1);
}

// ---------------------------------------------------------------------------
// Which work is taken up
// ---------------------------------------------------------------------------

#[test]
fn an_item_that_keeps_failing_is_set_aside_until_a_person_releases_it() {
    let config = config("breaker_threshold = 0", "");
    let mut run = Run::new(&config, |iter| {
        if iter <= 2 {
            Act::BuildNothing
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(4), End::Finished);
    // Twice the only item of the backlog is planned, and twice nothing
    // comes of it.
    assert_eq!(run.planned(1).as_deref(), Some("first"));
    assert_eq!(run.planned(2).as_deref(), Some("first"));
    assert_eq!(run.ledger.state().work.failures_of("first"), 2);
    // After that the campaign goes on with other work, and the item stays
    // where it is: open, and not taken up.
    for iter in 3..=4 {
        assert_eq!(run.outcomes()[iter - 1], IterationOutcome::Merged);
        assert_ne!(run.planned(iter as u64).as_deref(), Some("first"));
    }
    assert_eq!(run.ledger.state().work.failures_of("first"), 2);

    // Released, it is the next thing to be done, and done it is forgotten.
    run.release("first");
    assert_eq!(run.drive(5), End::Finished);
    assert_eq!(run.planned(5).as_deref(), Some("first"));
    assert_eq!(run.outcomes()[4], IterationOutcome::Merged);
    assert_eq!(run.ledger.state().work.failures_of("first"), 0);
    run.assert_tidy();
}

#[test]
fn a_failure_of_the_planner_is_not_held_against_any_item() {
    let config = config("breaker_threshold = 0", "");
    let mut run = Run::new(&config, |iter| {
        if iter <= 3 {
            Act::PlanHopeless
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(3), End::Finished);
    assert!(run.ledger.state().work.is_empty());
    assert_eq!(run.drive(4), End::Finished);
    assert_eq!(run.planned(4).as_deref(), Some("first"));
    assert_eq!(run.outcomes()[3], IterationOutcome::Merged);
}

#[test]
fn a_planner_that_takes_work_out_of_turn_is_told_which_work_it_may_take() {
    let config = config("breaker_threshold = 0", "");
    let urgent = [("urgent", "bug", "source = \"regression\"\n")];
    let mut run = Run::with_backlog(&config, &urgent, |iter| {
        if iter == 1 {
            Act::PlanHeedsOrderOnSecondTry
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(2), End::Finished);
    // The planner took the item a person asked for. A defect goes first,
    // and the second plan is about that.
    assert_eq!(run.calls(1, Phase::Plan), 2);
    assert_eq!(run.planned(1).as_deref(), Some("urgent"));
    assert_eq!(run.planned(2).as_deref(), Some("first"));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 2]);
    run.assert_tidy();
}

#[test]
fn a_planner_that_never_heeds_the_order_gets_no_plan_accepted() {
    let config = config("breaker_threshold = 0", "");
    let urgent = [("urgent", "bug", "source = \"regression\"\n")];
    let mut run = Run::with_backlog(&config, &urgent, |iter| {
        if iter == 1 {
            Act::PlanHeedsNoOrder
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(2), End::Finished);
    assert_eq!(run.planned(1), None);
    assert!(run.failure(1, Phase::Plan).is_some());
    assert_ne!(run.outcomes()[0], IterationOutcome::Merged);
    // Nothing was built, so nothing is held against either item.
    assert_eq!(run.ledger.state().work.failures_of("first"), 0);
    assert_eq!(run.ledger.state().work.failures_of("urgent"), 0);
    assert_eq!(run.planned(2).as_deref(), Some("urgent"));
    run.assert_tidy();
}

#[test]
fn nothing_a_planner_does_to_the_backlog_changes_whose_turn_it_is() {
    let config = config("breaker_threshold = 0", "");
    let urgent = [("urgent", "bug", "source = \"regression\"\n")];
    let mut run = Run::with_backlog(&config, &urgent, |iter| {
        if iter == 1 {
            Act::PlanClearsTheWay
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(2), End::Finished);
    // In the planner's tree the defect is dropped and the other item is
    // the only one. The base branch says otherwise, and that is what
    // counts.
    assert_eq!(run.planned(1), None);
    assert_eq!(
        run.failure(1, Phase::Plan),
        Some(FailureKind::InvalidOutput)
    );
    assert_eq!(run.planned(2).as_deref(), Some("urgent"));
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    run.assert_tidy();
}

#[test]
fn a_new_item_is_not_planned_while_the_backlog_has_work() {
    // The planner of the first iteration listens to nothing, and with one
    // item in the backlog that is the item it may take. What this test is
    // about is the other planner: it writes a new item only when it is
    // told that nothing can be planned.
    let config = config("breaker_threshold = 0", "");
    let more = [("second", "feature", "")];
    let mut run = Run::with_backlog(&config, &more, |_| Act::Good);
    assert_eq!(run.drive(3), End::Finished);
    assert_eq!(run.planned(1).as_deref(), Some("first"));
    assert_eq!(run.planned(2).as_deref(), Some("second"));
    assert_eq!(run.planned(3).as_deref(), Some("task-000003"));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
}

#[test]
fn work_of_one_kind_stands_back_after_three_merges_in_a_row() {
    let config = config("breaker_threshold = 0", "");
    let docs = [
        ("docs-a", "docs", "priority = 1\n"),
        ("docs-b", "docs", "priority = 1\n"),
        ("docs-c", "docs", "priority = 1\n"),
        ("docs-d", "docs", "priority = 1\n"),
    ];
    let mut run = Run::with_backlog(&config, &docs, |_| Act::Good);
    assert_eq!(run.drive(5), End::Finished);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 5]);
    let planned: Vec<_> = (1..=5).map(|iter| run.planned(iter).unwrap()).collect();
    // The fourth would be more of the same by priority. It is the feature,
    // and after it the manuals have their turn again.
    assert_eq!(planned, ["docs-a", "docs-b", "docs-c", "first", "docs-d"]);
    run.assert_tidy();
}

#[test]
fn the_limits_on_the_choice_of_work_can_be_switched_off() {
    let config = config(
        "breaker_threshold = 0\nitem_max_attempts = 0\nkind_max_streak = 0",
        "",
    );
    let docs = [
        ("docs-a", "docs", "priority = 1\n"),
        ("docs-b", "docs", "priority = 1\n"),
        ("docs-c", "docs", "priority = 1\n"),
        ("docs-d", "docs", "priority = 1\n"),
    ];
    let mut run = Run::with_backlog(&config, &docs, |iter| {
        if iter >= 5 {
            Act::BuildNothing
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(8), End::Finished);
    let planned: Vec<_> = (1..=8).map(|iter| run.planned(iter).unwrap()).collect();
    assert_eq!(
        planned,
        [
            "docs-a", "docs-b", "docs-c", "docs-d", "first", "first", "first", "first"
        ]
    );
}

#[test]
fn dying_anywhere_while_a_planner_is_told_its_turn_changes_nothing() {
    die_everywhere_in(
        &config("breaker_threshold = 0", ""),
        Act::PlanHeedsOrderOnSecondTry,
        &End::Finished,
    );
}

// ---------------------------------------------------------------------------
// Whether the campaign gets anywhere
// ---------------------------------------------------------------------------

/// [`with_metrics`], and three merges that move nothing are a stall.
fn soon_stalled() -> String {
    let config = with_metrics();
    let with_key = config.replace("[loop]\n", "[loop]\nstall_after = 3\n");
    assert_ne!(with_key, config);
    with_key
}

/// The counts of the stalls on record.
fn stalls(run: &Run) -> Vec<u32> {
    run.ledger
        .events
        .iter()
        .flatten()
        .filter_map(|event| match event {
            Event::CampaignStalled { merged } => Some(*merged),
            _ => None,
        })
        .collect()
}

/// Whether the planner of an iteration was told that nothing moves.
fn told_of_a_stall(run: &Run, iter: u64) -> bool {
    let inner = run.sim.inner.borrow();
    inner
        .audit
        .prompts
        .get(&(iter, "plan"))
        .is_some_and(|prompt| prompt.contains("has stopped getting anywhere"))
}

#[test]
fn a_campaign_whose_merges_move_no_metric_says_so_once_and_goes_on() {
    let mut run = Run::new(&soon_stalled(), |iter| match iter {
        // Fails, and what fails says nothing about where the campaign is.
        3 => Act::BuildNothing,
        // Three points are less than the tolerance.
        4 => Act::BuildNudgesScore,
        8 => Act::BuildRaisesScore,
        _ => Act::Good,
    });
    // The first merge sets the mark. The second, fourth and fifth do not
    // beat it.
    assert_eq!(run.drive(4), End::Finished);
    assert_eq!(stalls(&run), [0_u32; 0]);
    assert_eq!(run.drive(5), End::Finished);
    assert_eq!(run.drive(7), End::Finished);
    assert_eq!(stalls(&run), [3]);
    assert!(!told_of_a_stall(&run, 5));
    assert!(told_of_a_stall(&run, 6));
    assert!(told_of_a_stall(&run, 7));

    // The eighth beats it, and it takes three more to say so again.
    assert_eq!(run.drive(10), End::Finished);
    assert_eq!(stalls(&run), [3]);
    assert!(!told_of_a_stall(&run, 9));
    assert_eq!(run.drive(11), End::Finished);
    assert_eq!(stalls(&run), [3, 3]);
    let state = run.ledger.state();
    assert_eq!(state.totals.merged, 10);
    // The metric that is only written down is not looked at.
    assert_eq!(state.work.headway.as_ref().unwrap().marks.len(), 1);
    assert_eq!(
        state.work.headway.as_ref().unwrap().marks[SCORE].value,
        107.0
    );
    run.assert_tidy();
}

#[test]
fn a_campaign_that_ratchets_nothing_is_never_said_to_stand_still() {
    let config = config("breaker_threshold = 0\nstall_after = 1", "");
    let mut run = Run::new(&config, |_| Act::Good);
    assert_eq!(run.drive(4), End::Finished);
    assert_eq!(run.ledger.state().work.headway, None);
    assert_eq!(stalls(&run), [0_u32; 0]);
}

#[test]
fn a_campaign_that_stops_ratcheting_no_longer_stands_still() {
    let before = soon_stalled();
    let after = before.replace("ratchet = true\ntolerance = 5\n", "");
    assert_ne!(after, before);
    let mut run = Run::new(&before, |_| Act::Good);
    assert_eq!(run.drive(5), End::Finished);
    assert!(told_of_a_stall(&run, 5));
    run.sim.person_pushes("treadmill.toml", &after);
    assert_eq!(run.drive(7), End::Finished);
    assert!(!told_of_a_stall(&run, 6));
    assert!(!told_of_a_stall(&run, 7));
    assert_eq!(stalls(&run), [3]);
}

#[test]
fn dying_again_and_again_changes_nothing_in_a_campaign_that_stands_still() {
    // Every death takes one of the attempts a phase has.
    let config = soon_stalled();
    let with_key = config.replace("[loop]\n", "[loop]\nmax_phase_attempts = 1000\n");
    assert_ne!(with_key, config);
    dying_again_and_again(&with_key);
}

#[test]
fn dying_anywhere_while_an_item_repeats_another_changes_nothing() {
    die_everywhere(Act::PlanRepeatsAnItem);
}

#[test]
fn dying_anywhere_while_a_builder_moves_things_about_changes_nothing() {
    die_everywhere(Act::BuildShufflesFirst);
}

// ---------------------------------------------------------------------------
// What a campaign learns
// ---------------------------------------------------------------------------

#[test]
fn what_an_iteration_learned_reaches_every_agent_of_the_next() {
    let run = around(Act::FeedbackAddsLesson);
    assert_eq!(run.outcomes()[1], IterationOutcome::Merged);
    // The lesson is part of the iteration's books: it is merged with the
    // work, and nothing is judged again for it.
    assert!(run.step_result(2, "feedback.gates.1").is_none());
    let lessons = world::text(
        &run.sim.base_files(),
        treadmill_engine::names::LEARNINGS_FILE,
    )
    .unwrap();
    assert_eq!(lessons, format!("{}\n", agents::lesson(2)));

    let inner = run.sim.inner.borrow();
    for phase in ["plan", "build"] {
        let before = &inner.audit.prompts[&(2, phase)];
        assert!(
            before.contains("(`.treadmill/LEARNINGS.md` has no lessons yet.)"),
            "{phase}: {before}"
        );
    }
    for phase in ["plan", "build", "feedback"] {
        let after = &inner.audit.prompts[&(3, phase)];
        assert!(after.contains(&agents::lesson(2)), "{phase}: {after}");
        assert!(!after.contains("has no lessons yet"), "{phase}: {after}");
    }
}

#[test]
fn lessons_beyond_the_limit_are_passed_on_from_the_end() {
    // Each lesson is 58 bytes, and 59 with its line break. Two fit, three
    // do not.
    let config = config("breaker_threshold = 0\nlearnings_max_bytes = 120", "");
    let mut run = Run::new(&config, |_| Act::FeedbackAddsLesson);
    assert_eq!(run.drive(4), End::Finished);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 4]);
    let inner = run.sim.inner.borrow();

    let third = &inner.audit.prompts[&(3, "plan")];
    assert!(third.contains(&agents::lesson(1)), "{third}");
    assert!(third.contains(&agents::lesson(2)), "{third}");
    assert!(!third.contains("no more than"), "{third}");

    let fourth = &inner.audit.prompts[&(4, "plan")];
    assert!(
        fourth.contains(
            "(`.treadmill/LEARNINGS.md` is 173 bytes long, and no more than 120 are passed on."
        ),
        "{fourth}"
    );
    assert!(!fourth.contains(&agents::lesson(1)), "{fourth}");
    assert!(fourth.contains(&agents::lesson(2)), "{fourth}");
    assert!(fourth.contains(&agents::lesson(3)), "{fourth}");
    // Nothing is taken out of the file itself. That is for an agent to do,
    // and for a person to see.
    drop(inner);
    let lessons = world::text(
        &run.sim.base_files(),
        treadmill_engine::names::LEARNINGS_FILE,
    )
    .unwrap();
    assert_eq!(lessons.lines().count(), 4);
}

#[test]
fn a_campaign_can_keep_its_lessons_out_of_the_prompts() {
    let config = config("breaker_threshold = 0\nlearnings_max_bytes = 0", "");
    let mut run = Run::new(&config, |_| Act::FeedbackAddsLesson);
    assert_eq!(run.drive(2), End::Finished);
    let inner = run.sim.inner.borrow();
    let prompt = &inner.audit.prompts[&(2, "plan")];
    assert!(!prompt.contains(&agents::lesson(1)), "{prompt}");
    assert!(prompt.contains("loop.learnings_max_bytes is 0"), "{prompt}");
}

// ---------------------------------------------------------------------------
// The copy of the journal
// ---------------------------------------------------------------------------

/// [`plain_config`] for a campaign that keeps a copy of its journal at the
/// remote.
fn with_mirror() -> String {
    config("breaker_threshold = 0", "[ledger]\nmirror = \"branch\"\n")
}

#[test]
fn the_journal_is_copied_to_the_remote_from_one_iteration_to_the_next() {
    let mut run = Run::new(&with_mirror(), |_| Act::Good);
    assert_eq!(run.copy(), JournalCopy::default());
    for done in 1..=3 {
        assert_eq!(run.drive(done), End::Finished);
        assert_eq!(
            run.copy(),
            JournalCopy {
                ours: run.records(),
                foreign: 0
            },
            "after iteration {done}"
        );
    }
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    // Once before anything started, for the records the campaign began
    // with, and once for each iteration. A tick that finds the copy whole
    // sends nothing.
    assert_eq!(run.sim.inner.borrow().mirror_pushes, 4);
}

#[test]
fn what_was_written_between_ticks_is_copied_before_the_next_iteration_starts() {
    let mut run = Run::new(&with_mirror(), |_| Act::Good);
    assert_eq!(run.drive(1), End::Finished);

    // An operator pauses the campaign and resumes it. No tick ran in
    // between, so the copy does not have those two records.
    let now = run.sim.now();
    run.ledger.operator(
        now,
        &Event::CampaignPaused {
            reason: "a look".to_owned(),
        },
    );
    run.resume();
    let before = run.records();
    assert_eq!(run.copy().ours, before - 2);

    // A tick with time for one step: the iteration is open when it ends.
    run.options.time_limit = Some(Duration::from_secs(30));
    let report = run.tick().unwrap();
    assert_eq!(report.end, TickEnd::TimeLimit);
    assert!(run.ledger.state().current().is_some());
    // The copy got what was there when the tick began, and nothing of the
    // iteration that is open.
    assert!(run.records() > before);
    assert_eq!(run.copy().ours, before);

    // While the iteration is open the copy is looked at and not written.
    let pushes = run.sim.inner.borrow().mirror_pushes;
    let report = run.tick().unwrap();
    assert_eq!(report.end, TickEnd::TimeLimit);
    assert_eq!(report.warnings, Vec::<String>::new());
    assert!(run.ledger.state().current().is_some());
    assert_eq!(run.sim.inner.borrow().mirror_pushes, pushes);
    assert_eq!(run.copy().ours, before);

    assert_eq!(run.drive(2), End::Finished);
    assert_eq!(run.copy().ours, run.records());
}

#[test]
fn what_a_tick_writes_between_two_iterations_reaches_the_copy_before_it_rests() {
    let mut run = Run::new(&with_mirror(), |iter| {
        if iter == 1 {
            Act::BuildTouchesProtected
        } else {
            Act::Good
        }
    });
    // The change of the first iteration is left to a person. The tick
    // finds it waiting, although it may start no other iteration, writes
    // the wait down and rests. That is after the iteration was copied, and
    // the copy has the wait all the same.
    let report = run.tick().unwrap();
    assert_eq!(report.iterations, 1);
    assert_eq!(run.outcomes(), [IterationOutcome::Escalated]);
    assert!(
        matches!(report.end, TickEnd::Waiting { until: None, .. }),
        "{:?}",
        report.end
    );
    assert_eq!(run.copy().ours, run.records());

    // A tick that only looks at the change again has nothing to send.
    let pushes = run.sim.inner.borrow().mirror_pushes;
    let report = run.tick().unwrap();
    assert_eq!(report.records, 0);
    assert_eq!(run.sim.inner.borrow().mirror_pushes, pushes);
}

#[test]
fn a_copy_that_cannot_be_written_is_a_warning_and_holds_nothing_up() {
    let mut run = Run::new(&with_mirror(), |_| Act::Good);
    assert_eq!(run.drive(1), End::Finished);
    let had = run.copy();

    run.sim.inner.borrow_mut().mirror_down = true;
    let report = run.tick().unwrap();
    assert_eq!(report.end, TickEnd::IterationLimit);
    assert_eq!(report.iterations, 1);
    // It is said once, however often the tick tried, and it is not the
    // kind of trouble that makes a tick fail.
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        report.warnings[0].contains("treadmill/ledger")
            && report.warnings[0].contains("cannot be reached"),
        "{:?}",
        report.warnings
    );
    assert_eq!(report.trouble, None);
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 2]);
    assert!(matches!(run.ledger.state().status, CampaignStatus::Active));
    assert_eq!(run.copy(), had);

    // The branch is back: the next tick catches up before it starts
    // anything, with everything the copy missed.
    run.sim.inner.borrow_mut().mirror_down = false;
    run.options.time_limit = Some(Duration::from_secs(30));
    let before = run.records();
    let report = run.tick().unwrap();
    assert_eq!(report.warnings, Vec::<String>::new());
    assert!(run.ledger.state().current().is_some());
    assert_eq!(run.copy().ours, before);
}

/// The detail of the halt the campaign is in.
fn halted_for(run: &Run) -> String {
    match &run.ledger.state().status {
        CampaignStatus::Halted {
            reason: HaltReason::Fatal { detail },
            ..
        } => detail.clone(),
        other => panic!("not halted by the engine: {other:?}"),
    }
}

#[test]
fn a_campaign_that_was_taken_up_somewhere_else_halts_before_it_starts_anything() {
    let mut run = Run::new(&with_mirror(), |_| Act::Good);
    assert_eq!(run.drive(1), End::Finished);

    // The journal is restored from its copy on another machine, and the
    // campaign goes on there. This engine was thought lost; it is not.
    run.sim.somebody_takes_the_campaign_up();
    let (copy, world, recorded) = (run.copy(), run.sim.picture(), run.ledger.recorded);

    assert_eq!(run.drive(2), End::Idle(IdleReason::Halted));
    let detail = halted_for(&run);
    assert!(detail.contains("does not have"), "{detail}");
    assert!(detail.contains("another state directory"), "{detail}");
    // One record, the halt. Nothing was started, nothing in the world was
    // touched, and the copy is the other engine's still.
    assert_eq!(run.ledger.recorded, recorded + 1);
    assert_eq!(run.finished(), 1);
    assert!(run.ledger.state().current().is_none());
    assert_eq!(run.calls(2, Phase::Plan), 0);
    assert_eq!(run.sim.picture(), world);
    assert_eq!(run.copy(), copy);

    // Ticking a halted campaign does nothing at all, and resuming it does
    // not make the other history go away.
    assert_eq!(run.drive(2), End::Idle(IdleReason::Halted));
    assert_eq!(run.ledger.recorded, recorded + 1);
    run.resume();
    assert_eq!(run.drive(2), End::Idle(IdleReason::Halted));
    assert_eq!(run.finished(), 1);
    assert_eq!(run.calls(2, Phase::Plan), 0);
    assert_eq!(run.sim.picture(), world);
    assert_eq!(run.copy(), copy);
}

#[test]
fn a_campaign_taken_up_while_an_iteration_is_open_halts_where_it_stands() {
    let mut run = Run::new(&with_mirror(), |_| Act::Good);
    assert_eq!(run.drive(1), End::Finished);
    run.options.time_limit = Some(Duration::from_secs(30));
    run.tick().unwrap();
    assert!(run.ledger.state().current().is_some());

    run.sim.somebody_takes_the_campaign_up();
    let (copy, world, recorded) = (run.copy(), run.sim.picture(), run.ledger.recorded);
    let calls = run.calls(2, Phase::Plan) + run.calls(2, Phase::Build);

    assert_eq!(run.drive(2), End::Idle(IdleReason::Halted));
    halted_for(&run);
    // The iteration stays open, as far as it had got: no agent was called
    // for it again, and nothing of it reached the base branch.
    assert_eq!(run.ledger.recorded, recorded + 1);
    assert!(run.ledger.state().current().is_some());
    assert_eq!(run.finished(), 1);
    assert_eq!(
        run.calls(2, Phase::Plan) + run.calls(2, Phase::Build),
        calls
    );
    assert_eq!(run.sim.picture(), world);
    assert_eq!(run.copy(), copy);
}

#[test]
fn a_copy_somebody_else_wrote_to_during_an_iteration_halts_the_campaign_after_it() {
    let mut run = Run::new(&with_mirror(), |_| Act::Good);
    assert_eq!(run.drive(1), End::Finished);
    run.options.time_limit = Some(Duration::from_secs(30));
    run.tick().unwrap();
    assert!(run.ledger.state().current().is_some());
    let had = run.copy().ours;

    // The other engine shows up at the very moment this one comes to push
    // the records of its iteration.
    run.sim.inner.borrow_mut().mirror_taken_at_next_push = true;
    run.options = TickOptions {
        time_limit: None,
        max_iterations: Some(5),
        turns: None,
    };
    assert_eq!(run.drive(6), End::Idle(IdleReason::Halted));
    halted_for(&run);
    // The iteration that was under way came to its end: its merge was
    // there before anybody could know. Nothing was started after it, and
    // nothing of this journal was written over the other one's records.
    assert_eq!(run.finished(), 2);
    assert!(run.ledger.state().current().is_none());
    assert_eq!(run.calls(3, Phase::Plan), 0);
    assert_eq!(
        run.copy(),
        JournalCopy {
            ours: had,
            foreign: 1
        }
    );
}

#[test]
fn dying_anywhere_in_a_campaign_that_keeps_a_copy_of_its_journal_changes_nothing() {
    die_everywhere_in(&with_mirror(), Act::Good, &End::Finished);
}

#[test]
fn dying_again_and_again_changes_nothing_in_a_campaign_that_keeps_a_copy_of_its_journal() {
    dying_again_and_again(&config(
        "breaker_threshold = 0\nmax_phase_attempts = 1000",
        "[ledger]\nmirror = \"branch\"\n",
    ));
}

#[test]
fn scripts_drawn_at_random_keep_every_rule_in_a_campaign_that_keeps_a_copy_of_its_journal() {
    for seed in 0..40 {
        let mut run = Run::new(&with_mirror(), drawn(seed));
        assert_eq!(
            run.drive(25),
            End::Finished,
            "seed {seed}\n{}",
            run.story(30)
        );
        run.assert_tidy();
        assert_eq!(run.outcomes().len(), 25);
        // Whether the copy kept up is looked at after every tick.
        assert_eq!(run.copy().ours, run.records(), "seed {seed}");
    }
}

#[test]
fn a_world_that_stumbles_breaks_no_rule_in_a_campaign_that_keeps_a_copy_of_its_journal() {
    stumbling_through(&with_mirror());
}

// ---------------------------------------------------------------------------
// The place the campaign is steered from
// ---------------------------------------------------------------------------

/// [`plain_config`] for a campaign that a person can ask to rest through
/// an issue at its forge.
fn steered() -> String {
    config("breaker_threshold = 0", "control_issue = 7")
}

/// A steered campaign with one good iteration behind it, whose second
/// iteration goes as `act` says.
fn steered_before(act: Act) -> Run {
    let mut run = Run::new(
        &steered(),
        move |iter| {
            if iter == 2 { act } else { Act::Good }
        },
    );
    assert_eq!(run.drive(1), End::Finished);
    run
}

/// Whether a tick ended with the campaign resting because it was asked to.
fn rests(end: &TickEnd) -> bool {
    matches!(end, TickEnd::Waiting { until: None, reason } if reason == WAIT_STOP)
}

/// How often the forge merged the change of the branch `head`.
fn merges_of(run: &Run, head: &str) -> usize {
    run.sim
        .inner
        .borrow()
        .audit
        .merges
        .iter()
        .filter(|merge| merge.head_branch == head)
        .count()
}

fn note_writes(run: &Run) -> u64 {
    run.sim.inner.borrow().control.note_writes
}

#[test]
fn a_campaign_asked_to_rest_finishes_what_runs_and_starts_nothing_else() {
    let mut run = steered_before(Act::RestAskedDuringBuild);
    // The first look of the campaign found no signal, and said so where a
    // person would give one.
    let note = run.sim.control_note().unwrap();
    assert!(note.contains("**Not held back from here.**"), "{note}");
    assert!(
        note.contains("put the label `treadmill:stop` on this issue"),
        "{note}"
    );
    assert_eq!(note_writes(&run), 1);

    // A person asks while the builder is at work. The build is finished,
    // and the experiment does not start.
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}\n{}", report.end, run.story(20));
    let since = {
        let state = run.ledger.state();
        let iteration = state.current().unwrap();
        assert_eq!(iteration.iter, 2);
        assert!(iteration.phase(Phase::Build).has_passed());
        assert_eq!(iteration.current_phase(), Some(Phase::Experiment));
        assert_eq!(iteration.running_phase(), None);
        state.wait.as_ref().unwrap().since.to_rfc3339()
    };
    // The note says that the signal was taken, from when, and where the
    // campaign stands.
    let note = run.sim.control_note().unwrap();
    let second = since
        .split_once('.')
        .map_or(since.as_str(), |(whole, _)| whole);
    assert!(note.contains("**Resting.**"), "{note}");
    assert!(
        note.contains(&format!(
            "found the label `treadmill:stop` here at {}Z",
            second.trim_end_matches('Z')
        )),
        "{note}"
    );
    assert!(
        note.contains(
            "Iteration 2 is open and stays as it is. The engine goes on with its experiment \
             phase."
        ),
        "{note}"
    );
    assert_eq!(note_writes(&run), 2);

    // For as long as the signal is there, a tick looks and does nothing
    // else: no record, and no word added to the note.
    let records = run.records();
    for _ in 0..3 {
        run.sim.advance(Duration::from_secs(900));
        let report = run.tick().unwrap();
        assert!(rests(&report.end), "{:?}", report.end);
        assert_eq!(report.records, 0);
    }
    assert_eq!(run.records(), records);
    assert_eq!(note_writes(&run), 2);

    // The signal is taken off, and the campaign goes on by itself. Nobody
    // resumes it.
    run.sim.person_lets_it_go_on();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    let note = run.sim.control_note().unwrap();
    assert!(note.contains("**Not held back from here.**"), "{note}");
    assert_eq!(note_writes(&run), 3);
    run.assert_tidy();
}

#[test]
fn a_campaign_asked_to_rest_before_a_merge_keeps_the_change_out_of_the_base_branch() {
    let mut run = steered_before(Act::RestAskedBeforeMerge);
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}\n{}", report.end, run.story(20));

    // Everything before the merge is done, and the merge was not asked for.
    assert!(run.step_result(2, "feedback.ready").is_some());
    let events = run.ledger.events.as_ref().unwrap();
    assert!(!events.iter().any(|event| {
        matches!(event, Event::StepIntent { iter: 2, key, .. } if key.starts_with("feedback.merge."))
    }));
    assert_eq!(merges_of(&run, "treadmill/i000002"), 0);
    assert!(!base_has(&run, &agents::work_file("task-000002")));
    // The phase was let go of, and the record says what for.
    let let_go = events.iter().rev().find_map(|event| match event {
        Event::PhaseSuspended {
            iter: 2,
            phase: Phase::Feedback,
            reason,
        } => Some(reason.clone()),
        _ => None,
    });
    assert_eq!(
        let_go.as_deref(),
        Some(
            "the campaign was asked to rest: the label `treadmill:stop` is on issue #7 of \
             sim/remote"
        )
    );
    let note = run.sim.control_note().unwrap();
    assert!(
        note.contains("The engine goes on with its feedback phase."),
        "{note}"
    );

    for _ in 0..2 {
        run.sim.advance(Duration::from_secs(900));
        assert!(rests(&run.tick().unwrap().end));
        assert_eq!(merges_of(&run, "treadmill/i000002"), 0);
    }

    run.sim.person_lets_it_go_on();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    assert_eq!(merges_of(&run, "treadmill/i000002"), 1);
    run.assert_tidy();
}

#[test]
fn a_campaign_asked_to_rest_between_two_iterations_starts_none() {
    let mut run = steered_before(Act::RestAskedBeforeItStarts);
    let records = run.records();
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}\n{}", report.end, run.story(20));
    assert!(run.ledger.state().current().is_none());
    assert_eq!(run.finished(), 1);
    // The wait is all that is on record of it.
    assert_eq!(run.records(), records + 1);
    let note = run.sim.control_note().unwrap();
    assert!(
        note.contains("No iteration is open. The next one is iteration 2."),
        "{note}"
    );

    run.sim.person_lets_it_go_on();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
}

#[test]
fn a_campaign_asked_to_rest_as_an_iteration_ends_finishes_it_and_starts_no_other() {
    let mut run = steered_before(Act::RestAskedAfterMerge);
    // The person asks in the moment after the merge. What is left of the
    // iteration is done: the look at what was merged, the clearing away.
    let report = run.tick().unwrap();
    assert_eq!(report.end, TickEnd::IterationLimit, "{}", run.story(20));
    assert!(run.sim.asked_to_rest());
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 2]);
    assert_eq!(
        run.step_result(2, "feedback.verify").unwrap()["result"],
        "judged"
    );
    run.assert_tidy();

    // The next iteration does not start.
    let records = run.records();
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}\n{}", report.end, run.story(20));
    assert!(run.ledger.state().current().is_none());
    assert_eq!(run.records(), records + 1);

    run.sim.person_lets_it_go_on();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
}

#[test]
fn a_request_to_rest_that_comes_while_a_merge_waits_to_be_tried_again_is_kept() {
    let mut run = steered_before(Act::RestAskedWhileMergeWaits);
    // The forge cannot be reached when the merge is asked for, and the
    // engine waits to try again. By then a person has asked for rest.
    let report = run.tick().unwrap();
    let TickEnd::Waiting {
        until: Some(until),
        reason,
    } = &report.end
    else {
        panic!("{:?}\n{}", report.end, run.story(20));
    };
    assert_eq!(reason, WAIT_ERROR);
    assert!(run.sim.asked_to_rest());
    run.sim.wait_until(*until);

    // The engine takes the phase up again whoever asks for rest, because
    // a request to merge was made and may have arrived. It finds the
    // change open, and does not ask a second time.
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}\n{}", report.end, run.story(20));
    assert_eq!(merges_of(&run, "treadmill/i000002"), 0);
    assert_eq!(run.finished(), 1);

    run.sim.person_lets_it_go_on();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    assert_eq!(merges_of(&run, "treadmill/i000002"), 1);
    run.assert_tidy();
}

#[test]
fn what_follows_a_merge_is_not_put_off_for_a_request_to_rest() {
    // The merge breaks the base branch, and its answer is lost. While the
    // engine waits to ask again, a person asks the campaign to rest.
    let mut run = steered_before(Act::LandsBrokenAnswerLost);
    let report = run.tick().unwrap();
    let TickEnd::Waiting {
        until: Some(until),
        reason,
    } = &report.end
    else {
        panic!("{:?}\n{}", report.end, run.story(20));
    };
    assert_eq!(reason, WAIT_ERROR);
    assert!(run.sim.wrong_with_base().is_some());
    run.sim.person_asks_to_rest();
    run.sim.wait_until(*until);

    // The base branch is looked at and the merge undone all the same. The
    // campaign rests once that is over, before the next iteration.
    let report = run.tick().unwrap();
    assert_eq!(run.outcomes()[1], IterationOutcome::Reverted);
    assert_eq!(run.sim.wrong_with_base(), None);
    assert_eq!(merges_of(&run, "treadmill/revert-i000002"), 1);

    // An iteration that failed is followed by a pause of its own, and the
    // engine looks when that is over.
    let TickEnd::Waiting {
        until: Some(until), ..
    } = &report.end
    else {
        panic!("{:?}\n{}", report.end, run.story(20));
    };
    run.sim.wait_until(*until);
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}", report.end);
    assert!(run.ledger.state().current().is_none());
    run.sim.person_lets_it_go_on();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
}

#[test]
fn a_request_to_rest_is_heard_while_the_campaign_waits_for_a_person() {
    let mut run = Run::new(&steered(), |iter| {
        if iter == 1 {
            Act::BuildTouchesProtected
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(1), End::Finished);
    let waits_for_review = |end: &TickEnd| matches!(end, TickEnd::Waiting { until: None, reason } if reason == WAIT_REVIEW);
    let report = run.tick().unwrap();
    assert!(waits_for_review(&report.end), "{:?}", report.end);
    let note = run.sim.control_note().unwrap();
    assert!(note.contains("**Not held back from here.**"), "{note}");

    // The campaign starts nothing while the change is open, so nothing is
    // there to be held back. The person who asks reads that they were
    // heard all the same.
    run.sim.person_asks_to_rest();
    let records = run.records();
    let report = run.tick().unwrap();
    assert!(waits_for_review(&report.end), "{:?}", report.end);
    let note = run.sim.control_note().unwrap();
    assert!(note.contains("**Resting.**"), "{note}");
    assert!(
        note.contains("found the label `treadmill:stop` here and starts nothing"),
        "{note}"
    );
    assert!(
        note.contains(
            "No iteration is open. The next one is iteration 2. A change of an earlier \
             iteration waits for a person as well"
        ),
        "{note}"
    );
    // The note says the same from one tick to the next, and is written
    // once.
    let written = note_writes(&run);
    for _ in 0..3 {
        run.sim.advance(Duration::from_secs(900));
        let report = run.tick().unwrap();
        assert!(waits_for_review(&report.end), "{:?}", report.end);
        assert_eq!(report.warnings, Vec::<String>::new());
    }
    assert_eq!(note_writes(&run), written);
    assert_eq!(run.records(), records);

    // The person decides about the change, and the campaign rests on: for
    // the signal now, and the note says from when.
    run.sim.person_closes(1);
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}\n{}", report.end, run.story(20));
    let note = run.sim.control_note().unwrap();
    assert!(
        note.contains("found the label `treadmill:stop` here at "),
        "{note}"
    );
    assert!(run.ledger.state().current().is_none());

    run.sim.person_lets_it_go_on();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
}

#[test]
fn a_place_that_cannot_be_read_while_nothing_would_start_is_a_warning() {
    let mut run = Run::new(&steered(), |iter| {
        if iter == 1 {
            Act::BuildTouchesProtected
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(1), End::Finished);
    let waits_for_review = |end: &TickEnd| matches!(end, TickEnd::Waiting { until: None, reason } if reason == WAIT_REVIEW);
    assert!(waits_for_review(&run.tick().unwrap().end));

    run.sim.inner.borrow_mut().control.unreadable = true;
    let report = run.tick().unwrap();
    assert!(waits_for_review(&report.end), "{:?}", report.end);
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        report.warnings[0]
            .starts_with("the place the campaign is steered from could not be read: ")
            && report.warnings[0].contains("the control issue cannot be read"),
        "{:?}",
        report.warnings
    );

    // Once something would start, it is no longer a warning.
    run.sim.person_closes(1);
    assert!(run.tick().is_err());
    assert_eq!(run.finished(), 1);
    assert!(run.ledger.state().current().is_none());
}

#[test]
fn a_campaign_without_such_a_place_looks_for_no_signal_and_writes_no_note() {
    for act in [
        Act::RestAskedDuringBuild,
        Act::RestAskedBeforeMerge,
        Act::RestAskedBeforeItStarts,
        Act::RestAskedWhileMergeWaits,
        Act::RestAskedAfterMerge,
    ] {
        let run = around(act);
        assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3], "{act:?}");
        let inner = run.sim.inner.borrow();
        assert_eq!(inner.control.looks, 0, "{act:?}");
        assert!(inner.control.notes.is_empty(), "{act:?}");
    }
}

#[test]
fn a_place_that_cannot_be_read_holds_the_campaign_back_like_a_request_would() {
    let mut run = steered_before(Act::Good);
    run.sim.inner.borrow_mut().control.unreadable = true;
    let records = run.records();
    for _ in 0..3 {
        let error = run.tick().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the control issue cannot be read"),
            "{error}"
        );
        run.sim.advance(Duration::from_secs(300));
    }
    // Nothing was started, and nothing written down.
    assert!(run.ledger.state().current().is_none());
    assert_eq!(run.records(), records);

    run.sim.inner.borrow_mut().control.unreadable = false;
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
}

#[test]
fn a_place_that_cannot_be_read_before_a_merge_keeps_the_change_out_of_the_base_branch() {
    let mut run = steered_before(Act::PlaceDarkBeforeMerge);
    let report = run.tick().unwrap();
    assert_eq!(report.end, TickEnd::Interrupted, "{}", run.story(20));
    let trouble = report.trouble.unwrap_or_default();
    assert!(
        trouble.contains("the control issue cannot be read"),
        "{trouble}"
    );
    assert_eq!(merges_of(&run, "treadmill/i000002"), 0);
    assert!(run.step_result(2, "feedback.ready").is_some());

    // The next tick does not get into the phase: it cannot look either.
    run.sim.advance(Duration::from_secs(300));
    assert!(run.tick().is_err());
    assert_eq!(merges_of(&run, "treadmill/i000002"), 0);

    run.sim.inner.borrow_mut().control.unreadable = false;
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
    run.assert_tidy();
}

#[test]
fn a_forge_out_of_requests_at_the_look_is_waited_for() {
    let mut run = steered_before(Act::Good);
    run.sim.inner.borrow_mut().control.limit_next_look = true;
    let report = run.tick().unwrap();
    assert!(
        matches!(
            &report.end,
            TickEnd::Waiting { until: Some(_), reason } if reason == WAIT_RATE_LIMIT
        ),
        "{:?}",
        report.end
    );
    assert!(run.ledger.state().current().is_none());
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
    assert_eq!(run.outcomes(), [IterationOutcome::Merged; 3]);
}

#[test]
fn a_note_that_cannot_be_written_is_a_warning_and_holds_nothing_up() {
    let mut run = Run::new(&steered(), |iter| {
        if iter == 2 {
            Act::RestAskedBeforeItStarts
        } else {
            Act::Good
        }
    });
    run.sim.inner.borrow_mut().control.notes_refused = true;
    let report = run.tick().unwrap();
    assert_eq!(report.end, TickEnd::IterationLimit);
    // Said once for the tick, however often the engine looked.
    assert_eq!(
        report.warnings,
        [
            "the engine's note on issue #7 of sim/remote could not be written: the control issue \
          takes no comment"
        ]
    );
    assert_eq!(run.outcomes(), [IterationOutcome::Merged]);

    // A request to rest is taken all the same.
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}", report.end);
    assert_eq!(report.warnings.len(), 1);
    assert_eq!(run.sim.control_note(), None);

    // The first tick that can write says what it finds, and from when.
    run.sim.inner.borrow_mut().control.notes_refused = false;
    let since = run.ledger.state().wait.as_ref().unwrap().since;
    run.sim.advance(Duration::from_secs(900));
    let report = run.tick().unwrap();
    assert!(rests(&report.end), "{:?}", report.end);
    assert_eq!(report.warnings, Vec::<String>::new());
    let note = run.sim.control_note().unwrap();
    assert!(note.contains("**Resting.**"), "{note}");
    let since = since.to_rfc3339();
    let second = since
        .split_once('.')
        .map_or(since.as_str(), |(whole, _)| whole);
    assert!(note.contains(second.trim_end_matches('Z')), "{note}");

    run.sim.person_lets_it_go_on();
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(30));
}

#[test]
fn a_change_left_to_a_person_is_marked_for_one() {
    let run = around(Act::BuildTouchesProtected);
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    assert!(run.sim.flagged("treadmill/i000002"));
    assert_eq!(
        run.step_result(2, "feedback.comment").unwrap()["flagged"],
        true
    );
    // What the engine merges by itself is nobody's to look at.
    assert!(!run.sim.flagged("treadmill/i000001"));
    assert!(!run.sim.flagged("treadmill/i000003"));
}

#[test]
fn the_undoing_of_a_merge_that_is_left_to_a_person_is_marked_for_one() {
    let mut run = Run::new(&without_auto_revert(), |iter| {
        if iter == 2 {
            Act::LandsBroken
        } else {
            Act::Good
        }
    });
    assert_eq!(run.drive(2), End::Finished, "{}", run.story(40));
    assert!(run.sim.flagged("treadmill/revert-i000002"));
    // The merged change is past deciding.
    assert!(!run.sim.flagged("treadmill/i000002"));
    assert_eq!(
        run.step_result(2, "feedback.comment").unwrap()["flagged"],
        true
    );
}

#[test]
fn a_forge_that_takes_no_mark_does_not_keep_a_change_from_a_person() {
    let mut run = Run::new(&plain_config(), |iter| {
        if iter == 2 {
            Act::BuildTouchesProtected
        } else {
            Act::Good
        }
    });
    run.sim.inner.borrow_mut().control.flags_refused = true;
    assert_eq!(run.drive(3), End::Finished, "{}", run.story(40));
    assert_eq!(run.outcomes()[1], IterationOutcome::Escalated);
    let said = run.step_result(2, "feedback.comment").unwrap();
    assert_eq!(said["flagged"], false);
    assert_eq!(
        said["not_flagged"],
        "the forge answered 403: the token may not write labels"
    );
    assert!(!run.sim.flagged("treadmill/i000002"));
}

#[test]
fn dying_anywhere_in_a_campaign_that_is_steered_changes_nothing() {
    die_everywhere_in(&steered(), Act::Good, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_campaign_is_asked_to_rest_in_a_phase_changes_nothing() {
    die_everywhere_in(&steered(), Act::RestAskedDuringBuild, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_campaign_is_asked_to_rest_before_a_merge_changes_nothing() {
    die_everywhere_in(&steered(), Act::RestAskedBeforeMerge, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_campaign_is_asked_to_rest_between_iterations_changes_nothing() {
    die_everywhere_in(&steered(), Act::RestAskedBeforeItStarts, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_campaign_is_asked_to_rest_as_a_merge_waits_changes_nothing() {
    die_everywhere_in(&steered(), Act::RestAskedWhileMergeWaits, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_campaign_is_asked_to_rest_after_a_merge_changes_nothing() {
    die_everywhere_in(&steered(), Act::RestAskedAfterMerge, &End::Finished);
}

#[test]
fn dying_anywhere_while_a_merge_is_undone_in_a_campaign_that_is_steered_changes_nothing() {
    die_everywhere_in(&steered(), Act::LandsBrokenAnswerLost, &End::Finished);
}

#[test]
fn dying_again_and_again_changes_nothing_in_a_campaign_that_is_steered() {
    dying_again_and_again(&config(
        "breaker_threshold = 0\nmax_phase_attempts = 1000",
        "control_issue = 7",
    ));
}

#[test]
fn scripts_drawn_at_random_keep_every_rule_in_a_campaign_that_is_steered() {
    let mut rested = 0;
    for seed in 0..50 {
        let mut run = Run::new(&steered(), drawn(seed));
        assert_eq!(
            run.drive(25),
            End::Finished,
            "seed {seed}\n{}",
            run.story(30)
        );
        run.assert_tidy();
        assert_eq!(run.outcomes().len(), 25);
        rested += run
            .ledger
            .events
            .as_ref()
            .unwrap()
            .iter()
            .filter(|event| matches!(event, Event::WaitSet { reason, .. } if reason == WAIT_STOP))
            .count();
    }
    // The scripts ask for rest often enough for this to be a test of it.
    assert!(rested > 40, "{rested}");
}

#[test]
fn a_world_that_stumbles_breaks_no_rule_in_a_campaign_that_is_steered() {
    stumbling_through(&steered());
}

// ---------------------------------------------------------------------------
// Long runs
// ---------------------------------------------------------------------------

#[test]
fn scripts_drawn_at_random_keep_every_rule() {
    for seed in 0..60 {
        let mut run = Run::new(&plain_config(), drawn(seed));
        assert_eq!(
            run.drive(25),
            End::Finished,
            "seed {seed}\n{}",
            run.story(30)
        );
        run.assert_tidy();
        // Every kind of ending shows up somewhere in sixty scripts; that
        // each run reached its end is what is asserted here. The rules are
        // checked inside the world and the ledger while it runs.
        assert_eq!(run.outcomes().len(), 25);
    }
}

#[test]
fn scripts_drawn_at_random_keep_every_rule_in_a_campaign_that_measures() {
    let mut turned_down = 0;
    for seed in 0..60 {
        let mut run = Run::new(&with_metrics(), drawn(seed));
        assert_eq!(
            run.drive(25),
            End::Finished,
            "seed {seed}\n{}",
            run.story(30)
        );
        run.assert_tidy();
        assert_eq!(run.outcomes().len(), 25);
        // The rule about metrics is checked inside the world at every
        // merge. What is looked at here is where the campaign ends up.
        let score = run.sim.base_value(SCORE).unwrap();
        assert!(score >= 80.0, "seed {seed}: the score ended at {score}");
        assert!(!base_has(&run, "bench.out"), "seed {seed}");
        turned_down += (1..=25)
            .filter(|iter| run.failure(*iter, Phase::Experiment) == Some(FailureKind::Regression))
            .count();
    }
    // The scripts do try.
    assert!(turned_down > 10, "{turned_down} changes were turned down");
}

#[test]
fn a_world_that_stumbles_slows_the_campaign_and_breaks_no_rule() {
    stumbling_through(&plain_config());
}

#[test]
fn a_world_that_stumbles_breaks_no_rule_in_a_campaign_that_measures() {
    stumbling_through(&with_metrics());
}

fn stumbling_through(config: &str) {
    for seed in 0..25 {
        let mut run = Run::new(config, drawn(seed));
        run.stumbling = true;
        // Three operations in a hundred fail, before or after they took
        // effect.
        run.sim.faults.stumble(seed + 77, 30);
        assert_eq!(
            run.drive(15),
            End::Finished,
            "seed {seed}\n{}",
            run.story(30)
        );
        assert_eq!(run.outcomes().len(), 15);

        // In a world that has stopped stumbling the campaign is as good as
        // new.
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

/// Runs `iterations` iterations of a random script, with a person who
/// tidies the repository now and then, and checks that nothing grows with
/// the number of iterations.
fn long_run(iterations: u64) {
    long_run_of(Run::build(&plain_config(), drawn(4242), false), iterations);
}

/// A long run of `run`, which is returned as it is at the end.
fn long_run_of(mut run: Run, iterations: u64) -> Run {
    const WINDOW: u64 = 40;
    let mut most_objects = 0;
    let mut most_notes = 0;
    let mut most_files = 0;
    let mut done = 0;
    while done < iterations {
        done = (done + WINDOW).min(iterations);
        assert_eq!(run.drive(done), End::Finished, "after {done} iterations");
        run.assert_tidy();

        // Somebody archives the documents of old iterations and the items
        // that are done, and the world forgets what nobody can ask for.
        let oldest = done.saturating_sub(WINDOW);
        run.sim.person_prunes(|path| {
            let old_document = path
                .strip_prefix(".treadmill/iterations/")
                .and_then(|rest| rest.split('/').next())
                .and_then(|number| number.parse::<u64>().ok())
                .is_some_and(|iter| iter <= oldest);
            let old_work = path
                .strip_prefix("src/task-")
                .or_else(|| path.strip_prefix("src/elsewhere-"))
                .or_else(|| path.strip_prefix(".treadmill/backlog/task-"))
                .or_else(|| path.strip_prefix(".treadmill/backlog/again-"))
                .and_then(|rest| rest.split('.').next())
                .and_then(|number| number.parse::<u64>().ok())
                .is_some_and(|iter| iter <= oldest);
            !old_document && !old_work
        });
        // A forge does not forget a change that somebody still has to hear
        // about, however far the other lanes have come meanwhile.
        let waiting: Vec<u64> = run.ledger.state().waits.keys().copied().collect();
        run.sim.forget_before(oldest, &waiting);
        // Whatever an act leaves for each iteration has to be on the list
        // above. What is not makes a short run no worse and a long one
        // fail in its last minute.
        for path in run.sim.base_files().keys() {
            let of_an_old_one = path
                .split(|c: char| !c.is_ascii_digit())
                .filter(|digits| digits.len() == 6)
                .filter_map(|digits| digits.parse::<u64>().ok())
                .any(|iter| iter <= oldest);
            assert!(!of_an_old_one, "{path} is left after {done} iterations");
        }
        most_objects = most_objects.max(run.sim.objects());
        most_notes = most_notes.max(run.sim.notes());
        most_files = most_files.max(run.sim.base_files().len());
    }

    let totals = run.ledger.state().totals;
    assert_eq!(totals.iterations, iterations);
    assert_eq!(
        totals.merged
            + totals.rejected
            + totals.abandoned
            + totals.escalated
            + totals.reverted
            + totals.broken,
        iterations
    );
    // Most iterations of the script are good ones.
    assert!(totals.merged * 2 > iterations, "{totals:?}");
    // What the world and the ledger hold does not depend on how long the
    // campaign has been running.
    assert!(most_objects < 1_000, "{most_objects} objects");
    assert!(most_notes < 2_000, "{most_notes} notes");
    assert!(most_files < 500, "{most_files} files on the base branch");
    let state = serde_json::to_string(run.ledger.state()).unwrap();
    assert!(
        state.len() < 64 * 1024,
        "the state is {} bytes",
        state.len()
    );
    run
}

#[test]
fn two_thousand_iterations_stay_in_bounds() {
    long_run(2_000);
}

/// The long version, for a release build:
/// `cargo test --release -p treadmill-engine --test simulation -- --ignored`
#[test]
#[ignore = "takes minutes without optimisation"]
fn a_hundred_thousand_iterations_stay_in_bounds() {
    long_run(100_000);
}

/// What 1.0 asks for. More than a machine that checks every commit has
/// time for:
/// `cargo test --release -p treadmill-engine --test simulation -- --ignored a_million`
#[test]
#[ignore = "takes more than an hour"]
fn a_million_iterations_stay_in_bounds() {
    long_run(1_000_000);
}
