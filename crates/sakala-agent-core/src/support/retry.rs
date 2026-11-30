use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBuilder};

/// Bounded retry policy for outbound control-plane requests that are safe to
/// repeat (idempotent reports and terminal transitions).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryPolicy {
    /// Total attempts including the first request. `1` disables retries.
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(5),
        }
    }
}

impl RetryPolicy {
    /// Policy without retries, for callers that must observe the first failure.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            max_attempts: 1,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }
    }

    /// Waits between attempts: one item per retry, so `max_attempts - 1`
    /// items. Each step doubles from `base_delay` up to `max_delay`, and
    /// jitter adds a random part of up to the same amount again, so nodes that
    /// failed together do not retry together.
    pub fn backoff(&self) -> impl Iterator<Item = Duration> + use<> {
        let retries = usize::try_from(self.max_attempts.saturating_sub(1)).unwrap_or(usize::MAX);
        ExponentialBuilder::new()
            .with_min_delay(self.base_delay)
            .with_max_delay(self.max_delay)
            .with_factor(2.0)
            .with_jitter()
            .with_max_times(retries)
            .build()
    }

    /// Wait before the next attempt: the backoff step, or the server's
    /// `Retry-After` when that is longer. `Retry-After` is honoured up to
    /// `max_delay`, because these requests run inside the command lease and a
    /// longer wait would let the lease expire before the report lands.
    #[must_use]
    pub fn delay(&self, backoff_step: Duration, retry_after: Option<Duration>) -> Duration {
        retry_after.map_or(backoff_step, |requested| {
            backoff_step.max(requested.min(self.max_delay))
        })
    }
}

/// Doubling delay without jitter, for schedules that keep their own failure
/// count across polls instead of retrying in a loop.
#[must_use]
pub fn exponential_delay(attempt: u32, base: Duration, maximum: Duration) -> Duration {
    let multiplier = 2_u32.saturating_pow(attempt.min(16));
    base.saturating_mul(multiplier).min(maximum)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_delay_grows_and_is_capped() {
        let base = Duration::from_millis(100);
        let maximum = Duration::from_millis(350);
        assert_eq!(
            exponential_delay(0, base, maximum),
            Duration::from_millis(100)
        );
        assert_eq!(
            exponential_delay(1, base, maximum),
            Duration::from_millis(200)
        );
        assert_eq!(
            exponential_delay(2, base, maximum),
            Duration::from_millis(350)
        );
        assert_eq!(
            exponential_delay(40, base, maximum),
            Duration::from_millis(350)
        );
    }

    #[test]
    fn backoff_yields_one_jittered_step_per_retry_within_the_doubling_bounds() {
        let policy = RetryPolicy {
            max_attempts: 5,
            base_delay: Duration::from_millis(100),
            max_delay: Duration::from_millis(350),
        };
        // Without jitter the steps would be 100, 200, 350, 350 ms; jitter
        // adds less than the step itself.
        let floors = [100, 200, 350, 350].map(Duration::from_millis);
        for _ in 0..50 {
            let steps = policy.backoff().collect::<Vec<_>>();
            assert_eq!(steps.len(), floors.len());
            for (step, floor) in steps.iter().zip(floors) {
                assert!(
                    *step >= floor && *step < floor * 2,
                    "{step:?} is outside [{floor:?}, {:?})",
                    floor * 2
                );
            }
        }
    }

    #[test]
    fn jitter_spreads_the_first_retry_of_many_nodes() {
        let policy = RetryPolicy::default();
        let first_steps = (0..32)
            .filter_map(|_| policy.backoff().next())
            .collect::<std::collections::BTreeSet<_>>();
        assert!(
            first_steps.len() > 1,
            "every node would retry at the same instant"
        );
    }

    #[test]
    fn a_policy_without_retries_has_no_backoff() {
        assert_eq!(RetryPolicy::none().backoff().count(), 0);
    }

    #[test]
    fn retry_after_extends_the_wait_up_to_the_policy_maximum() {
        let policy = RetryPolicy::default();
        let step = Duration::from_millis(700);
        assert_eq!(policy.delay(step, None), step);
        assert_eq!(policy.delay(step, Some(Duration::ZERO)), step);
        assert_eq!(
            policy.delay(step, Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
        assert_eq!(
            policy.delay(step, Some(Duration::from_secs(3_600))),
            policy.max_delay
        );
    }
}
