//! Builder for UNSUBSCRIBE packets.

use core::borrow::Borrow;
use core::num::NonZero;

/// Creates a subscribe packet.
#[derive(Debug)]
pub struct UnsubscribeBuilder<T> {
    pub(crate) pkid: Option<NonZero<u16>>,
    pub(crate) filters: T,
}

impl<T> UnsubscribeBuilder<T> {
    /// Creates an unsubscribe packet.
    ///
    /// A packet identifier must be set with [`UnsubscribeBuilder::pkid`] before encoding it.
    pub fn new<S>(topic_filters: T) -> Self
    where
        for<'a> &'a T: IntoIterator<Item = &'a S>,
        S: Borrow<str>,
    {
        Self {
            pkid: None,
            filters: topic_filters,
        }
    }

    /// Sets the packet identifier.
    #[must_use]
    pub fn pkid(mut self, pkid: NonZero<u16>) -> Self {
        self.pkid = Some(pkid);

        self
    }
}

impl<'a> UnsubscribeBuilder<[&'a str; 1]> {
    /// Creates an unsubscribe with a single topic
    pub fn with_topic(topic: &'a str) -> Self {
        Self::new([topic])
    }
}
