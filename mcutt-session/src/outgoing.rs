//! Packets sent and waiting for an acknowledgement.

use alloc::vec::Vec;
use core::num::NonZero;

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_core::slab::{Entry, Slab};
use mcutt_packets::v3::Qos;
use tracing::warn;

/// Acknowledgement a sent packet is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inflight {
    /// PUBLISH with QoS 1.
    PubAck,
    /// PUBLISH with QoS 2.
    PubRec,
    /// PUBREL sent for a PUBLISH with QoS 2.
    PubComp,
    /// SUBSCRIBE.
    SubAck,
    /// UNSUBSCRIBE.
    UnsubAck,
}

impl Inflight {
    /// Returns the acknowledgement for a PUBLISH, or [`None`] for QoS 0.
    #[must_use]
    pub fn for_publish(qos: Qos) -> Option<Self> {
        match qos {
            Qos::AtMostOnce => None,
            Qos::AtLeastOnce => Some(Inflight::PubAck),
            Qos::ExactlyOnce => Some(Inflight::PubRec),
        }
    }
}

/// Returns the packet identifier for an index of the slab.
fn pkid_from_index(idx: u16) -> NonZero<u16> {
    NonZero::<u16>::MIN.saturating_add(idx)
}

/// Returns the index of the slab for a packet identifier.
fn index_from_pkid(pkid: NonZero<u16>) -> u16 {
    pkid.get() - 1
}

/// Packet identifiers in use for the sent packets.
#[derive(Debug)]
pub(crate) struct Outgoing {
    /// The packet identifier is the index + 1.
    slab: Slab<Vec<Entry<Inflight>>>,
}

impl Outgoing {
    /// Creates the state without any packet in flight.
    pub(crate) fn new() -> Self {
        Self {
            // Packet identifiers from 1 to 65535
            slab: Slab::new(u16::MAX),
        }
    }

    /// Sends a packet with a new packet identifier, that is in use until the acknowledgement.
    ///
    /// The identifier is never one already in use [MQTT-2.3.1-2].
    ///
    /// # Errors
    ///
    /// If all the identifiers are in use or the `write` closure failed. The identifier is not used
    /// in the latter case.
    pub(crate) fn try_insert<F>(
        &mut self,
        inflight: Inflight,
        write: F,
    ) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<(), Error>,
    {
        self.slab
            .try_insert(|idx| {
                let pkid = pkid_from_index(idx);

                write(pkid).map(|()| (inflight, pkid))
            })?
            .ok_or(Error::new(
                ErrorKind::OutOfRange,
                "no free packet identifier",
            ))
    }

    /// Releases the packet identifier of an acknowledged packet.
    ///
    /// The packet identifier can be reused after this [MQTT-2.3.1-3].
    pub(crate) fn release(&mut self, pkid: NonZero<u16>, expected: Inflight) {
        let idx = index_from_pkid(pkid);

        if self.slab.get(idx) == Some(&expected) {
            self.slab.remove(idx);
        } else {
            warn!(
                pkid,
                ?expected,
                "acknowledgement for a packet not in flight"
            );
        }
    }

    /// Updates the state for a received PUBREC, returning whether the PUBREL must be sent.
    ///
    /// The packet identifier stays in use until the PUBCOMP.
    pub(crate) fn pubrec(&mut self, pkid: NonZero<u16>) -> bool {
        match self.slab.get_mut(index_from_pkid(pkid)) {
            Some(entry) if *entry == Inflight::PubRec => {
                *entry = Inflight::PubComp;

                true
            }
            entry => {
                warn!(pkid, ?entry, "PUBREC for a packet not waiting for it");

                false
            }
        }
    }
}

impl Default for Outgoing {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn insert(outgoing: &mut Outgoing, inflight: Inflight) -> u16 {
        outgoing.try_insert(inflight, |_| Ok(())).unwrap().get()
    }

    #[test]
    fn released_only_by_the_expected_ack() {
        let mut outgoing = Outgoing::new();
        let one = NonZero::new(1).unwrap();

        assert_eq!(insert(&mut outgoing, Inflight::PubAck), 1);

        outgoing.release(one, Inflight::SubAck);
        assert_eq!(insert(&mut outgoing, Inflight::PubAck), 2);

        outgoing.release(one, Inflight::PubAck);
        assert_eq!(insert(&mut outgoing, Inflight::PubAck), 1);
    }

    #[test]
    fn pubrec_responds_once() {
        let mut outgoing = Outgoing::new();
        let one = NonZero::new(1).unwrap();

        insert(&mut outgoing, Inflight::PubRec);

        assert!(outgoing.pubrec(one));
        assert!(!outgoing.pubrec(one));

        outgoing.release(one, Inflight::PubComp);
        assert_eq!(insert(&mut outgoing, Inflight::PubRec), 1);
    }

    #[test]
    fn errors_when_all_the_identifiers_are_in_use() {
        let mut outgoing = Outgoing::new();

        for i in 1..=u16::MAX {
            assert_eq!(insert(&mut outgoing, Inflight::PubAck), i);
        }

        let err = outgoing
            .try_insert(Inflight::PubAck, |_| Ok(()))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::OutOfRange);
    }
}
