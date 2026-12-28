//! Builder for a publish packet

use core::fmt::Display;
use core::num::NonZero;

use crate::v3::Qos;
use crate::v3::common::fixed::TypeFlags;

/// QoS of a publish packet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PublishQos {
    /// At most once delivery.
    #[default]
    AtMostOnce,
    /// At least once delivery.
    AtLeastOnce {
        /// Whether the packet is a duplicate.
        dup: bool,
    },
    /// Exactly once delivery.
    ExactlyOnce {
        /// Whether the packet is a duplicate.
        dup: bool,
    },
}

impl Display for PublishQos {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PublishQos::AtMostOnce => write!(f, "QoS(0)"),
            PublishQos::AtLeastOnce { dup } => write!(f, "QoS(1) Dup({dup})"),
            PublishQos::ExactlyOnce { dup } => write!(f, "QoS(2) Dup({dup})"),
        }
    }
}

/// Builder for a Publish packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishBuilder<'a> {
    pub(crate) flags: TypeFlags,
    pub(crate) pkid: Option<NonZero<u16>>,
    pub(crate) topic: &'a str,
    // TODO: make this a generic for a trait like WriteTo, to write this into the writer
    pub(crate) payload: &'a [u8],
}

impl<'a> PublishBuilder<'a> {
    /// Create a new publish packet with the given topic and payload.
    pub fn new(topic: &'a str, payload: &'a [u8]) -> Self {
        Self {
            flags: TypeFlags::empty(),
            pkid: None,
            topic,
            payload,
        }
    }

    /// Sets the retain flag on the packet
    pub fn retain(mut self) -> Self {
        self.flags |= TypeFlags::PUBLISH_RETAIN;

        self
    }

    /// Sets the QoS of the publish.
    ///
    /// A PUBLISH with QoS 1 or 2 needs a packet identifier, set with [`PublishBuilder::pkid`].
    /// Setting QoS 0 clears the packet identifier.
    pub fn qos(mut self, qos: PublishQos) -> Self {
        // TODO: maybe add a type parameter to the builder so this can only be called once
        self.flags &=
            !(TypeFlags::PUBLISH_QOS_1 | TypeFlags::PUBLISH_QOS_2 | TypeFlags::PUBLISH_DUP);

        let (qos, dup) = match qos {
            PublishQos::AtMostOnce => {
                self.pkid = None;

                return self;
            }
            PublishQos::AtLeastOnce { dup } => (TypeFlags::PUBLISH_QOS_1, dup),
            PublishQos::ExactlyOnce { dup } => (TypeFlags::PUBLISH_QOS_2, dup),
        };

        self.flags |= qos;

        if dup {
            self.flags |= TypeFlags::PUBLISH_DUP;
        }

        self
    }

    /// Sets the packet identifier, required for QoS 1 and 2 and not allowed for QoS 0.
    #[must_use]
    pub fn pkid(mut self, pkid: NonZero<u16>) -> Self {
        self.pkid = Some(pkid);

        self
    }

    /// Returns the length in bytes of the payload.
    #[must_use]
    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }

    /// Returns the QoS of the PUBLISH.
    #[must_use]
    pub fn qos_level(&self) -> Qos {
        self.flags.publish_qos()
    }

    /// Returns `true` if the PUBLISH has QoS 1 or 2, and needs a packet identifier.
    pub(crate) fn needs_pkid(&self) -> bool {
        self.qos_level() != Qos::AtMostOnce
    }
}
