//! Turning gate results into one answer.
//!
//! Only what the engine ran itself counts as evidence, and the answer is a
//! pure function of that evidence: the same results always give the same
//! verdict. Metrics and acceptance criteria join the gates here once the
//! engine collects them.

use serde::Serialize;

/// How one gate came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateStatus {
    /// It passed on the first run.
    Passed,
    /// It failed and then passed when run again. It counts as passed, and
    /// as a sign that the gate itself needs repair.
    Flaky,
    /// It failed, also after any retries.
    Failed,
    /// It was not run: an earlier required gate had failed, the time ran
    /// out, or the run was cancelled.
    NotRun,
}

impl GateStatus {
    /// Whether the gate produced a passing result.
    #[must_use]
    pub const fn passed(self) -> bool {
        matches!(self, Self::Passed | Self::Flaky)
    }

    /// The lowercase name used in reports.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Flaky => "flaky",
            Self::Failed => "failed",
            Self::NotRun => "not_run",
        }
    }
}

/// The part of a gate's result that the verdict depends on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GateOutcome {
    /// The gate's name.
    pub name: String,
    /// Whether the gate must pass. The result of an optional gate is
    /// recorded and otherwise ignored.
    pub required: bool,
    /// How it came out.
    pub status: GateStatus,
}

/// The answer to "did this pass?".
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// Every required gate passed.
    Pass {
        /// Required gates that needed a retry to pass.
        flaky: Vec<String>,
    },
    /// At least one required gate did not pass.
    Fail {
        /// Required gates that failed.
        failed: Vec<String>,
        /// Required gates that were not run. Not having run is not having
        /// passed: there is no evidence either way, and a pass needs
        /// evidence.
        not_run: Vec<String>,
    },
}

impl Verdict {
    /// Whether the verdict is a pass.
    #[must_use]
    pub const fn passed(&self) -> bool {
        matches!(self, Self::Pass { .. })
    }
}

/// Judges a set of gate results.
///
/// A set without any required gate passes: nothing was demanded. Whether a
/// campaign may run with no required gates at all is a question for the
/// configuration and the merge policy, not for this function.
#[must_use]
pub fn gate_verdict(outcomes: &[GateOutcome]) -> Verdict {
    let required_with = |status: GateStatus| -> Vec<String> {
        outcomes
            .iter()
            .filter(|outcome| outcome.required && outcome.status == status)
            .map(|outcome| outcome.name.clone())
            .collect()
    };
    let failed = required_with(GateStatus::Failed);
    let not_run = required_with(GateStatus::NotRun);
    if failed.is_empty() && not_run.is_empty() {
        Verdict::Pass {
            flaky: required_with(GateStatus::Flaky),
        }
    } else {
        Verdict::Fail { failed, not_run }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(name: &str, required: bool, status: GateStatus) -> GateOutcome {
        GateOutcome {
            name: name.to_owned(),
            required,
            status,
        }
    }

    #[test]
    fn all_required_gates_passing_is_a_pass() {
        let verdict = gate_verdict(&[
            outcome("build", true, GateStatus::Passed),
            outcome("test", true, GateStatus::Passed),
        ]);
        assert_eq!(verdict, Verdict::Pass { flaky: vec![] });
        assert!(verdict.passed());
    }

    #[test]
    fn one_required_failure_is_a_fail() {
        let verdict = gate_verdict(&[
            outcome("build", true, GateStatus::Passed),
            outcome("test", true, GateStatus::Failed),
            outcome("lint", true, GateStatus::NotRun),
        ]);
        assert_eq!(
            verdict,
            Verdict::Fail {
                failed: vec!["test".into()],
                not_run: vec!["lint".into()],
            }
        );
        assert!(!verdict.passed());
    }

    #[test]
    fn optional_gates_never_change_the_verdict() {
        let verdict = gate_verdict(&[
            outcome("build", true, GateStatus::Passed),
            outcome("style", false, GateStatus::Failed),
            outcome("bench", false, GateStatus::NotRun),
            outcome("docs", false, GateStatus::Flaky),
        ]);
        assert_eq!(verdict, Verdict::Pass { flaky: vec![] });
    }

    #[test]
    fn a_flaky_pass_is_a_pass_that_is_remembered() {
        let verdict = gate_verdict(&[
            outcome("build", true, GateStatus::Passed),
            outcome("test", true, GateStatus::Flaky),
        ]);
        assert_eq!(
            verdict,
            Verdict::Pass {
                flaky: vec!["test".into()]
            }
        );
    }

    #[test]
    fn a_required_gate_that_did_not_run_cannot_pass() {
        let verdict = gate_verdict(&[outcome("test", true, GateStatus::NotRun)]);
        assert_eq!(
            verdict,
            Verdict::Fail {
                failed: vec![],
                not_run: vec!["test".into()],
            }
        );
    }

    #[test]
    fn nothing_required_means_nothing_failed() {
        assert_eq!(gate_verdict(&[]), Verdict::Pass { flaky: vec![] });
    }

    #[test]
    fn statuses_and_verdicts_have_stable_names() {
        assert!(GateStatus::Passed.passed());
        assert!(GateStatus::Flaky.passed());
        assert!(!GateStatus::Failed.passed());
        assert!(!GateStatus::NotRun.passed());
        assert_eq!(GateStatus::NotRun.as_str(), "not_run");
        assert_eq!(
            serde_json::to_value(GateStatus::NotRun).unwrap(),
            serde_json::json!("not_run")
        );
        assert_eq!(
            serde_json::to_value(Verdict::Pass { flaky: vec![] }).unwrap(),
            serde_json::json!({"verdict": "pass", "flaky": []})
        );
    }
}
