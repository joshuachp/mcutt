//! Delay between the attempts to reconnect.

use core::time::Duration;
#[cfg(feature = "std")]
use std::time::SystemTime;

use rand::rngs::SmallRng;
use rand::{Rng, RngExt};
#[cfg(feature = "std")]
use rand::{SeedableRng, rngs::SysRng};

use crate::Percentage;

/// Jitter used if the application doesn't set one.
const DEFAULT_JITTER: Percentage = Percentage::new(20).unwrap();

/// Converts to milliseconds, rounding up. It's at least 1, so there is always a delay.
const fn to_millis(duration: Duration) -> u64 {
    let subsec = duration.subsec_nanos().div_ceil(1_000_000);
    let millis = duration
        .as_secs()
        .saturating_mul(1000)
        .saturating_add(subsec as u64);

    if millis == 0 { 1 } else { millis }
}

/// Seed used if the operating system can't generate one, it's enough for the jitter.
#[cfg(feature = "std")]
fn fallback_seed() -> u64 {
    let time = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        // The clock can be set before the epoch
        .unwrap_or_else(|err| err.duration());

    // The lowest bits of the time are the ones that change the most
    (time.as_nanos() as u64) ^ u64::from(std::process::id()).rotate_left(32)
}

/// Exponential delay between the attempts to reconnect.
///
/// The delay is doubled after each attempt, up to a maximum. A random jitter is then added or
/// subtracted, so many clients disconnected at the same time don't reconnect together. It's at most 20%
/// of the delay, use [`Backoff::with_jitter`] to change it.
///
/// The delays are in whole milliseconds, and never shorter than one. The fractions of the durations
/// given are rounded up.
///
/// It never sleeps, the application must wait for the delay it returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backoff<R = SmallRng> {
    /// In milliseconds, never zero like the others.
    min: u64,
    max: u64,
    next: u64,
    jitter: Percentage,
    rng: R,
}

#[cfg(feature = "std")]
impl Backoff {
    /// Creates the backoff, with the delay for the first attempt and the longest one.
    ///
    /// Both are without the jitter, so the delay returned can be longer than `max`.
    ///
    /// The random number generator for the jitter has a seed from the operating system, use
    /// [`Backoff::with_rng`] for another one.
    #[must_use]
    pub fn new(min: Duration, max: Duration) -> Self {
        let rng = SmallRng::try_from_rng(&mut SysRng)
            .unwrap_or_else(|_| SmallRng::seed_from_u64(fallback_seed()));

        Self::with_rng(min, max, rng)
    }
}

impl<R> Backoff<R> {
    /// Creates the backoff like `new`, with a custom random number generator for the jitter.
    ///
    /// Both are without the jitter, so the delay returned can be longer than `max`.
    ///
    /// The generator doesn't need to be secure, but the seed must be different for each client,
    /// otherwise they all wait for the same time.
    #[must_use]
    pub const fn with_rng(min: Duration, max: Duration, rng: R) -> Self {
        let min = to_millis(min);

        Self {
            min,
            max: to_millis(max),
            next: min,
            jitter: DEFAULT_JITTER,
            rng,
        }
    }

    /// Sets how much the delay can be changed by the jitter, in both directions.
    ///
    /// With 10% a delay of 10 seconds is between 9 and 11 seconds. With 0% there is no jitter.
    #[must_use]
    pub const fn with_jitter(mut self, jitter: Percentage) -> Self {
        self.jitter = jitter;
        self
    }

    /// Starts again from the first delay, after a successful connection.
    pub fn reset(&mut self) {
        self.next = self.min;
    }
}

impl<R> Backoff<R>
where
    R: Rng,
{
    /// Returns how long to wait before the next attempt.
    #[must_use]
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next.min(self.max);
        self.next = delay.saturating_mul(2);

        // Divided first, so it can't overflow
        let jitter = u64::from(self.jitter.get());
        let spread = delay / 100 * jitter + delay % 100 * jitter / 100;

        // The range is never empty, since the delay is at least 1
        let shortest = delay.saturating_sub(spread).max(1);
        let longest = delay.saturating_add(spread);

        Duration::from_millis(self.rng.random_range(shortest..=longest))
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    #[cfg(not(feature = "std"))]
    use rand::SeedableRng;

    use super::*;

    const MIN: Duration = Duration::from_millis(100);
    const MAX: Duration = Duration::from_secs(1);

    const NO_JITTER: Percentage = Percentage::new(0).unwrap();
    const FULL_JITTER: Percentage = Percentage::new(100).unwrap();

    fn backoff(min: Duration, max: Duration) -> Backoff<SmallRng> {
        Backoff::with_rng(min, max, SmallRng::seed_from_u64(42))
    }

    #[test]
    fn doubles_up_to_the_maximum() {
        let mut backoff = backoff(MIN, MAX).with_jitter(NO_JITTER);

        for _ in 0..2 {
            for exp in [100, 200, 400, 800, 1000, 1000] {
                assert_eq!(backoff.next_delay(), Duration::from_millis(exp));
            }

            backoff.reset();
        }
    }

    #[test]
    fn jitter_is_in_both_directions() {
        let mut backoff = backoff(MIN, MAX);

        // The jitter is not added to the following delays
        for base in [100, 200, 400, 800, 1000, 1000].map(Duration::from_millis) {
            let delay = backoff.next_delay();
            assert!(
                delay >= base * 8 / 10 && delay <= base * 12 / 10,
                "{delay:?}"
            );
        }

        // Also when the maximum is reached
        let delays: Vec<Duration> = (0..1000).map(|_| backoff.next_delay()).collect();
        let shortest = *delays.iter().min().unwrap();
        let longest = *delays.iter().max().unwrap();

        assert!(
            shortest >= MAX * 80 / 100 && shortest < MAX * 85 / 100,
            "{shortest:?}"
        );
        assert!(
            longest <= MAX * 120 / 100 && longest > MAX * 115 / 100,
            "{longest:?}"
        );
    }

    #[cfg(feature = "std")]
    #[test]
    fn default_rng_has_a_different_seed() {
        let delays = || {
            let mut backoff = Backoff::new(MAX, MAX);

            [(); 10].map(|()| backoff.next_delay())
        };

        let (first, second) = (delays(), delays());

        for delay in first.iter().chain(&second) {
            assert!(
                *delay >= MAX * 8 / 10 && *delay <= MAX * 12 / 10,
                "{delay:?}"
            );
        }
        assert_ne!(first, second);
    }

    #[test]
    fn full_jitter() {
        let mut backoff = backoff(MAX, MAX).with_jitter(FULL_JITTER);

        let delays: Vec<Duration> = (0..1000).map(|_| backoff.next_delay()).collect();

        assert!(delays.iter().all(|delay| *delay <= MAX * 2));
        assert!(delays.iter().any(|delay| *delay < MAX / 10));
        assert!(delays.iter().any(|delay| *delay > MAX * 19 / 10));
    }

    #[test]
    fn whole_milliseconds() {
        let mut backoff = backoff(MIN, MAX);

        for _ in 0..1000 {
            let delay = backoff.next_delay();
            assert_eq!(delay.subsec_nanos() % 1_000_000, 0, "{delay:?}");
        }
    }

    #[test]
    fn rounds_up_to_milliseconds() {
        let mut short = backoff(Duration::from_nanos(1), MAX).with_jitter(NO_JITTER);
        for exp in [1, 2, 4] {
            assert_eq!(short.next_delay(), Duration::from_millis(exp));
        }

        let mut fraction = backoff(Duration::from_micros(1500), MAX).with_jitter(NO_JITTER);
        assert_eq!(fraction.next_delay(), Duration::from_millis(2));
    }

    #[test]
    fn always_returns_a_delay() {
        let durations = [
            Duration::ZERO,
            Duration::from_nanos(1),
            Duration::from_millis(1),
            Duration::from_secs(1),
            Duration::MAX,
        ];

        for min in durations {
            for max in durations {
                for jitter in [0, 1, 20, 99, 100] {
                    let jitter = Percentage::new(jitter).unwrap();
                    let mut backoff = backoff(min, max).with_jitter(jitter);

                    // Enough to reach the longest delay
                    for _ in 0..100 {
                        let delay = backoff.next_delay();
                        assert!(delay >= Duration::from_millis(1), "{backoff:?}");
                    }
                }
            }
        }
    }

    #[cfg(feature = "std")]
    #[test]
    fn fallback_seed_is_usable() {
        let rng = SmallRng::seed_from_u64(fallback_seed());
        let delay = Backoff::with_rng(MAX, MAX, rng).next_delay();

        assert!(delay >= MAX * 8 / 10 && delay <= MAX * 12 / 10, "{delay:?}");
    }

    #[test]
    fn limits() {
        let mut zero = backoff(Duration::ZERO, MAX);
        assert_eq!(zero.next_delay(), Duration::from_millis(1));

        // The minimum is limited too
        let mut inverted = backoff(MAX, MIN).with_jitter(NO_JITTER);
        assert_eq!(inverted.next_delay(), MIN);

        let mut longest = backoff(Duration::MAX, Duration::MAX).with_jitter(NO_JITTER);
        for _ in 0..3 {
            assert_eq!(longest.next_delay(), Duration::from_millis(u64::MAX));
        }
    }
}
