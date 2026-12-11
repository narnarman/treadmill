//! The pause between iterations after a failure.
//!
//! A campaign that fails keeps running; that is the point of it. But the
//! usual reasons for a failure (an API that is down, a broken base branch, a
//! backlog item nobody can solve) do not go away in a second, so each failure
//! in a row doubles the pause before the next try.

use std::time::Duration;

/// Exponential backoff with jitter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Backoff {
    /// The pause after the first failure. Zero disables backoff.
    pub initial: Duration,
    /// The longest pause.
    pub max: Duration,
}

impl Backoff {
    /// No pause at all.
    pub const DISABLED: Self = Self {
        initial: Duration::ZERO,
        max: Duration::ZERO,
    };

    /// Whether [`delay`](Self::delay) is always zero.
    #[must_use]
    pub const fn is_disabled(&self) -> bool {
        self.initial.is_zero()
    }

    /// The pause after `failures` failures in a row.
    ///
    /// The ceiling doubles with every failure, from [`initial`](Self::initial)
    /// up to [`max`](Self::max). The pause is drawn from the upper half of
    /// the range below the ceiling, so that it grows reliably and still
    /// differs between campaigns that failed for the same reason at the same
    /// moment.
    ///
    /// The draw is a function of `seed`, not of a random number generator:
    /// the same state always yields the same decision, which keeps decisions
    /// replayable. Callers pass something that differs between campaigns and
    /// between failures, such as the iteration number mixed with the campaign
    /// creation time.
    #[must_use]
    pub fn delay(&self, failures: u32, seed: u64) -> Duration {
        if failures == 0 || self.is_disabled() {
            return Duration::ZERO;
        }
        let initial = micros(self.initial);
        let max = micros(self.max).max(initial);
        let doublings = failures - 1;
        // Shifting is exact only while no set bit falls off the top.
        let ceiling = if doublings > initial.leading_zeros() {
            max
        } else {
            (initial << doublings).min(max)
        };
        let half = ceiling / 2;
        let draw = mix(seed ^ u64::from(failures).rotate_left(32));
        // `draw / 2^64` is a fraction in [0, 1).
        let jitter = (u128::from(ceiling - half) * u128::from(draw)) >> 64;
        Duration::from_micros(half + u64::try_from(jitter).unwrap_or(0))
    }
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// The finalizer of the SplitMix64 generator: a cheap, well-known bit mixer.
/// Nearby inputs give unrelated outputs, which is all the jitter needs.
const fn mix(value: u64) -> u64 {
    let mut z = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);
    const HOUR: Duration = Duration::from_secs(3600);

    fn standard() -> Backoff {
        Backoff {
            initial: MINUTE,
            max: HOUR,
        }
    }

    #[test]
    fn no_failure_means_no_pause() {
        assert_eq!(standard().delay(0, 7), Duration::ZERO);
    }

    #[test]
    fn a_disabled_backoff_never_pauses() {
        assert!(Backoff::DISABLED.is_disabled());
        assert!(!standard().is_disabled());
        for failures in 0..10 {
            assert_eq!(Backoff::DISABLED.delay(failures, 3), Duration::ZERO);
        }
    }

    #[test]
    fn the_pause_stays_in_the_upper_half_below_a_doubling_ceiling() {
        let backoff = standard();
        let mut ceiling = MINUTE;
        for failures in 1..=12 {
            for seed in 0..200 {
                let delay = backoff.delay(failures, seed);
                assert!(
                    delay >= ceiling / 2 && delay <= ceiling,
                    "failure {failures}, seed {seed}: {delay:?} outside {:?}..={ceiling:?}",
                    ceiling / 2
                );
            }
            ceiling = (ceiling * 2).min(HOUR);
        }
    }

    #[test]
    fn the_pause_is_capped_however_long_the_streak() {
        let backoff = standard();
        for failures in [7, 64, 65, 1000, u32::MAX] {
            let delay = backoff.delay(failures, 1);
            assert!(delay >= HOUR / 2 && delay <= HOUR, "{failures}: {delay:?}");
        }
    }

    #[test]
    fn the_same_inputs_give_the_same_pause() {
        let backoff = standard();
        assert_eq!(backoff.delay(3, 42), backoff.delay(3, 42));
    }

    #[test]
    fn different_seeds_spread_out() {
        let backoff = standard();
        let distinct: std::collections::BTreeSet<_> =
            (0..100).map(|seed| backoff.delay(4, seed)).collect();
        assert!(distinct.len() > 90, "only {} distinct", distinct.len());
    }

    #[test]
    fn a_maximum_below_the_initial_pause_is_raised_to_it() {
        let backoff = Backoff {
            initial: HOUR,
            max: MINUTE,
        };
        let delay = backoff.delay(5, 9);
        assert!(delay >= HOUR / 2 && delay <= HOUR);
    }

    #[test]
    fn enormous_durations_do_not_overflow() {
        let backoff = Backoff {
            initial: Duration::MAX,
            max: Duration::MAX,
        };
        let _ = backoff.delay(u32::MAX, u64::MAX);
        let tiny = Backoff {
            initial: Duration::from_micros(1),
            max: Duration::MAX,
        };
        let _ = tiny.delay(u32::MAX, 0);
        let _ = tiny.delay(63, 0);
        let _ = tiny.delay(64, 0);
        let _ = tiny.delay(65, 0);
    }
}
