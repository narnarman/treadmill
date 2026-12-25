//! Budgets: what a campaign may spend, and what it has spent.
//!
//! Spending is measured in five [`Dimension`]s and limited at four
//! [`Scope`]s. Everything here is additive bookkeeping: the engine records
//! what a step used after the step ends, and asks before the next step
//! whether any budget that covers it is used up. Because a step's cost is
//! only known afterwards, a budget can be overshot by at most one step.
//!
//! Wall-clock time is the exception: the engine knows how much is left
//! before it starts a process and cuts the process's deadline to fit
//! ([`BudgetPolicy::remaining`]), so that dimension is not overshot at all.

use std::collections::VecDeque;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::phase::Phase;
use crate::state::CampaignState;
use crate::time::Timestamp;

/// Length of the rolling window behind the daily budget.
pub const DAILY_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

const DAILY_WINDOW_MICROS: i64 = 24 * 60 * 60 * 1_000_000;

/// Charges inside one slice of this length share a window entry, which keeps
/// the window at a few hundred entries however busy the day was. The entry
/// carries the time of its latest charge, so spending is never forgotten
/// early, only up to one slice late.
const WINDOW_SLICE_MICROS: i64 = 5 * 60 * 1_000_000;

/// One kind of resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dimension {
    /// Time that supervised processes ran.
    WallClock,
    /// Model tokens, input and output together.
    Tokens,
    /// Money, in millionths of a US dollar.
    Cost,
    /// How many times an agent was started.
    AgentRuns,
    /// How many iterations were started. Only the daily and the total
    /// budget can limit this.
    Iterations,
}

impl Dimension {
    /// Every dimension.
    pub const ALL: [Self; 5] = [
        Self::WallClock,
        Self::Tokens,
        Self::Cost,
        Self::AgentRuns,
        Self::Iterations,
    ];

    /// What running work consumes: everything except the iteration count,
    /// which only matters when a new iteration is about to start.
    pub const WORK: [Self; 4] = [Self::WallClock, Self::Tokens, Self::Cost, Self::AgentRuns];

    /// The lowercase name used in the ledger and in messages.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WallClock => "wall_clock",
            Self::Tokens => "tokens",
            Self::Cost => "cost",
            Self::AgentRuns => "agent_runs",
            Self::Iterations => "iterations",
        }
    }
}

impl fmt::Display for Dimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An amount of resources: what a step used, or what a scope has used so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Usage {
    /// Milliseconds that supervised processes ran.
    #[serde(default)]
    pub wall_clock_ms: u64,
    /// Tokens sent to a model.
    #[serde(default)]
    pub tokens_in: u64,
    /// Tokens received from a model.
    #[serde(default)]
    pub tokens_out: u64,
    /// Millionths of a US dollar.
    #[serde(default)]
    pub cost_micros: u64,
    /// Agent starts.
    #[serde(default)]
    pub agent_runs: u64,
    /// Iteration starts. The state counts these by itself; a recorded charge
    /// must leave it at zero.
    #[serde(default)]
    pub iterations: u64,
}

impl Usage {
    /// Nothing.
    pub const ZERO: Self = Self {
        wall_clock_ms: 0,
        tokens_in: 0,
        tokens_out: 0,
        cost_micros: 0,
        agent_runs: 0,
        iterations: 0,
    };

    /// Only wall-clock time, rounded up to the millisecond so that a step
    /// never looks cheaper than it was.
    #[must_use]
    pub fn from_wall_clock(duration: Duration) -> Self {
        let micros = duration.as_micros();
        Self {
            wall_clock_ms: u64::try_from(micros.div_ceil(1000)).unwrap_or(u64::MAX),
            ..Self::ZERO
        }
    }

    /// Input and output tokens together, which is what a token limit counts.
    #[must_use]
    pub const fn tokens(&self) -> u64 {
        self.tokens_in.saturating_add(self.tokens_out)
    }

    /// The amount in one dimension.
    #[must_use]
    pub const fn get(&self, dimension: Dimension) -> u64 {
        match dimension {
            Dimension::WallClock => self.wall_clock_ms,
            Dimension::Tokens => self.tokens(),
            Dimension::Cost => self.cost_micros,
            Dimension::AgentRuns => self.agent_runs,
            Dimension::Iterations => self.iterations,
        }
    }

    /// Whether every field is zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        *self == Self::ZERO
    }

    /// Field-wise sum. A counter that would overflow stays at its maximum,
    /// which reads as "used up" rather than wrapping around to "unused".
    #[must_use]
    pub const fn saturating_add(self, other: Self) -> Self {
        Self {
            wall_clock_ms: self.wall_clock_ms.saturating_add(other.wall_clock_ms),
            tokens_in: self.tokens_in.saturating_add(other.tokens_in),
            tokens_out: self.tokens_out.saturating_add(other.tokens_out),
            cost_micros: self.cost_micros.saturating_add(other.cost_micros),
            agent_runs: self.agent_runs.saturating_add(other.agent_runs),
            iterations: self.iterations.saturating_add(other.iterations),
        }
    }

    /// Field-wise difference, stopping at zero.
    #[must_use]
    pub const fn saturating_sub(self, other: Self) -> Self {
        Self {
            wall_clock_ms: self.wall_clock_ms.saturating_sub(other.wall_clock_ms),
            tokens_in: self.tokens_in.saturating_sub(other.tokens_in),
            tokens_out: self.tokens_out.saturating_sub(other.tokens_out),
            cost_micros: self.cost_micros.saturating_sub(other.cost_micros),
            agent_runs: self.agent_runs.saturating_sub(other.agent_runs),
            iterations: self.iterations.saturating_sub(other.iterations),
        }
    }
}

/// Upper bounds, one per dimension. `None` means no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
pub struct Limits {
    /// Milliseconds of process run time.
    pub wall_clock_ms: Option<u64>,
    /// Tokens, input and output together.
    pub tokens: Option<u64>,
    /// Millionths of a US dollar.
    pub cost_micros: Option<u64>,
    /// Agent starts.
    pub agent_runs: Option<u64>,
    /// Iteration starts.
    pub iterations: Option<u64>,
}

impl Limits {
    /// No limit in any dimension.
    pub const NONE: Self = Self {
        wall_clock_ms: None,
        tokens: None,
        cost_micros: None,
        agent_runs: None,
        iterations: None,
    };

    /// The limit in one dimension.
    #[must_use]
    pub const fn get(&self, dimension: Dimension) -> Option<u64> {
        match dimension {
            Dimension::WallClock => self.wall_clock_ms,
            Dimension::Tokens => self.tokens,
            Dimension::Cost => self.cost_micros,
            Dimension::AgentRuns => self.agent_runs,
            Dimension::Iterations => self.iterations,
        }
    }

    /// Whether no dimension is limited.
    #[must_use]
    pub fn is_unlimited(&self) -> bool {
        *self == Self::NONE
    }

    /// The first of `dimensions` in which `usage` has reached the limit.
    ///
    /// Reaching counts, not only exceeding: with nothing left, nothing more
    /// may start.
    #[must_use]
    pub fn exhausted(&self, usage: &Usage, dimensions: &[Dimension]) -> Option<Dimension> {
        dimensions.iter().copied().find(|dimension| {
            self.get(*dimension)
                .is_some_and(|limit| usage.get(*dimension) >= limit)
        })
    }

    /// What is left in one dimension. `None` means unlimited.
    #[must_use]
    pub fn remaining(&self, usage: &Usage, dimension: Dimension) -> Option<u64> {
        self.get(dimension)
            .map(|limit| limit.saturating_sub(usage.get(dimension)))
    }
}

/// How far a budget reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "scope", content = "phase", rename_all = "snake_case")]
pub enum Scope {
    /// One phase of one iteration.
    Phase(Phase),
    /// One iteration.
    Iteration,
    /// The last 24 hours ([`DAILY_WINDOW`]).
    Daily,
    /// The whole campaign.
    Total,
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Phase(phase) => write!(f, "{phase} phase"),
            Self::Iteration => f.write_str("iteration"),
            Self::Daily => f.write_str("daily"),
            Self::Total => f.write_str("total"),
        }
    }
}

/// A budget that has nothing left.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct Exhausted {
    /// Which budget.
    pub scope: Scope,
    /// In which dimension.
    pub dimension: Dimension,
}

impl fmt::Display for Exhausted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the {} {} budget is used up", self.scope, self.dimension)
    }
}

/// The limits of every scope.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize)]
pub struct BudgetPolicy {
    /// Per phase, indexed by [`Phase::index`].
    pub phase: [Limits; 4],
    /// Per iteration.
    pub iteration: Limits,
    /// Per rolling 24 hours.
    pub daily: Limits,
    /// For the whole campaign.
    pub total: Limits,
}

impl BudgetPolicy {
    /// The limits of one scope.
    #[must_use]
    pub const fn limits(&self, scope: Scope) -> &Limits {
        match scope {
            Scope::Phase(phase) => &self.phase[phase.index()],
            Scope::Iteration => &self.iteration,
            Scope::Daily => &self.daily,
            Scope::Total => &self.total,
        }
    }

    /// Whether one scope's budget is used up in any of `dimensions`.
    #[must_use]
    pub fn exhausted_in(
        &self,
        scope: Scope,
        state: &CampaignState,
        now: Timestamp,
        dimensions: &[Dimension],
    ) -> Option<Exhausted> {
        self.limits(scope)
            .exhausted(&state.usage(scope, now), dimensions)
            .map(|dimension| Exhausted { scope, dimension })
    }

    /// The first used-up budget that covers the next piece of work, widest
    /// scope first. `None` means the work may start.
    ///
    /// With no open iteration the next piece of work is a new iteration, so
    /// the total and daily budgets are checked in every dimension. Inside an
    /// iteration the work is a step of `phase`: the iteration count no longer
    /// matters, and the iteration's and the phase's own budgets apply too.
    #[must_use]
    pub fn check(
        &self,
        state: &CampaignState,
        now: Timestamp,
        phase: Option<Phase>,
    ) -> Option<Exhausted> {
        let in_iteration = state.current().is_some();
        let wide: &[Dimension] = if in_iteration {
            &Dimension::WORK
        } else {
            &Dimension::ALL
        };
        let narrow = in_iteration.then_some(Scope::Iteration);
        let narrowest = phase.filter(|_| in_iteration).map(Scope::Phase);
        [Scope::Total, Scope::Daily]
            .into_iter()
            .map(|scope| (scope, wide))
            .chain(
                narrow
                    .into_iter()
                    .chain(narrowest)
                    .map(|scope| (scope, &Dimension::WORK[..])),
            )
            .find_map(|(scope, dimensions)| self.exhausted_in(scope, state, now, dimensions))
    }

    /// How much of one dimension the next step of `phase` may use: the
    /// smallest remainder among the budgets that cover it. `None` means no
    /// budget limits that dimension.
    #[must_use]
    pub fn remaining(
        &self,
        state: &CampaignState,
        now: Timestamp,
        phase: Option<Phase>,
        dimension: Dimension,
    ) -> Option<u64> {
        let in_iteration = state.current().is_some();
        [Scope::Total, Scope::Daily]
            .into_iter()
            .chain(in_iteration.then_some(Scope::Iteration))
            .chain(phase.filter(|_| in_iteration).map(Scope::Phase))
            .filter_map(|scope| {
                self.limits(scope)
                    .remaining(&state.usage(scope, now), dimension)
            })
            .min()
    }

    /// [`remaining`](Self::remaining) for wall-clock time, as a duration to
    /// cut a process deadline with.
    #[must_use]
    pub fn remaining_wall_clock(
        &self,
        state: &CampaignState,
        now: Timestamp,
        phase: Option<Phase>,
    ) -> Option<Duration> {
        self.remaining(state, now, phase, Dimension::WallClock)
            .map(Duration::from_millis)
    }
}

/// One slice of the daily window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowEntry {
    /// Time of the latest charge in the slice.
    pub at: Timestamp,
    /// Everything charged in the slice.
    pub usage: Usage,
}

/// What the campaign has spent, beyond the open iteration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetState {
    /// Since the campaign was created.
    pub total: Usage,
    /// The charges of the last 24 hours, oldest first.
    pub window: VecDeque<WindowEntry>,
}

impl BudgetState {
    /// Adds a charge made at `at`.
    pub(crate) fn charge(&mut self, at: Timestamp, usage: Usage) {
        self.total = self.total.saturating_add(usage);
        while self
            .window
            .front()
            .is_some_and(|entry| has_left_the_window(entry.at, at))
        {
            self.window.pop_front();
        }
        match self.window.back_mut() {
            // A charge dated before the latest one can only come from a clock
            // that jumped back. Filing it under the latest time errs on the
            // side of remembering it for longer.
            Some(last) if at <= last.at || slice_of(at) == slice_of(last.at) => {
                last.usage = last.usage.saturating_add(usage);
                last.at = last.at.max(at);
            }
            _ => self.window.push_back(WindowEntry { at, usage }),
        }
    }

    /// What was spent in the 24 hours before `now`.
    #[must_use]
    pub fn daily(&self, now: Timestamp) -> Usage {
        self.window
            .iter()
            .filter(|entry| !has_left_the_window(entry.at, now))
            .fold(Usage::ZERO, |sum, entry| sum.saturating_add(entry.usage))
    }

    /// When the daily usage will have dropped below `limits` in all of
    /// `dimensions`, if it is at or above one of them now.
    ///
    /// Returns `None` when nothing is used up. The answer is the earliest
    /// time at which enough old charges have left the window; waiting until
    /// then is enough, waiting less is not.
    #[must_use]
    pub fn daily_release(
        &self,
        limits: &Limits,
        dimensions: &[Dimension],
        now: Timestamp,
    ) -> Option<Timestamp> {
        let mut usage = self.daily(now);
        limits.exhausted(&usage, dimensions)?;
        for entry in &self.window {
            if has_left_the_window(entry.at, now) {
                continue;
            }
            usage = usage.saturating_sub(entry.usage);
            if limits.exhausted(&usage, dimensions).is_none() {
                return Some(entry.at.checked_add(DAILY_WINDOW).unwrap_or(Timestamp::MAX));
            }
        }
        // Used up with nothing in the window: the limit itself is zero.
        // Nothing will ever free it; look again in a day in case the policy
        // has changed by then.
        Some(now.checked_add(DAILY_WINDOW).unwrap_or(Timestamp::MAX))
    }
}

fn has_left_the_window(charged_at: Timestamp, now: Timestamp) -> bool {
    now.as_micros().saturating_sub(charged_at.as_micros()) >= DAILY_WINDOW_MICROS
}

fn slice_of(at: Timestamp) -> i64 {
    at.as_micros().div_euclid(WINDOW_SLICE_MICROS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> Timestamp {
        Timestamp::UNIX_EPOCH
            .checked_add(Duration::from_secs(seconds))
            .unwrap()
    }

    fn cost(micros: u64) -> Usage {
        Usage {
            cost_micros: micros,
            ..Usage::ZERO
        }
    }

    const HOUR: u64 = 3600;

    #[test]
    fn usage_adds_and_subtracts_field_by_field() {
        let a = Usage {
            wall_clock_ms: 10,
            tokens_in: 20,
            tokens_out: 30,
            cost_micros: 40,
            agent_runs: 1,
            iterations: 0,
        };
        let b = Usage {
            wall_clock_ms: 1,
            tokens_in: 2,
            tokens_out: 3,
            cost_micros: 4,
            agent_runs: 5,
            iterations: 6,
        };
        let sum = a.saturating_add(b);
        assert_eq!(sum.wall_clock_ms, 11);
        assert_eq!(sum.tokens(), 55);
        assert_eq!(sum.get(Dimension::Cost), 44);
        assert_eq!(sum.get(Dimension::AgentRuns), 6);
        assert_eq!(sum.get(Dimension::Iterations), 6);
        assert_eq!(sum.saturating_sub(b), a);
        assert_eq!(a.saturating_sub(sum), Usage::ZERO);
        assert!(Usage::ZERO.is_zero());
        assert!(!a.is_zero());
    }

    #[test]
    fn counters_stop_at_the_maximum_instead_of_wrapping() {
        let full = Usage {
            tokens_in: u64::MAX,
            tokens_out: u64::MAX,
            cost_micros: u64::MAX,
            ..Usage::ZERO
        };
        let more = full.saturating_add(full);
        assert_eq!(more.cost_micros, u64::MAX);
        assert_eq!(more.tokens(), u64::MAX);
    }

    #[test]
    fn wall_clock_is_rounded_up() {
        assert_eq!(Usage::from_wall_clock(Duration::ZERO).wall_clock_ms, 0);
        assert_eq!(
            Usage::from_wall_clock(Duration::from_micros(1)).wall_clock_ms,
            1
        );
        assert_eq!(
            Usage::from_wall_clock(Duration::from_millis(1500)).wall_clock_ms,
            1500
        );
        assert_eq!(
            Usage::from_wall_clock(Duration::MAX).wall_clock_ms,
            u64::MAX
        );
    }

    #[test]
    fn usage_keeps_its_ledger_form() {
        let usage = Usage {
            wall_clock_ms: 1200,
            tokens_in: 300,
            tokens_out: 45,
            cost_micros: 6789,
            agent_runs: 1,
            iterations: 0,
        };
        let json = serde_json::json!({
            "wall_clock_ms": 1200, "tokens_in": 300, "tokens_out": 45,
            "cost_micros": 6789, "agent_runs": 1, "iterations": 0
        });
        assert_eq!(serde_json::to_value(usage).unwrap(), json);
        assert_eq!(serde_json::from_value::<Usage>(json).unwrap(), usage);
        // Fields that a writer leaves out are zero.
        assert_eq!(
            serde_json::from_value::<Usage>(serde_json::json!({"cost_micros": 5})).unwrap(),
            cost(5)
        );
    }

    #[test]
    fn a_limit_is_exhausted_when_reached_not_only_when_passed() {
        let limits = Limits {
            cost_micros: Some(100),
            tokens: Some(1000),
            ..Limits::NONE
        };
        assert_eq!(limits.exhausted(&cost(99), &Dimension::ALL), None);
        assert_eq!(
            limits.exhausted(&cost(100), &Dimension::ALL),
            Some(Dimension::Cost)
        );
        assert_eq!(limits.remaining(&cost(30), Dimension::Cost), Some(70));
        assert_eq!(limits.remaining(&cost(300), Dimension::Cost), Some(0));
        assert_eq!(limits.remaining(&cost(300), Dimension::WallClock), None);

        // Tokens count input and output together.
        let tokens = Usage {
            tokens_in: 600,
            tokens_out: 400,
            ..Usage::ZERO
        };
        assert_eq!(
            limits.exhausted(&tokens, &Dimension::ALL),
            Some(Dimension::Tokens)
        );
        // Only the dimensions asked about are looked at.
        assert_eq!(limits.exhausted(&tokens, &[Dimension::Cost]), None);
        assert!(Limits::NONE.is_unlimited());
        assert!(!limits.is_unlimited());
        assert_eq!(Limits::NONE.exhausted(&tokens, &Dimension::ALL), None);
    }

    #[test]
    fn the_daily_window_forgets_charges_after_24_hours() {
        let mut budget = BudgetState::default();
        budget.charge(at(0), cost(10));
        budget.charge(at(6 * HOUR), cost(20));
        budget.charge(at(12 * HOUR), cost(30));
        assert_eq!(budget.total, cost(60));
        assert_eq!(budget.daily(at(12 * HOUR)), cost(60));
        // One microsecond before a full day the first charge still counts.
        let just_before = Timestamp::from_micros(DAILY_WINDOW_MICROS - 1).unwrap();
        assert_eq!(budget.daily(just_before), cost(60));
        assert_eq!(budget.daily(at(24 * HOUR)), cost(50));
        assert_eq!(budget.daily(at(30 * HOUR)), cost(30));
        assert_eq!(budget.daily(at(36 * HOUR)), Usage::ZERO);
        // The total never forgets.
        assert_eq!(budget.total, cost(60));
    }

    #[test]
    fn old_entries_are_dropped_when_a_new_charge_arrives() {
        let mut budget = BudgetState::default();
        budget.charge(at(0), cost(1));
        budget.charge(at(HOUR), cost(1));
        assert_eq!(budget.window.len(), 2);
        budget.charge(at(24 * HOUR + 1), cost(1));
        assert_eq!(budget.window.len(), 2);
        budget.charge(at(48 * HOUR), cost(1));
        assert_eq!(budget.window.len(), 2);
        budget.charge(at(100 * HOUR), cost(1));
        assert_eq!(budget.window.len(), 1);
        assert_eq!(budget.total, cost(5));
    }

    #[test]
    fn charges_close_together_share_an_entry_dated_by_the_latest() {
        let mut budget = BudgetState::default();
        for second in 0..300 {
            budget.charge(at(second), cost(1));
        }
        assert_eq!(budget.window.len(), 1);
        assert_eq!(budget.window[0].at, at(299));
        assert_eq!(budget.window[0].usage, cost(300));
        budget.charge(at(300), cost(1));
        assert_eq!(budget.window.len(), 2);

        // A whole busy day stays small.
        let mut busy = BudgetState::default();
        for second in (0..24 * HOUR).step_by(7) {
            busy.charge(at(second), cost(1));
        }
        assert!(busy.window.len() <= 288, "{} entries", busy.window.len());
    }

    #[test]
    fn a_charge_dated_in_the_past_is_not_forgotten_early() {
        let mut budget = BudgetState::default();
        budget.charge(at(10 * HOUR), cost(5));
        budget.charge(at(2 * HOUR), cost(7));
        assert_eq!(budget.window.len(), 1);
        assert_eq!(budget.window[0].at, at(10 * HOUR));
        assert_eq!(budget.daily(at(33 * HOUR)), cost(12));
        assert_eq!(budget.daily(at(34 * HOUR)), Usage::ZERO);
    }

    #[test]
    fn the_release_time_is_when_enough_has_left_the_window() {
        let limits = Limits {
            cost_micros: Some(50),
            ..Limits::NONE
        };
        let mut budget = BudgetState::default();
        budget.charge(at(HOUR), cost(10));
        budget.charge(at(2 * HOUR), cost(20));
        budget.charge(at(3 * HOUR), cost(30));
        let now = at(4 * HOUR);

        // 60 used of 50. Dropping the first charge leaves exactly 50, which
        // is still used up; dropping the second leaves 30.
        let release = budget.daily_release(&limits, &Dimension::ALL, now).unwrap();
        assert_eq!(release, at(26 * HOUR));
        // And that is exact: a moment earlier the budget is still used up.
        let before = Timestamp::from_micros(release.as_micros() - 1).unwrap();
        assert!(
            limits
                .exhausted(&budget.daily(before), &Dimension::ALL)
                .is_some()
        );
        assert!(
            limits
                .exhausted(&budget.daily(release), &Dimension::ALL)
                .is_none()
        );

        // Not used up: nothing to wait for.
        let roomy = Limits {
            cost_micros: Some(61),
            ..Limits::NONE
        };
        assert_eq!(budget.daily_release(&roomy, &Dimension::ALL, now), None);
        // A dimension that is not asked about does not count.
        assert_eq!(
            budget.daily_release(&limits, &[Dimension::Tokens], now),
            None
        );
    }

    #[test]
    fn a_zero_limit_is_looked_at_again_in_a_day() {
        let limits = Limits {
            agent_runs: Some(0),
            ..Limits::NONE
        };
        let budget = BudgetState::default();
        assert_eq!(
            budget.daily_release(&limits, &Dimension::ALL, at(5)),
            Some(at(5 + 24 * HOUR))
        );
    }

    #[test]
    fn messages_name_the_scope_and_the_dimension() {
        let exhausted = Exhausted {
            scope: Scope::Phase(Phase::Build),
            dimension: Dimension::AgentRuns,
        };
        assert_eq!(
            exhausted.to_string(),
            "the build phase agent_runs budget is used up"
        );
        assert_eq!(
            Exhausted {
                scope: Scope::Daily,
                dimension: Dimension::Cost
            }
            .to_string(),
            "the daily cost budget is used up"
        );
    }
}
