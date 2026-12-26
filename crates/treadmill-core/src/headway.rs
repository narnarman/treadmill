//! Whether the campaign still gets anywhere.
//!
//! A loop can merge one good change after another and move nothing: every
//! change passes the gates, no metric gets worse, and none gets better.
//! Nothing about a single change shows that, so it is counted over the
//! merged iterations. What is looked at are the metrics the campaign
//! ratchets, because those are the ones it says it wants to see move.
//!
//! The step that merges a change writes down what those metrics were on
//! the commit it merged ([`Standing`]). From that alone the ledger says
//! how many merged iterations in a row made none of them better.
//!
//! Better is better than the best so far by more than the tolerance the
//! metric has. A value that goes up and down within its noise is not
//! progress, and small steps that add up to more than the noise are: the
//! mark a value is held against moves only when progress was made.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::metrics::{Direction, MAX_METRICS, MetricConfig};

/// The field of a merge step's result that holds the [`Standing`] of every
/// ratcheted metric, by name.
pub const STANDING_FIELD: &str = "standing";

/// How many merged iterations in a row may move no ratcheted metric before
/// a person is told, unless the file says otherwise.
pub const DEFAULT_STALL_AFTER: u32 = 10;

/// What a ratcheted metric was on a commit that was merged, and what it
/// takes to be better than that.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Standing {
    /// The value.
    pub value: f64,
    /// Whether more is better.
    pub up: bool,
    /// Differences up to this one say nothing.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tolerance: f64,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde hands the field over by reference"
)]
fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

impl Standing {
    /// The standing of `metric` at `value`.
    #[must_use]
    pub fn of(metric: &MetricConfig, value: f64) -> Self {
        Self {
            value,
            up: metric.direction == Direction::Up,
            tolerance: metric.tolerance,
        }
    }

    /// Whether this is progress over `mark`.
    fn beats(self, mark: f64) -> bool {
        if self.up {
            self.value > mark + self.tolerance
        } else {
            self.value < mark - self.tolerance
        }
    }
}

/// The best a ratcheted metric has been, as far as progress goes.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    /// The value that was last progress.
    pub value: f64,
    /// Whether more was better then.
    pub up: bool,
}

/// How long it has been since a merged iteration got the campaign
/// anywhere, as its ratcheted metrics tell.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Headway {
    /// What each metric has to beat, by name.
    pub marks: BTreeMap<String, Mark>,
    /// Merged iterations in a row that moved none of them.
    pub still: u32,
    /// Whether that was recorded as a stall already.
    #[serde(default, skip_serializing_if = "is_false")]
    pub told: bool,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde hands the field over by reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

impl Headway {
    /// Takes in a merged iteration, by the result of the step that merged
    /// it. One that says nothing about ratcheted metrics leaves everything
    /// as it is: it was merged by an engine that did not write that down,
    /// or the campaign ratchets nothing.
    pub(crate) fn take_in(this: &mut Option<Self>, merged: &Value) {
        let standings: BTreeMap<String, Standing> = merged
            .get(STANDING_FIELD)
            .and_then(|field| serde_json::from_value(field.clone()).ok())
            .unwrap_or_default();
        if standings.is_empty() {
            return;
        }
        let headway = this.get_or_insert_default();
        // A metric the campaign no longer ratchets is no measure of
        // anything, and the marks stay as many as there are metrics.
        headway.marks.retain(|name, _| standings.contains_key(name));
        let mut moved = false;
        for (name, standing) in standings.into_iter().take(MAX_METRICS) {
            let beaten = headway
                .marks
                .get(&name)
                .is_none_or(|mark| mark.up != standing.up || standing.beats(mark.value));
            if beaten {
                moved = true;
                headway.marks.insert(
                    name,
                    Mark {
                        value: standing.value,
                        up: standing.up,
                    },
                );
            }
        }
        if moved {
            headway.still = 0;
            headway.told = false;
        } else {
            headway.still = headway.still.saturating_add(1);
        }
    }

    /// Whether the campaign gets nowhere, when `after` merged iterations
    /// that move nothing are one too many. 0 never says so.
    #[must_use]
    pub const fn is_stalled(&self, after: u32) -> bool {
        after > 0 && self.still >= after
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn after(merges: &[Value]) -> Headway {
        let mut headway = None;
        for merged in merges {
            Headway::take_in(&mut headway, merged);
        }
        headway.unwrap_or_default()
    }

    fn rate(value: f64) -> Value {
        json!({"standing": {"play.rate": {"value": value, "up": true, "tolerance": 0.02}}})
    }

    #[test]
    fn merges_that_move_nothing_are_counted_and_progress_starts_again() {
        let still = after(&[rate(0.5), rate(0.5), rate(0.5)]);
        assert_eq!(still.still, 2);
        assert!(still.is_stalled(2));
        assert!(!still.is_stalled(3));
        assert!(!still.is_stalled(0));
        assert_eq!(after(&[rate(0.5), rate(0.5), rate(0.6)]).still, 0);
    }

    #[test]
    fn noise_is_no_progress_and_small_steps_add_up() {
        // Up and down within the tolerance.
        let noise = after(&[rate(0.5), rate(0.51), rate(0.49), rate(0.51)]);
        assert_eq!(noise.still, 3);
        assert_eq!(noise.marks["play.rate"].value, 0.5);
        // The third step is the one that is more than the noise away from
        // where the campaign last got to.
        let steps = [rate(0.5), rate(0.51), rate(0.52), rate(0.53)];
        assert_eq!(after(&steps[..3]).still, 2);
        assert_eq!(after(&steps).still, 0);
    }

    #[test]
    fn a_metric_that_falls_back_is_held_against_its_best() {
        // It may fall by the tolerance with every merge. Climbing back to
        // where it was is no progress.
        let back = after(&[rate(0.5), rate(0.48), rate(0.46), rate(0.5)]);
        assert_eq!(back.still, 3);
    }

    #[test]
    fn less_is_better_when_the_campaign_says_so() {
        let time = |value: f64| json!({"standing": {"bench.ms": {"value": value, "up": false}}});
        assert_eq!(after(&[time(10.0), time(12.0)]).still, 1);
        assert_eq!(after(&[time(10.0), time(9.0)]).still, 0);
        // A metric that is turned round starts again.
        let turned = json!({"standing": {"bench.ms": {"value": 10.0, "up": true}}});
        assert_eq!(after(&[time(10.0), time(10.0), turned]).still, 0);
    }

    #[test]
    fn one_metric_that_moves_is_enough_and_dropped_ones_are_forgotten() {
        let two = |a: f64, b: f64| {
            json!({"standing": {
                "a.x": {"value": a, "up": true},
                "b.y": {"value": b, "up": true},
            }})
        };
        assert_eq!(after(&[two(1.0, 1.0), two(1.0, 2.0)]).still, 0);
        let one = json!({"standing": {"a.x": {"value": 1.0, "up": true}}});
        let left = after(&[two(1.0, 1.0), one]);
        assert_eq!(left.still, 1);
        assert_eq!(left.marks.len(), 1);
    }

    #[test]
    fn a_merge_that_says_nothing_changes_nothing() {
        let mut headway = None;
        Headway::take_in(&mut headway, &json!({"result": "merged"}));
        assert_eq!(headway, None);
        let kept = after(&[rate(0.5), rate(0.5), json!({"result": "merged"})]);
        assert_eq!(kept.still, 1);
        // Neither does one whose field is not what it should be.
        let odd = after(&[rate(0.5), rate(0.5), json!({"standing": {"a": 1}})]);
        assert_eq!(odd.still, 1);
    }
}
