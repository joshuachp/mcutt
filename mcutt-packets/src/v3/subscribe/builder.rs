//! Builder for subscribe

use core::num::NonZero;

use super::ack::SubAckCode;
use super::topic::RequestedQos;

/// Topic to subscribe to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscribeFilter<'a> {
    /// Topic to subscribe on
    pub topic: &'a str,
    // TODO: should we use a single QOS for the public interface of the crate
    /// Requested quality of service for the topic
    pub qos: RequestedQos,
}

/// Creates a subscribe packet.
#[derive(Debug)]
pub struct SubscribeBuilder<'a> {
    pub(crate) pkid: Option<NonZero<u16>>,
    pub(crate) filters: &'a [SubscribeFilter<'a>],
}

impl<'a> SubscribeBuilder<'a> {
    /// Creates a new subscribe filter.
    ///
    /// A packet identifier must be set with [`SubscribeBuilder::pkid`] before encoding it.
    pub fn new(topic_filters: &'a [SubscribeFilter]) -> Self {
        Self {
            pkid: None,
            filters: topic_filters,
        }
    }

    /// Set the filter to a single topic
    pub fn with_topic(topic: &'a SubscribeFilter) -> Self {
        Self::new(core::slice::from_ref(topic))
    }

    /// Sets the packet identifier.
    #[must_use]
    pub fn pkid(mut self, pkid: NonZero<u16>) -> Self {
        self.pkid = Some(pkid);

        self
    }
}

#[derive(Debug)]
pub(crate) struct SubAckBuilder<'a> {
    pub(crate) pkid: NonZero<u16>,
    pub(crate) return_codes: &'a [SubAckCode],
}
