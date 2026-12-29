//! Storage of the packets sent and waiting for an acknowledgement.
//!
//! A [`Store`] assigns the packet identifiers and keeps the packets until the Server acknowledges
//! them, so they can be sent again on a new connection. [`MemoryStore`] is the default one, and
//! `SqliteStore` also keeps the packets when the application restarts.
//!
//! It's the Session state of the Client: the PUBLISH and PUBREL packets sent, and the PUBLISH packets
//! with QoS 2 received, that are not completely acknowledged.
//!
//! # Feature flags
//!
//! - `sqlite`: Enables `SqliteStore`, that uses an SQLite database. It needs the standard library, and
//!   links the SQLite of the system by default, version 3.45.3 or later.
//! - `vendored`: Compiles the native libraries from source, instead of using the ones of the system. It
//!   needs a C compiler.
//! - `bindgen`: Generates the bindings of the native libraries while building. It needs `libclang`.
//!
//! The `vendored` and `bindgen` features are for the dependencies enabled by the other features. They
//! do nothing by themselves.

#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;
#[cfg(feature = "sqlite")]
extern crate std;

use alloc::borrow::Cow;
use alloc::string::String;
use alloc::vec::Vec;
use core::num::NonZero;

use mcutt_core::bytes::Error;
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};

#[cfg(test)]
mod conformance;
mod memory;
mod pkid_set;
#[cfg(feature = "sqlite")]
mod sqlite;

pub use self::memory::MemoryStore;
#[cfg(feature = "sqlite")]
pub use self::sqlite::{SqliteError, SqliteStore};

/// Stores the packets sent until they are acknowledged.
///
/// The clients update it, the application only has to provide one. The methods are called while the
/// connection is locked, so they should not block for long.
pub trait Store {
    /// Reserves an unused packet identifier, as [`Entry::Reserved`].
    ///
    /// The identifier is in use until it's [removed](Store::remove) [MQTT-2.3.1-2].
    ///
    /// # Errors
    ///
    /// If all the identifiers are in use, or the store failed.
    fn reserve(&mut self) -> Result<NonZero<u16>, Error>;

    /// Returns the state of a packet identifier, or [`None`] if it's not in use.
    ///
    /// It's the state of the entry returned by [`Store::get`], without reading the packet.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error>;

    /// Returns the entry of a packet identifier, or [`None`] if it's not in use.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn get(&self, pkid: NonZero<u16>) -> Result<Option<Cow<'_, Entry>>, Error>;

    /// Replaces the entry of a packet identifier in use, moving it last in the order of
    /// [`Store::unacked`].
    ///
    /// # Errors
    ///
    /// If the packet identifier is not in use, or the store failed.
    fn set(&mut self, pkid: NonZero<u16>, entry: Entry) -> Result<(), Error>;

    /// Changes an [`Entry::Queued`] to an [`Entry::Publish`], moving it last in the order of
    /// [`Store::unacked`].
    ///
    /// It's called before the PUBLISH is sent for the first time.
    ///
    /// # Errors
    ///
    /// If the entry is not queued, or the store failed.
    fn mark_sent(&mut self, pkid: NonZero<u16>) -> Result<(), Error>;

    /// Removes an entry, the packet identifier can be reserved again.
    ///
    /// It does nothing if the identifier is not in use.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error>;

    /// Removes all the entries for which the closure returns `false`.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn retain<F>(&mut self, f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool;

    /// Returns the identifiers of the PUBLISH and PUBREL packets not acknowledged, in the order they
    /// were sent or [queued](Entry::Queued).
    ///
    /// It's the order to send them on a new connection [MQTT-4.6.0-1].
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn unacked(&self) -> Result<Vec<NonZero<u16>>, Error>;

    /// Returns the client id of the Session the packets belong to [MQTT-3.1.3-2].
    ///
    /// It's [`None`] if the Session must not be resumed, for example after a clean session
    /// [MQTT-3.1.2-6].
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn session(&self) -> Result<Option<Cow<'_, str>>, Error>;

    /// Sets the value returned by [`Store::session`], the packets are not changed.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error>;

    /// Returns `true` if a PUBLISH with QoS 2 was received, and it was not released by a PUBREL.
    ///
    /// The identifiers are chosen by the Server, and are independent from the reserved ones.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error>;

    /// Stores the identifier of a PUBLISH with QoS 2 received.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error>;

    /// Removes the identifier of a PUBLISH released by a PUBREL.
    ///
    /// It does nothing if it was not received.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error>;

    /// Removes the identifiers of all the PUBLISH received.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn clear_received(&mut self) -> Result<(), Error>;
}

/// Entry for a packet identifier in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// Reserved by the application, no packet was sent.
    Reserved,
    /// PUBLISH accepted while there was no connection, it was never sent.
    Queued(StoredPublish),
    /// PUBLISH sent and not acknowledged by a PUBACK or PUBREC.
    Publish(StoredPublish),
    /// PUBREL sent and not acknowledged by a PUBCOMP.
    ///
    /// The message is not needed after the PUBREC, since it must not be sent again
    /// [MQTT-4.3.3-1].
    PubRel,
    /// SUBSCRIBE sent and not acknowledged by a SUBACK.
    Subscribe,
    /// UNSUBSCRIBE sent and not acknowledged by an UNSUBACK.
    Unsubscribe,
}

impl Entry {
    /// Returns the state of the entry.
    #[must_use]
    pub fn state(&self) -> EntryState {
        match self {
            Entry::Reserved => EntryState::Reserved,
            Entry::Queued(_) => EntryState::Queued,
            Entry::Publish(publish) => match publish.qos {
                StoredQos::AtLeastOnce => EntryState::PubAck,
                StoredQos::ExactlyOnce => EntryState::PubRec,
            },
            Entry::PubRel => EntryState::PubComp,
            Entry::Subscribe => EntryState::SubAck,
            Entry::Unsubscribe => EntryState::UnsubAck,
        }
    }
}

/// What a packet identifier in use is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryState {
    /// The packet to be sent.
    Reserved,
    /// A connection, for a PUBLISH that was never sent.
    Queued,
    /// PUBACK, for a PUBLISH with QoS 1.
    PubAck,
    /// PUBREC, for a PUBLISH with QoS 2.
    PubRec,
    /// PUBCOMP, for a PUBREL.
    PubComp,
    /// SUBACK, for a SUBSCRIBE.
    SubAck,
    /// UNSUBACK, for an UNSUBSCRIBE.
    UnsubAck,
}

impl EntryState {
    /// Returns `true` for a PUBLISH or PUBREL, that must be sent on a new connection.
    #[must_use]
    pub fn is_unacked(self) -> bool {
        matches!(
            self,
            EntryState::Queued | EntryState::PubAck | EntryState::PubRec | EntryState::PubComp
        )
    }
}

/// QoS of a stored PUBLISH, one with QoS 0 is never acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredQos {
    /// At least once delivery.
    AtLeastOnce,
    /// Exactly once delivery.
    ExactlyOnce,
}

/// Owned PUBLISH packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPublish {
    /// Topic of the message.
    pub topic: String,
    /// Content of the message.
    pub payload: Vec<u8>,
    /// QoS of the message.
    pub qos: StoredQos,
    /// Whether the retain flag is set.
    pub retain: bool,
}

impl StoredPublish {
    /// Copies the packet, or returns [`None`] if it has QoS 0.
    #[must_use]
    pub fn new(publish: &PublishBuilder<'_>) -> Option<Self> {
        let qos = match publish.publish_qos().level() {
            Qos::AtMostOnce => return None,
            Qos::AtLeastOnce => StoredQos::AtLeastOnce,
            Qos::ExactlyOnce => StoredQos::ExactlyOnce,
        };

        Some(Self {
            topic: publish.topic().into(),
            payload: publish.payload().into(),
            qos,
            retain: publish.is_retain(),
        })
    }

    /// Returns the packet to send the PUBLISH.
    ///
    /// The DUP flag must be set only if it was already sent [MQTT-3.3.1-1], with the original packet
    /// identifier [MQTT-4.4.0-1].
    #[must_use]
    pub fn builder(&self, pkid: NonZero<u16>, dup: bool) -> PublishBuilder<'_> {
        let qos = match self.qos {
            StoredQos::AtLeastOnce => PublishQos::AtLeastOnce { pkid, dup },
            StoredQos::ExactlyOnce => PublishQos::ExactlyOnce { pkid, dup },
        };

        let publish = PublishBuilder::new(&self.topic, &self.payload).qos(qos);

        if self.retain {
            publish.retain()
        } else {
            publish
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn stored_publish_roundtrip() {
        let pkid = NonZero::new(3).unwrap();

        for (first, again) in [
            (
                PublishQos::AtLeastOnce { pkid, dup: false },
                PublishQos::AtLeastOnce { pkid, dup: true },
            ),
            (
                PublishQos::ExactlyOnce { pkid, dup: false },
                PublishQos::ExactlyOnce { pkid, dup: true },
            ),
        ] {
            let publish = PublishBuilder::new("a/b", b"payload").qos(first);

            for publish in [publish, publish.retain()] {
                let stored = StoredPublish::new(&publish).unwrap();

                assert_eq!(stored.builder(pkid, false), publish);
                assert_eq!(stored.builder(pkid, true), publish.qos(again));
            }
        }
    }

    #[test]
    fn qos0_is_not_stored() {
        assert_eq!(StoredPublish::new(&PublishBuilder::new("a/b", b"")), None);
    }
}
