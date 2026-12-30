//! How much of its budget a campaign has used, next to the limits.

use std::time::Duration;

use serde::Serialize;
use treadmill_core::{BudgetPolicy, CampaignState, Dimension, Limits, Scope, Timestamp, Usage};

use crate::checks::{dollars, human_duration};
use crate::history::count;
use crate::watchdog::roughly;

/// One budget that has a limit.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Used {
    #[serde(flatten)]
    scope: Scope,
    /// The iteration a budget of one is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    iter: Option<u64>,
    used: Usage,
    limits: Limits,
}

/// The budgets of the day, of the campaign and of each open iteration, as
/// of `now`. Those without a limit are left out, and so are those of single
/// phases, which are over before anybody reads of them.
pub(crate) fn used(state: &CampaignState, policy: &BudgetPolicy, now: Timestamp) -> Vec<Used> {
    [(Scope::Daily, None), (Scope::Total, None)]
        .into_iter()
        .chain(
            state
                .open
                .keys()
                .map(|iter| (Scope::Iteration, Some(*iter))),
        )
        .filter_map(|(scope, iter)| {
            let limits = *policy.limits(scope);
            (!limits.is_unlimited()).then(|| Used {
                scope,
                iter,
                used: state.usage(scope, iter, now),
                limits,
            })
        })
        .collect()
}

impl Used {
    /// `last 24 hours: 10 of 12 iterations, $1.20 of $5.00`.
    pub(crate) fn line(&self) -> String {
        let name = match (self.scope, self.iter) {
            (Scope::Daily, _) => "last 24 hours".to_owned(),
            (Scope::Total, _) => "in all".to_owned(),
            (_, Some(iter)) => format!("iteration {iter}"),
            (scope, None) => scope.to_string(),
        };
        let parts: Vec<String> = Dimension::ALL
            .into_iter()
            .filter_map(|dimension| {
                let limit = self.limits.get(dimension)?;
                let used = self.used.get(dimension);
                let mut text = match dimension {
                    Dimension::WallClock => format!(
                        "{} of {} process time",
                        roughly(Duration::from_millis(used)),
                        human_duration(Duration::from_millis(limit))
                    ),
                    Dimension::Tokens => format!("{} of {} tokens", count(used), count(limit)),
                    Dimension::Cost => format!("{} of {}", dollars(used), dollars(limit)),
                    Dimension::AgentRuns => format!("{used} of {limit} agent runs"),
                    Dimension::Iterations => format!("{used} of {limit} iterations"),
                };
                // Rounded numbers can look equal before they are.
                if used >= limit {
                    text.push_str(" (used up)");
                }
                Some(text)
            })
            .collect();
        format!("{name}: {}", parts.join(", "))
    }
}
