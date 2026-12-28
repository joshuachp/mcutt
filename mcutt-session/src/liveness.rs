//! Detection of a Server that doesn't answer.

use core::ops::Add;
use core::time::Duration;

use mcutt_packets::v3::connect::KeepAlive;

/// Decides when to send a PINGREQ, and when the Network Connection is dead.
///
/// The Server has a whole keep alive to answer a PINGREQ. Anything received is an answer, since the
/// PINGRESP could arrive after other packets.
///
/// [`Liveness::tick`] must be called at every [`Liveness::interval`]. It's generic over the instant,
/// since the clock is the one of the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Liveness<I> {
    /// How long to wait for an answer.
    timeout: Duration,
    /// Something was received since the last tick.
    active: bool,
    /// Time of the first PINGREQ without an answer.
    waiting: Option<I>,
}

impl<I> Liveness<I>
where
    I: Copy + Add<Duration, Output = I>,
{
    /// Creates the state of a new connection, or returns [`None`] if the keep alive is disabled.
    #[must_use]
    pub fn new(keep_alive: KeepAlive) -> Option<Self> {
        keep_alive.is_enabled().then(|| Self {
            timeout: keep_alive.read(),
            // The CONNACK
            active: true,
            waiting: None,
        })
    }

    /// Returns how often to check if a PINGREQ must be sent.
    ///
    /// It's half of the keep alive. A PINGREQ is sent on a tick if no other packet was sent since the
    /// previous one, so the interval between packets never exceeds the keep alive [MQTT-3.1.2-23].
    #[must_use]
    pub fn interval(&self) -> Duration {
        self.timeout / 2
    }

    /// The Server is alive, it must be called for any byte received.
    pub fn progress(&mut self) {
        self.active = true;
        self.waiting = None;
    }

    /// Returns whether to send a PINGREQ, given if any packet was sent since the last tick.
    ///
    /// It's needed if nothing was sent [MQTT-3.1.2-23]. Also if nothing was received, to know if the
    /// Server is still there while the Client is only sending.
    #[must_use]
    pub fn tick(&mut self, sent: bool) -> bool {
        let active = core::mem::take(&mut self.active);

        !sent || (!active && self.waiting.is_none())
    }

    /// Starts to wait for the answer to a PINGREQ, if it's not already waiting for another one.
    pub fn pinged(&mut self, now: I) {
        self.waiting.get_or_insert(now);
    }

    /// Returns when the Network Connection is dead, if nothing is received before.
    ///
    /// The bytes that already arrived must be read before closing it, the application could have not
    /// received for a while.
    #[must_use]
    pub fn deadline(&self) -> Option<I> {
        self.waiting.map(|start| start + self.timeout)
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn liveness() -> Liveness<Duration> {
        Liveness::new(KeepAlive::from(10)).unwrap()
    }

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn disabled_without_a_keep_alive() {
        assert_eq!(Liveness::<Duration>::new(KeepAlive::from(0)), None);
    }

    #[test]
    fn interval_is_half_of_the_keep_alive() {
        assert_eq!(liveness().interval(), secs(5));
    }

    #[test]
    fn pings_when_nothing_is_sent() {
        let mut liveness = liveness();

        // Also while receiving
        for _ in 0..3 {
            liveness.progress();
            assert!(liveness.tick(false));
        }

        liveness.progress();
        assert!(!liveness.tick(true));
        assert_eq!(liveness.deadline(), None);
    }

    #[test]
    fn pings_once_when_only_sending() {
        let mut liveness = liveness();

        // The CONNACK was received
        assert!(!liveness.tick(true));
        assert!(liveness.tick(true));
        liveness.pinged(secs(10));

        // Already waiting for an answer
        assert!(!liveness.tick(true));
        // But a packet must still be sent
        assert!(liveness.tick(false));
        liveness.pinged(secs(20));

        // It's from the first one
        assert_eq!(liveness.deadline(), Some(secs(10) + TIMEOUT));
    }

    #[test]
    fn progress_stops_waiting() {
        let mut liveness = liveness();
        liveness.pinged(secs(10));
        liveness.progress();
        assert_eq!(liveness.deadline(), None);

        assert!(!liveness.tick(true));
        assert!(liveness.tick(true));
        liveness.pinged(secs(30));
        assert_eq!(liveness.deadline(), Some(secs(30) + TIMEOUT));
    }

    /// The ticks don't shorten the wait, the next one could arrive just after one that is late.
    #[test]
    fn deadline_does_not_depend_on_the_ticks() {
        let mut liveness = liveness();
        liveness.pinged(secs(9));

        for _ in 0..5 {
            let _ = liveness.tick(false);
        }

        assert_eq!(liveness.deadline(), Some(secs(9) + TIMEOUT));
    }
}
