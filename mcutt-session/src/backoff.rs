//! Delay between the attempts to reconnect.

use core::time::Duration;

/// Exponential delay between the attempts to reconnect.
///
/// The delay is doubled after each attempt, up to a maximum. It's then reduced by a random amount,
/// at most by half, so many clients disconnected at the same time don't reconnect together.
///
/// It never sleeps, the application must wait for the delay it returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backoff {
    min: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    /// Creates the backoff, with the delay for the first attempt and the longest one.
    #[must_use]
    pub const fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max,
            next: min,
        }
    }

    /// Returns how long to wait before the next attempt.
    ///
    /// The `random` value should be uniformly distributed, the delay is the longest with
    /// [`u32::MAX`]. It doesn't need to be secure.
    #[must_use]
    pub fn next_delay(&mut self, random: u32) -> Duration {
        let delay = self.next.min(self.max);
        self.next = delay.saturating_mul(2);

        let half = delay / 2;
        let nanos = half.as_nanos() * u128::from(random) / u128::from(u32::MAX);

        // The jitter is never longer than half of the delay
        let jitter = Duration::new(
            u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX),
            (nanos % 1_000_000_000) as u32,
        );

        (delay - half).saturating_add(jitter)
    }

    /// Starts again from the first delay, after a successful connection.
    pub fn reset(&mut self) {
        self.next = self.min;
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    const MIN: Duration = Duration::from_millis(100);
    const MAX: Duration = Duration::from_secs(1);

    #[test]
    fn doubles_up_to_the_maximum() {
        let mut backoff = Backoff::new(MIN, MAX);

        for _ in 0..2 {
            for exp in [100, 200, 400, 800, 1000, 1000] {
                assert_eq!(backoff.next_delay(u32::MAX), Duration::from_millis(exp));
            }

            backoff.reset();
        }
    }

    #[test]
    fn jitter_is_at_most_half() {
        assert_eq!(Backoff::new(MIN, MAX).next_delay(0), MIN / 2);

        let delay = Backoff::new(MIN, MAX).next_delay(u32::MAX / 2);
        assert!(delay > MIN / 2 && delay < MIN, "{delay:?}");
    }

    #[test]
    fn limits() {
        let mut backoff = Backoff::new(Duration::ZERO, MAX);
        assert_eq!(backoff.next_delay(u32::MAX), Duration::ZERO);

        // The minimum is limited too
        assert_eq!(Backoff::new(MAX, MIN).next_delay(u32::MAX), MIN);

        let mut backoff = Backoff::new(Duration::MAX, Duration::MAX);
        for _ in 0..3 {
            assert_eq!(backoff.next_delay(u32::MAX), Duration::MAX);
        }
    }
}
