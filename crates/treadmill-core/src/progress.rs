//! Noticing that attempts have stopped getting anywhere.
//!
//! The build phase is a loop: the agent changes the working tree, the gates
//! run, and if they fail the agent tries again. Left alone, an agent can
//! spend a whole budget "fixing" the same failure, or flip between two
//! versions of a file for ever. After each attempt the engine reduces what
//! happened to two [`Fingerprint`]s, the tree and the failure, and a
//! [`Tracker`] says whether the sequence so far still looks like progress.
//!
//! | Rule | Fires when | Default |
//! |---|---|---|
//! | [`Stall::UnchangedTree`] | attempts in a row left the tree as it was | 2 |
//! | [`Stall::Oscillation`] | the tree is back at a state it had left | on |
//! | [`Stall::SameFailure`] | attempts in a row failed in the same way | 3 |
//!
//! The oscillation rule is the one that catches A → B → A, which a rule
//! about "the same change three times" never sees.

use serde::Serialize;

use crate::fingerprint::Fingerprint;
use crate::normalize::normalize_output;

/// Thresholds of the no-progress rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct NoProgressPolicy {
    /// Attempts in a row that may leave the tree unchanged before the loop
    /// is stopped. Zero disables the rule.
    pub unchanged_tree: u32,
    /// Attempts in a row that may fail with the same fingerprint before the
    /// loop is stopped. Zero disables the rule.
    pub same_failure: u32,
    /// Whether returning to an earlier tree stops the loop.
    pub oscillation: bool,
}

impl Default for NoProgressPolicy {
    fn default() -> Self {
        Self {
            unchanged_tree: 2,
            same_failure: 3,
            oscillation: true,
        }
    }
}

/// What one attempt left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct Attempt {
    /// The working tree after the attempt.
    pub tree: Fingerprint,
    /// How the gates failed after the attempt. `None` when they passed.
    pub failure: Option<Fingerprint>,
}

/// Why a sequence of attempts counts as stuck.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum Stall {
    /// The last `attempts` attempts changed nothing.
    UnchangedTree {
        /// Length of the run.
        attempts: u32,
    },
    /// The tree after this attempt equals the tree after an earlier one,
    /// with something different in between.
    Oscillation {
        /// The earlier attempt whose tree came back. Zero is the tree the
        /// loop started from.
        returned_to: u32,
    },
    /// The last `attempts` attempts failed in the same way.
    SameFailure {
        /// Length of the run.
        attempts: u32,
    },
}

impl std::fmt::Display for Stall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnchangedTree { attempts } => {
                write!(f, "{attempts} attempts in a row changed nothing")
            }
            Self::Oscillation { returned_to: 0 } => {
                f.write_str("the tree is back where the loop started")
            }
            Self::Oscillation { returned_to } => {
                write!(f, "the tree is back where attempt {returned_to} left it")
            }
            Self::SameFailure { attempts } => {
                write!(f, "{attempts} attempts in a row failed in the same way")
            }
        }
    }
}

/// Follows the attempts of one loop.
///
/// The tracker holds nothing that cannot be rebuilt: feeding the recorded
/// attempts of a phase to a fresh tracker gives the same answers, which is
/// how a resumed engine picks up where a dead one stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tracker {
    policy: NoProgressPolicy,
    /// The starting tree, then the tree after each attempt.
    trees: Vec<Fingerprint>,
    unchanged_run: u32,
    last_failure: Option<Fingerprint>,
    failure_run: u32,
}

impl Tracker {
    /// Starts tracking a loop whose working tree is `start`.
    #[must_use]
    pub fn new(policy: NoProgressPolicy, start: Fingerprint) -> Self {
        Self {
            policy,
            trees: vec![start],
            unchanged_run: 0,
            last_failure: None,
            failure_run: 0,
        }
    }

    /// How many attempts have been observed.
    #[must_use]
    pub fn attempts(&self) -> u32 {
        u32::try_from(self.trees.len() - 1).unwrap_or(u32::MAX)
    }

    /// Takes the next attempt and says whether the loop is stuck.
    ///
    /// When more than one rule fires, oscillation is reported first, then
    /// the unchanged tree, then the repeated failure: the earlier ones say
    /// more about what went wrong.
    pub fn observe(&mut self, attempt: &Attempt) -> Option<Stall> {
        let previous = self.trees.last().copied();
        let unchanged = previous == Some(attempt.tree);
        let seen_before = if unchanged {
            None
        } else {
            self.trees.iter().position(|tree| *tree == attempt.tree)
        };
        self.trees.push(attempt.tree);
        self.unchanged_run = if unchanged { self.unchanged_run + 1 } else { 0 };

        self.failure_run = match attempt.failure {
            None => 0,
            Some(failure) if self.last_failure == Some(failure) => self.failure_run + 1,
            Some(_) => 1,
        };
        self.last_failure = attempt.failure;

        if let Some(position) = seen_before
            && self.policy.oscillation
        {
            return Some(Stall::Oscillation {
                returned_to: u32::try_from(position).unwrap_or(u32::MAX),
            });
        }
        let reached = |run: u32, threshold: u32| threshold > 0 && run >= threshold;
        if reached(self.unchanged_run, self.policy.unchanged_tree) {
            return Some(Stall::UnchangedTree {
                attempts: self.unchanged_run,
            });
        }
        if reached(self.failure_run, self.policy.same_failure) {
            return Some(Stall::SameFailure {
                attempts: self.failure_run,
            });
        }
        None
    }
}

/// Finds the first attempt at which the loop counts as stuck.
///
/// Returns the 1-based number of that attempt and the rule that fired.
#[must_use]
pub fn detect_stall(
    policy: NoProgressPolicy,
    start: Fingerprint,
    attempts: &[Attempt],
) -> Option<(u32, Stall)> {
    let mut tracker = Tracker::new(policy, start);
    attempts.iter().find_map(|attempt| {
        tracker
            .observe(attempt)
            .map(|stall| (tracker.attempts(), stall))
    })
}

/// One gate that failed, as input to [`failure_fingerprint`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FailedGate<'a> {
    /// The gate's name.
    pub name: &'a str,
    /// How its run ended: `exited`, `timed_out`, `stalled`, and so on.
    pub end: &'a str,
    /// What it printed.
    pub output: &'a str,
}

/// The shape of a failure: which gates failed, how, and what they said.
///
/// The output is passed through [`normalize_output`] with `roots`, so two
/// runs that fail for the same reason get the same fingerprint. The order of
/// `failed` does not matter.
///
/// A gate that did not exit by itself (it timed out, stalled or flooded its
/// output) is identified by its name and by how it ended only. Where such a
/// gate was cut off is an accident of timing, and so is what it had printed
/// by then.
#[must_use]
pub fn failure_fingerprint(failed: &[FailedGate<'_>], roots: &[&str]) -> Fingerprint {
    let mut parts: Vec<[String; 3]> = failed
        .iter()
        .map(|gate| {
            let output = if gate.end == "exited" {
                normalize_output(gate.output, roots)
            } else {
                String::new()
            };
            [gate.name.to_owned(), gate.end.to_owned(), output]
        })
        .collect();
    parts.sort();
    let fields: Vec<&str> = parts.iter().flatten().map(String::as_str).collect();
    Fingerprint::of(&fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str) -> Fingerprint {
        Fingerprint::of(&["tree", name])
    }

    fn failing(tree_name: &str, failure: &str) -> Attempt {
        Attempt {
            tree: tree(tree_name),
            failure: Some(Fingerprint::of(&["failure", failure])),
        }
    }

    /// Feeds `(tree, failure)` pairs and returns what each attempt reported.
    fn run(policy: NoProgressPolicy, start: &str, attempts: &[(&str, &str)]) -> Vec<Option<Stall>> {
        let mut tracker = Tracker::new(policy, tree(start));
        attempts
            .iter()
            .map(|(tree_name, failure)| tracker.observe(&failing(tree_name, failure)))
            .collect()
    }

    #[test]
    fn steady_change_with_changing_failures_is_progress() {
        let results = run(
            NoProgressPolicy::default(),
            "a",
            &[("b", "1"), ("c", "2"), ("d", "3"), ("e", "4"), ("f", "5")],
        );
        assert_eq!(results, vec![None; 5]);
    }

    #[test]
    fn an_unchanged_tree_is_tolerated_once_and_stopped_the_second_time() {
        let results = run(NoProgressPolicy::default(), "a", &[("a", "1"), ("a", "2")]);
        assert_eq!(
            results,
            vec![None, Some(Stall::UnchangedTree { attempts: 2 })]
        );
        // A change in between starts the count again.
        let results = run(
            NoProgressPolicy::default(),
            "a",
            &[("a", "1"), ("b", "2"), ("b", "3"), ("c", "4"), ("c", "5")],
        );
        assert_eq!(results, vec![None; 5]);
    }

    #[test]
    fn going_back_to_an_earlier_tree_is_stopped_at_once() {
        // A → B → A: back at the start.
        let results = run(NoProgressPolicy::default(), "a", &[("b", "1"), ("a", "2")]);
        assert_eq!(
            results,
            vec![None, Some(Stall::Oscillation { returned_to: 0 })]
        );
        // A → B → C → B: back at attempt 1.
        let results = run(
            NoProgressPolicy::default(),
            "a",
            &[("b", "1"), ("c", "2"), ("b", "3")],
        );
        assert_eq!(results[2], Some(Stall::Oscillation { returned_to: 1 }));
        // A longer cycle is caught when it closes.
        let results = run(
            NoProgressPolicy::default(),
            "a",
            &[("b", "1"), ("c", "2"), ("d", "3"), ("e", "4"), ("c", "5")],
        );
        assert_eq!(results[..4], [None; 4]);
        assert_eq!(results[4], Some(Stall::Oscillation { returned_to: 2 }));
    }

    #[test]
    fn the_same_failure_three_times_is_stopped_even_while_the_tree_changes() {
        let results = run(
            NoProgressPolicy::default(),
            "a",
            &[("b", "same"), ("c", "same"), ("d", "same")],
        );
        assert_eq!(
            results,
            vec![None, None, Some(Stall::SameFailure { attempts: 3 })]
        );
        // A different failure in between starts the count again.
        let results = run(
            NoProgressPolicy::default(),
            "a",
            &[("b", "x"), ("c", "x"), ("d", "y"), ("e", "x"), ("f", "x")],
        );
        assert_eq!(results, vec![None; 5]);
    }

    #[test]
    fn a_passing_attempt_breaks_a_run_of_failures() {
        let mut tracker = Tracker::new(NoProgressPolicy::default(), tree("a"));
        assert_eq!(tracker.observe(&failing("b", "x")), None);
        assert_eq!(tracker.observe(&failing("c", "x")), None);
        let passed = Attempt {
            tree: tree("d"),
            failure: None,
        };
        assert_eq!(tracker.observe(&passed), None);
        assert_eq!(tracker.observe(&failing("e", "x")), None);
        assert_eq!(tracker.observe(&failing("f", "x")), None);
        assert_eq!(tracker.attempts(), 5);
    }

    #[test]
    fn each_rule_can_be_switched_off() {
        let off = NoProgressPolicy {
            unchanged_tree: 0,
            same_failure: 0,
            oscillation: false,
        };
        let results = run(
            off,
            "a",
            &[("a", "x"), ("a", "x"), ("b", "x"), ("a", "x"), ("a", "x")],
        );
        assert_eq!(results, vec![None; 5]);

        let only_failures = NoProgressPolicy {
            same_failure: 2,
            ..off
        };
        let results = run(only_failures, "a", &[("b", "x"), ("a", "x")]);
        assert_eq!(results[1], Some(Stall::SameFailure { attempts: 2 }));
    }

    #[test]
    fn oscillation_is_reported_ahead_of_a_repeated_failure() {
        let policy = NoProgressPolicy {
            same_failure: 2,
            ..NoProgressPolicy::default()
        };
        let results = run(policy, "a", &[("b", "x"), ("a", "x")]);
        assert_eq!(results[1], Some(Stall::Oscillation { returned_to: 0 }));
    }

    #[test]
    fn detect_stall_names_the_attempt() {
        let attempts = [
            failing("b", "1"),
            failing("c", "2"),
            failing("b", "3"),
            failing("z", "4"),
        ];
        assert_eq!(
            detect_stall(NoProgressPolicy::default(), tree("a"), &attempts),
            Some((3, Stall::Oscillation { returned_to: 1 }))
        );
        assert_eq!(
            detect_stall(NoProgressPolicy::default(), tree("a"), &attempts[..2]),
            None
        );
        assert_eq!(
            detect_stall(NoProgressPolicy::default(), tree("a"), &[]),
            None
        );
    }

    #[test]
    fn stalls_explain_themselves() {
        assert_eq!(
            Stall::UnchangedTree { attempts: 2 }.to_string(),
            "2 attempts in a row changed nothing"
        );
        assert_eq!(
            Stall::Oscillation { returned_to: 0 }.to_string(),
            "the tree is back where the loop started"
        );
        assert_eq!(
            Stall::Oscillation { returned_to: 4 }.to_string(),
            "the tree is back where attempt 4 left it"
        );
        assert_eq!(
            Stall::SameFailure { attempts: 3 }.to_string(),
            "3 attempts in a row failed in the same way"
        );
        assert_eq!(
            serde_json::to_value(Stall::Oscillation { returned_to: 1 }).unwrap(),
            serde_json::json!({"rule": "oscillation", "returned_to": 1})
        );
    }

    fn gate<'a>(name: &'a str, end: &'a str, output: &'a str) -> FailedGate<'a> {
        FailedGate { name, end, output }
    }

    #[test]
    fn the_failure_fingerprint_ignores_what_varies_between_runs() {
        let first = [gate(
            "test",
            "exited",
            "\u{1b}[31mFAILED\u{1b}[0m api::lists at /w1/tests/api.rs:88 in 1.2s (pid 40)",
        )];
        let second = [gate(
            "test",
            "exited",
            "FAILED api::lists at /w2/tests/api.rs:88 in 0.9s (pid 977)",
        )];
        assert_eq!(
            failure_fingerprint(&first, &["/w1"]),
            failure_fingerprint(&second, &["/w2"])
        );
    }

    #[test]
    fn the_failure_fingerprint_tells_real_differences_apart() {
        let base = failure_fingerprint(&[gate("test", "exited", "FAILED api::lists")], &[]);
        for other in [
            gate("test", "exited", "FAILED api::creates"),
            gate("lint", "exited", "FAILED api::lists"),
            gate("test", "timed_out", "FAILED api::lists"),
        ] {
            assert_ne!(failure_fingerprint(&[other], &[]), base, "{other:?}");
        }
        // One more failing gate is a different failure.
        let two = [
            gate("test", "exited", "FAILED api::lists"),
            gate("lint", "exited", "warning"),
        ];
        assert_ne!(failure_fingerprint(&two, &[]), base);
        // The order in which the gates are listed is not.
        let swapped = [two[1], two[0]];
        assert_eq!(
            failure_fingerprint(&two, &[]),
            failure_fingerprint(&swapped, &[])
        );
    }

    #[test]
    fn a_gate_that_was_cut_off_is_identified_without_its_output() {
        let early = failure_fingerprint(&[gate("test", "timed_out", "compiling 3 of 90")], &[]);
        let late = failure_fingerprint(&[gate("test", "timed_out", "running test 71")], &[]);
        assert_eq!(early, late);
    }
}
