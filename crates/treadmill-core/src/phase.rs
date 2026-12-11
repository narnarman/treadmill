//! The four phases of an iteration.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A phase of an iteration. Phases run in declaration order and never overlap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Pick one work item and write a verifiable plan for it.
    Plan,
    /// Implement the plan in an isolated worktree until the fast gates pass.
    Build,
    /// Run the full gates and experiments and record a verdict.
    Experiment,
    /// Dispose of the change (merge, close or escalate) and record lessons.
    ///
    /// Feedback always runs, including after a failed earlier phase.
    Feedback,
}

impl Phase {
    /// All phases in execution order.
    pub const ALL: [Self; 4] = [Self::Plan, Self::Build, Self::Experiment, Self::Feedback];

    /// Position in [`Self::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::Plan => 0,
            Self::Build => 1,
            Self::Experiment => 2,
            Self::Feedback => 3,
        }
    }

    /// The lowercase name used in the ledger and on the command line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
            Self::Experiment => "experiment",
            Self::Feedback => "feedback",
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_index_and_names_agree() {
        for (position, phase) in Phase::ALL.into_iter().enumerate() {
            assert_eq!(phase.index(), position);
            let json = serde_json::to_string(&phase).unwrap();
            assert_eq!(json, format!("\"{}\"", phase.as_str()));
        }
        assert!(Phase::Plan < Phase::Build);
        assert!(Phase::Experiment < Phase::Feedback);
    }
}
