//! PUBLISH packets received from the Server.

use alloc::boxed::Box;
use core::num::NonZero;

use mcutt_core::bytes::{Decode, Error, ErrorKind};
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::common::fixed::{ControlPacketType, FixedHeaderSlice};
use mcutt_packets::v3::common::packet_id::PacketId;
use mcutt_packets::v3::publish::{Publish, PublishAck};

/// Set of packet identifiers.
#[derive(Debug)]
struct PkidSet {
    bits: Box<[u64; 1024]>,
}

impl PkidSet {
    fn new() -> Self {
        Self {
            bits: Box::new([0; 1024]),
        }
    }

    fn position(pkid: NonZero<u16>) -> (usize, u64) {
        let pkid = usize::from(pkid.get());

        (pkid / 64, 1 << (pkid % 64))
    }

    fn contains(&self, pkid: NonZero<u16>) -> bool {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] & bit != 0
    }

    fn insert(&mut self, pkid: NonZero<u16>) {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] |= bit;
    }

    /// Removes the packet identifier.
    fn remove(&mut self, pkid: NonZero<u16>) {
        let (idx, bit) = Self::position(pkid);

        self.bits[idx] &= !bit;
    }
}

/// PUBLISH packets with QoS 2 received and not released by a PUBREL.
#[derive(Debug)]
pub(crate) struct Incoming {
    qos2: PkidSet,
}

impl Incoming {
    /// Creates the state without any PUBLISH received.
    pub(crate) fn new() -> Self {
        Self {
            qos2: PkidSet::new(),
        }
    }

    /// Returns the packet identifier if the frame is a PUBLISH with QoS 2 not released yet.
    ///
    /// Until the PUBREL, the same PUBLISH MUST be acknowledged but not delivered again
    /// [MQTT-4.3.3-2].
    ///
    /// # Errors
    ///
    /// If the packet is malformed.
    pub(crate) fn duplicate(&self, frame: &[u8]) -> Result<Option<NonZero<u16>>, Error> {
        let (fixed, _) = FixedHeaderSlice::parse(frame)?;

        if fixed.packet_type() != ControlPacketType::Publish
            || fixed.flags().publish_qos() != Qos::ExactlyOnce
        {
            return Ok(None);
        }

        let pkid = Publish::consume(frame)?
            .pkid()
            .map(PacketId::read)
            .ok_or(Error::new(ErrorKind::Invalid, "PUBLISH QoS 2 without pkid"))?;

        Ok(self.qos2.contains(pkid).then_some(pkid))
    }

    /// Stores the identifier of a received PUBLISH, if it has to be released by a PUBREL.
    pub(crate) fn received(&mut self, ack: PublishAck) {
        if ack.qos() == Qos::ExactlyOnce {
            self.qos2.insert(ack.pkid());
        }
    }

    /// Releases the identifier for a received PUBREL.
    pub(crate) fn released(&mut self, pkid: NonZero<u16>) {
        self.qos2.remove(pkid);
    }
}

impl Default for Incoming {
    fn default() -> Self {
        Self::new()
    }
}

/// Acknowledgement for the last PUBLISH received, to be sent by the application.
///
/// There is only one, so the acknowledgements are sent in the order the PUBLISH packets were
/// received [MQTT-4.6.0-2] [MQTT-4.6.0-3].
#[derive(Debug, Default)]
pub(crate) struct PendingAck(Option<PublishAck>);

impl PendingAck {
    pub(crate) fn set(&mut self, ack: PublishAck) {
        self.0 = Some(ack);
    }

    /// Checks that another packet can be received.
    ///
    /// # Errors
    ///
    /// If the last PUBLISH was not acknowledged.
    pub(crate) fn ensure_acked(&self) -> Result<(), Error> {
        if self.0.is_some() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "the PUBLISH received must be acknowledged first",
            ));
        }

        Ok(())
    }

    /// Checks that the acknowledgement is for the last PUBLISH.
    ///
    /// # Errors
    ///
    /// If it's for another packet, or it was already sent.
    pub(crate) fn ensure_matches(&self, ack: PublishAck) -> Result<(), Error> {
        if self.0 != Some(ack) {
            return Err(Error::new(
                ErrorKind::Invalid,
                "acknowledgement doesn't match the PUBLISH received",
            ));
        }

        Ok(())
    }

    /// Marks the PUBLISH as acknowledged.
    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkid_set() {
        let mut set = PkidSet::new();
        let pkids = [1, 63, 64, 65, u16::MAX].map(|pkid| NonZero::new(pkid).unwrap());

        for pkid in pkids {
            assert!(!set.contains(pkid));
            set.insert(pkid);
            assert!(set.contains(pkid));
        }

        set.remove(pkids[2]);
        assert!(!set.contains(pkids[2]));
        assert!(set.contains(pkids[1]));
        assert!(set.contains(pkids[3]));
    }
}
