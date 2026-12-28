//! Platform specific timer, to wake up a [`mio::Poll`] at a regular interval.
//!
//! Every implementation has the same interface:
//!
//! - `Timer::new` creates a disarmed timer, that wakes up the poll with the token when it ticks.
//! - `Timer::set` arms the timer to tick at every interval, or disarms it with [`None`].
//! - `Timer::expired` returns if the timer ticked since the last call. It never blocks.

#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "timerfd.rs"]
mod imp;

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
))]
#[path = "kqueue.rs"]
mod imp;

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

#[cfg(not(any(
    windows,
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
)))]
compile_error!("the `sync` feature is not supported on this platform");

pub(crate) use self::imp::Timer;

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const TOKEN: mio::Token = mio::Token(7);
    const INTERVAL: Duration = Duration::from_millis(50);
    /// Longer than several intervals, also on a busy machine.
    const LONG: Duration = Duration::from_secs(5);

    fn setup() -> (mio::Poll, Timer) {
        let poll = mio::Poll::new().unwrap();
        let timer = Timer::new(poll.registry(), TOKEN).unwrap();

        (poll, timer)
    }

    /// Polls until the timer ticks, returning false on timeout.
    fn wait_tick(poll: &mut mio::Poll, timer: &mut Timer, timeout: Duration) -> bool {
        let mut events = mio::Events::with_capacity(8);
        let deadline = Instant::now() + timeout;

        loop {
            if timer.expired().unwrap() {
                return true;
            }

            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };

            poll.poll(&mut events, Some(left)).unwrap();
            assert!(events.iter().all(|event| event.token() == TOKEN));
        }
    }

    #[test]
    fn disarmed_timer_never_expires() {
        let (mut poll, mut timer) = setup();

        assert!(!wait_tick(&mut poll, &mut timer, INTERVAL * 4));

        // Disarming twice is not an error
        timer.set(None).unwrap();
        timer.set(None).unwrap();
    }

    #[test]
    fn ticks_repeatedly_and_wakes_the_poll() {
        let (mut poll, mut timer) = setup();
        let start = Instant::now();

        timer.set(Some(INTERVAL)).unwrap();

        for _ in 0..4 {
            assert!(wait_tick(&mut poll, &mut timer, LONG));
        }

        let elapsed = start.elapsed();
        // The system clock could have a coarse resolution
        assert!(elapsed >= INTERVAL * 3, "ticks too fast: {elapsed:?}");
        assert!(elapsed < LONG, "the poll was not woken up: {elapsed:?}");
    }

    #[test]
    fn disarming_stops_the_ticks() {
        let (mut poll, mut timer) = setup();

        timer.set(Some(INTERVAL)).unwrap();
        assert!(wait_tick(&mut poll, &mut timer, LONG));

        timer.set(None).unwrap();
        // Discard a tick that happened while disarming
        std::thread::sleep(INTERVAL);
        timer.expired().unwrap();

        assert!(!wait_tick(&mut poll, &mut timer, INTERVAL * 4));
    }

    #[test]
    fn drop_while_armed() {
        for _ in 0..50 {
            let (_poll, mut timer) = setup();

            timer.set(Some(Duration::from_millis(1))).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}
