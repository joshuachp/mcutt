//! Builder for UNSUBSCRIBE packets.

use core::borrow::Borrow;
use core::num::NonZero;

/// Creates a subscribe packet.
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct UnsubscribeBuilder<T> {
    pub(crate) pkid: NonZero<u16>,
    pub(crate) filters: T,
}

impl<T> UnsubscribeBuilder<T> {
    /// Changes the packet identifier, for a packet created before it's assigned.
    pub fn set_pkid(&mut self, pkid: NonZero<u16>) {
        self.pkid = pkid;
    }

    /// Creates an unsubscribe packet with the packet identifier and the filters.
    pub fn new<S>(pkid: NonZero<u16>, topic_filters: T) -> Self
    where
        for<'a> &'a T: IntoIterator<Item = &'a S>,
        S: Borrow<str>,
    {
        Self {
            pkid,
            filters: topic_filters,
        }
    }

    /// Returns the packet identifier.
    #[must_use]
    pub fn pkid(&self) -> NonZero<u16> {
        self.pkid
    }
}

impl<'a> UnsubscribeBuilder<[&'a str; 1]> {
    /// Creates an unsubscribe with a single topic
    pub fn with_topic(pkid: NonZero<u16>, topic: &'a str) -> Self {
        Self::new(pkid, [topic])
    }
}
