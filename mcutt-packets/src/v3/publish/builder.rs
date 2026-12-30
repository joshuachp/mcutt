//! Builder for a publish packet

use core::fmt::Display;
use core::num::NonZero;

use crate::v3::Qos;
use crate::v3::common::fixed::TypeFlags;

/// QoS of a publish packet.
///
/// A PUBLISH has a packet identifier only for QoS 1 and 2, so it's part of the QoS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PublishQos {
    /// At most once delivery.
    #[default]
    AtMostOnce,
    /// At least once delivery.
    AtLeastOnce {
        /// Packet identifier.
        pkid: NonZero<u16>,
        /// Whether the packet is a duplicate.
        dup: bool,
    },
    /// Exactly once delivery.
    ExactlyOnce {
        /// Packet identifier.
        pkid: NonZero<u16>,
        /// Whether the packet is a duplicate.
        dup: bool,
    },
}

impl PublishQos {
    /// Returns the packet identifier, or [`None`] for QoS 0.
    #[must_use]
    pub fn pkid(&self) -> Option<NonZero<u16>> {
        match self {
            PublishQos::AtMostOnce => None,
            PublishQos::AtLeastOnce { pkid, .. } | PublishQos::ExactlyOnce { pkid, .. } => {
                Some(*pkid)
            }
        }
    }

    /// Returns `true` if the packet is a duplicate.
    #[must_use]
    pub fn dup(&self) -> bool {
        match self {
            PublishQos::AtMostOnce => false,
            PublishQos::AtLeastOnce { dup, .. } | PublishQos::ExactlyOnce { dup, .. } => *dup,
        }
    }

    /// Returns the QoS level.
    #[must_use]
    pub fn level(&self) -> Qos {
        match self {
            PublishQos::AtMostOnce => Qos::AtMostOnce,
            PublishQos::AtLeastOnce { .. } => Qos::AtLeastOnce,
            PublishQos::ExactlyOnce { .. } => Qos::ExactlyOnce,
        }
    }
}

impl Display for PublishQos {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PublishQos::AtMostOnce => write!(f, "QoS(0)"),
            PublishQos::AtLeastOnce { pkid, dup } => {
                write!(f, "QoS(1) pkid({pkid}) Dup({dup})")
            }
            PublishQos::ExactlyOnce { pkid, dup } => {
                write!(f, "QoS(2) pkid({pkid}) Dup({dup})")
            }
        }
    }
}

/// Builder for a Publish packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishBuilder<'a> {
    pub(crate) qos: PublishQos,
    pub(crate) retain: bool,
    pub(crate) topic: &'a str,
    // TODO: make this a generic for a trait like WriteTo, to write this into the writer
    pub(crate) payload: &'a [u8],
}

/// Only the length of the payload is logged.
#[cfg(feature = "defmt")]
impl defmt::Format for PublishBuilder<'_> {
    fn format(&self, f: defmt::Formatter<'_>) {
        defmt::write!(
            f,
            "PublishBuilder topic({=str}) {} retain({=bool}) payload({=usize} bytes)",
            self.topic,
            self.qos,
            self.retain,
            self.payload.len()
        );
    }
}

impl<'a> PublishBuilder<'a> {
    /// Create a new publish packet with the given topic and payload.
    ///
    /// It has QoS 0, use [`PublishBuilder::qos`] to change it.
    pub fn new(topic: &'a str, payload: &'a [u8]) -> Self {
        Self {
            qos: PublishQos::AtMostOnce,
            retain: false,
            topic,
            payload,
        }
    }

    /// Sets the retain flag on the packet
    pub fn retain(mut self) -> Self {
        self.retain = true;

        self
    }

    /// Sets the QoS of the publish, with the packet identifier for QoS 1 and 2.
    pub fn qos(mut self, qos: PublishQos) -> Self {
        self.qos = qos;

        self
    }

    /// Returns the topic of the PUBLISH.
    #[must_use]
    pub fn topic(&self) -> &'a str {
        self.topic
    }

    /// Returns the payload of the PUBLISH.
    #[must_use]
    pub fn payload(&self) -> &'a [u8] {
        self.payload
    }

    /// Returns the length in bytes of the payload.
    #[must_use]
    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }

    /// Returns `true` if the retain flag is set.
    #[must_use]
    pub fn is_retain(&self) -> bool {
        self.retain
    }

    /// Returns the QoS of the PUBLISH, with the packet identifier.
    #[must_use]
    pub fn publish_qos(&self) -> PublishQos {
        self.qos
    }

    /// Returns the packet identifier, or [`None`] for QoS 0.
    #[must_use]
    pub fn pkid(&self) -> Option<NonZero<u16>> {
        self.qos.pkid()
    }

    /// Returns the flags of the fixed header.
    pub(crate) fn flags(&self) -> TypeFlags {
        let mut flags = match self.qos {
            PublishQos::AtMostOnce => TypeFlags::empty(),
            PublishQos::AtLeastOnce { .. } => TypeFlags::PUBLISH_QOS_1,
            PublishQos::ExactlyOnce { .. } => TypeFlags::PUBLISH_QOS_2,
        };

        if self.qos.dup() {
            flags |= TypeFlags::PUBLISH_DUP;
        }

        if self.retain {
            flags |= TypeFlags::PUBLISH_RETAIN;
        }

        flags
    }
}
