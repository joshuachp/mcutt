//! Storage of the packets sent and waiting for an acknowledgement.
//!
//! A [`Store`] assigns the packet identifiers and keeps the packets until the Server acknowledges
//! them, so they can be sent again on a new connection. The clients don't have a default one, the
//! application chooses it:
//!
//! - `MemoryStore`: keeps the packets in memory, they are lost when the application exits.
//! - `SqliteStore`: also keeps the packets when the application restarts.
//! - `HeaplessStore`: has a fixed size and never allocates, for the embedded client.
//! - `FlashStore`, in the `mcutt-embedded` crate: keeps the packets on a NOR flash.
//!
//! The sync client uses a [`Store`], and the async ones a store of the `asynchronous` module. So the state of the client
//! is never locked while waiting for the I/O.
//!
//! It's the Session state of the Client: the PUBLISH and PUBREL packets sent, and the PUBLISH packets
//! with QoS 2 received, that are not completely acknowledged.
//!
//! # States
//!
//! A packet changes state only after the application _handled_ its acknowledgement: when it calls `recv` again
//! after the one that returned it. To connect again, or to take the store from the client, is the same. Until then
//! the message is in the store, so the application can first mark it as delivered.
//!
//! **A message is delivered at the PUBACK with QoS 1, and at the PUBREC with QoS 2.** The Server is then
//! responsible for it [MQTT-4.3.3-2]. The PUBCOMP only frees the identifier.
//!
//! These are the states of a PUBLISH sent, see [`EntryState`]:
//!
//! | State | Event | Next state | In the store | Sent |
//! | ----- | ----- | ---------- | ------------ | ---- |
//! | `Reserved` | `publish` accepts it | `PubAck` with QoS 1, `PubRec` with QoS 2 | The message | PUBLISH |
//! | `PubAck` | PUBACK received | `PubAck` | The message | |
//! | `PubAck` | **PUBACK handled** | Free | Nothing | |
//! | `PubRec` | PUBREC received | `PubRec` | The message | |
//! | `PubRec` | **PUBREC handled** | `PubComp` | Only the identifier | PUBREL |
//! | `PubComp` | PUBCOMP received | `PubComp` | Only the identifier | |
//! | `PubComp` | **PUBCOMP handled** | Free | Nothing | |
//! | `PubAck`, `PubRec` | Connected, the Server has the session | The same | The message | PUBLISH with DUP |
//! | `PubComp` | Connected, the Server has the session | The same | Only the identifier | PUBREL |
//! | `PubAck`, `PubRec`, `PubComp` | Connected, the session is lost or clean | Free | Nothing | |
//!
//! And these are the ones of a PUBLISH received with QoS 2, see [`Store::is_received`]:
//!
//! | State | Event | Next state | Sent |
//! | ----- | ----- | ---------- | ---- |
//! | Unknown | PUBLISH received, `recv` returns it | Unknown | |
//! | Unknown | **`ack` called by the application** | Received | PUBREC |
//! | Received | The same PUBLISH received, `recv` doesn't return it | Received | PUBREC |
//! | Received | PUBREL received | Unknown | PUBCOMP |
//! | Received | Connected, the session is lost or clean | Unknown | |
//!
//! ## Lost session
//!
//! The packets belong to a Session. The client discards them if it's a clean one, or if the Server doesn't have it
//! anymore: the `session_present` of the CONNACK is `false`. It logs how many messages were discarded.
//!
//! Then **the application must publish again** the messages without a PUBACK or PUBREC, as new ones. The others
//! were delivered, also if the PUBCOMP was not received. Some things to consider:
//!
//! - The identifiers of the messages discarded are free as soon as the client is connected. If the application
//!   uses them as the key of a map, and inserting a new message returns an old one, the old one was discarded.
//! - A message can be received twice, also with QoS 2: the Server could have it, but the acknowledgement was
//!   lost. "Exactly once" is guaranteed only while the session exists.
//! - Some brokers, like Mosquitto, send a message with QoS 2 to the subscribers only after the PUBREL. If they lose
//!   the session between the PUBREC and the PUBREL that message is lost. See [below](#waiting-for-the-pubcomp) to
//!   prefer a duplicate instead.
//! - A `publish` that is still waiting is not discarded, since it's not in the store. It continues in the new session,
//!   so the application must not publish that message again.
//! - After a restart, a message could be only in the store. Keep a copy of it, or read it with [`Store::unacked`] and
//!   [`Store::get`] before creating the client. An [`EntryRef::PubRel`] was already delivered.
//! - If the store fails while connecting, or the system loses power, only some of the packets could be discarded. The
//!   next connection can then have the session. After an [`ErrorKind::Store`](mcutt_core::bytes::ErrorKind::Store)
//!   while connecting, consider all of them lost.
//!
//! ## Waiting for the PUBCOMP
//!
//! An application that prefers a duplicate over a lost message can consider the ones with QoS 2 delivered at the
//! PUBCOMP, instead of the PUBREC. It must keep its own copy of the message until then, also after a restart, since
//! only the identifier is in the store after the PUBREC. If the session is lost, it also publishes again the messages
//! with a PUBREC but without a PUBCOMP.
//!
//! The message is received twice if the broker had already sent it to the subscribers: when only the PUBCOMP was lost,
//! or always with the brokers that don't wait for the PUBREL.
//!
//! ## Async stores
//!
//! With them the state changes immediately, and the store is updated after it. What is in the column _Sent_ waits until
//! it's stored. If the client is dropped before a packet is updated or removed, it's only sent again.
//!
//! # Feature flags
//!
//! - `alloc`: Enables `MemoryStore`, and the owned `Entry`. It needs an allocator.
//! - `heapless`: Enables `HeaplessStore`, that has a fixed size and doesn't need an allocator.
//! - `sqlite`: Enables `SqliteStore`, that uses an SQLite database. It needs the standard library, and
//!   links the SQLite of the system by default, version 3.45.3 or later.
//! - `vendored`: Compiles the native libraries from source, instead of using the ones of the system. It
//!   needs a C compiler.
//! - `bindgen`: Generates the bindings of the native libraries while building. It needs `libclang`.
//! - `tracing`: Logs with [tracing](https://docs.rs/tracing) in `SqliteStore`.
//! - `log`: Logs with [log](https://docs.rs/log) in `SqliteStore`, if `tracing` is not enabled.
//! - `defmt`: Implements the `Format` of [defmt](https://docs.rs/defmt) for the types.
//!
//! The `vendored` and `bindgen` features are for the dependencies enabled by the other features. They
//! do nothing by themselves.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(test), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(any(feature = "conformance", feature = "sqlite"))]
extern crate std;

#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
use core::num::NonZero;

use mcutt_core::bytes::Error;
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};

#[cfg(any(feature = "alloc", feature = "heapless"))]
pub mod asynchronous;
#[cfg(any(test, feature = "conformance"))]
#[doc(hidden)]
pub mod conformance;
#[cfg(feature = "heapless")]
mod heapless;
#[cfg(feature = "alloc")]
mod memory;
#[cfg(feature = "heapless")]
mod pkid;
#[cfg(feature = "alloc")]
mod pkid_set;
#[cfg(feature = "sqlite")]
mod sqlite;
pub mod table;

#[cfg(feature = "heapless")]
pub use self::heapless::HeaplessStore;
#[cfg(feature = "alloc")]
pub use self::memory::MemoryStore;
#[cfg(feature = "sqlite")]
pub use self::sqlite::{SqliteError, SqliteRecords, SqliteStore};

/// Stores the packets sent until they are acknowledged.
///
/// The clients update it, the application only has to provide one. A PUBLISH is stored only when it's
/// sent, so there are never more than the ones in flight.
///
/// The sync client uses it directly. The methods are called while the connection is locked, so they should not block
/// for long: in the meantime the other operations of the client wait.
///
/// The async clients use the stores of the `asynchronous` module instead, that have a part for the I/O. A store that
/// is always in memory can implement both, like `MemoryStore` and `HeaplessStore`.
///
/// The message of a PUBLISH is only read to send it again on a new connection, see [`Store::get`].
pub trait Store {
    /// Reserves an unused packet identifier, as [`EntryRef::Reserved`].
    ///
    /// The identifier is in use until it's [removed](Store::remove) [MQTT-2.3.1-2].
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::OutOfRange`](mcutt_core::bytes::ErrorKind::OutOfRange) if all the identifiers
    /// are in use, or if the store failed.
    fn reserve(&mut self) -> Result<NonZero<u16>, Error>;

    /// Returns the state of a packet identifier, or [`None`] if it's not in use.
    ///
    /// It's the state of the entry passed by [`Store::get`], without reading the packet.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error>;

    /// Calls the closure with the entry of a packet identifier, or [`None`] if it's not in use.
    ///
    /// It returns the value of the closure. The entry is borrowed, so the store doesn't have to copy
    /// it.
    ///
    /// If it fails while the packets are sent again, the connection is closed. The packets must be sent
    /// in order [MQTT-4.6.0-1], so it's the same for the next ones until the entry can be read, or it's
    /// discarded by a clean session or since the Server [lost it](crate#lost-session).
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn get<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<EntryRef<'_>>) -> R;

    /// Replaces the entry of a packet identifier in use, moving it last in the order of
    /// [`Store::unacked`].
    ///
    /// # Errors
    ///
    /// If the packet identifier is not in use, or the store failed. Also with
    /// [`ErrorKind::PacketTooBig`](mcutt_core::bytes::ErrorKind::PacketTooBig) if the store has no space
    /// for the message. The entry is not changed.
    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error>;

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
    /// It's called exactly once for each entry, in any order.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn retain<F>(&mut self, f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool;

    /// Calls the closure with the identifiers of the PUBLISH and PUBREL packets not acknowledged, in
    /// the order they were sent.
    ///
    /// It's the order to send them on a new connection [MQTT-4.6.0-1].
    ///
    /// # Errors
    ///
    /// If the store or the closure failed, it stops at the first error.
    fn unacked<F>(&self, f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>;

    /// Calls the closure with the client id of the Session the packets belong to [MQTT-3.1.3-2].
    ///
    /// It's [`None`] if the Session must not be resumed, for example after a clean session
    /// [MQTT-3.1.2-6]. The Server must also have it, or the packets are [discarded](crate#lost-session).
    ///
    /// It returns the value of the closure.
    ///
    /// # Errors
    ///
    /// If the store failed.
    fn session<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&str>) -> R;

    /// Sets the value passed by [`Store::session`], the packets are not changed.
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
    /// If the store failed, or it has no space for it. The PUBLISH is then not acknowledged.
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

    /// Returns the slots of the [`Index`](asynchronous::Index) of an async store, whose packets are written later
    /// by the clients.
    ///
    /// With [`None`] the store never has to wait, so the clients don't use its records. A store that wraps
    /// another one must call the method of the other one, also for [`Store::slots_mut`].
    fn slots(&self) -> Option<&dyn table::Slots> {
        None
    }

    /// Like [`Store::slots`].
    fn slots_mut(&mut self) -> Option<&mut dyn table::Slots> {
        None
    }
}

/// To use a store without moving it, for example from a `static`.
impl<S> Store for &mut S
where
    S: Store,
{
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        (**self).reserve()
    }

    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
        (**self).state(pkid)
    }

    fn get<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<EntryRef<'_>>) -> R,
    {
        (**self).get(pkid, f)
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
        (**self).set(pkid, entry)
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        (**self).remove(pkid)
    }

    fn retain<F>(&mut self, f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool,
    {
        (**self).retain(f)
    }

    fn unacked<F>(&self, f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        (**self).unacked(f)
    }

    fn session<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&str>) -> R,
    {
        (**self).session(f)
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        (**self).set_session(client_id)
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        (**self).is_received(pkid)
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        (**self).insert_received(pkid)
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        (**self).remove_received(pkid)
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        (**self).clear_received()
    }

    fn slots(&self) -> Option<&dyn table::Slots> {
        (**self).slots()
    }

    fn slots_mut(&mut self) -> Option<&mut dyn table::Slots> {
        (**self).slots_mut()
    }
}

/// Entry for a packet identifier in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EntryRef<'a> {
    /// Reserved by the application, no packet was sent.
    Reserved,
    /// PUBLISH sent and not acknowledged by a PUBACK or PUBREC.
    Publish(PublishRef<'a>),
    /// PUBREL sent and not acknowledged by a PUBCOMP.
    ///
    /// The message was delivered with the PUBREC. It's not needed anymore, since it must not be sent again
    /// [MQTT-4.3.3-1].
    PubRel,
    /// SUBSCRIBE sent and not acknowledged by a SUBACK.
    Subscribe,
    /// UNSUBSCRIBE sent and not acknowledged by an UNSUBACK.
    Unsubscribe,
}

impl EntryRef<'_> {
    /// Returns the length of the topic and of the payload, it's 0 if it's not a PUBLISH.
    #[must_use]
    pub fn message_len(&self) -> usize {
        match self {
            EntryRef::Publish(publish) => publish.message_len(),
            _ => 0,
        }
    }

    /// Returns the entry for a state, or [`None`] for a PUBLISH since it also has the message.
    #[must_use]
    pub fn without_message(state: EntryState) -> Option<Self> {
        match state {
            EntryState::Reserved => Some(EntryRef::Reserved),
            EntryState::PubAck | EntryState::PubRec => None,
            EntryState::PubComp => Some(EntryRef::PubRel),
            EntryState::SubAck => Some(EntryRef::Subscribe),
            EntryState::UnsubAck => Some(EntryRef::Unsubscribe),
        }
    }

    /// Returns the state of the entry.
    #[must_use]
    pub fn state(&self) -> EntryState {
        match self {
            EntryRef::Reserved => EntryState::Reserved,
            EntryRef::Publish(publish) => publish.qos.sent(),
            EntryRef::PubRel => EntryState::PubComp,
            EntryRef::Subscribe => EntryState::SubAck,
            EntryRef::Unsubscribe => EntryState::UnsubAck,
        }
    }
}

/// Owned [`EntryRef`].
#[cfg(feature = "alloc")]
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Entry {
    /// See [`EntryRef::Reserved`].
    Reserved,
    /// See [`EntryRef::Publish`].
    Publish(StoredPublish),
    /// See [`EntryRef::PubRel`].
    PubRel,
    /// See [`EntryRef::Subscribe`].
    Subscribe,
    /// See [`EntryRef::Unsubscribe`].
    Unsubscribe,
}

#[cfg(feature = "alloc")]
impl Entry {
    /// Returns the borrowed entry.
    #[must_use]
    pub fn as_entry_ref(&self) -> EntryRef<'_> {
        match self {
            Entry::Reserved => EntryRef::Reserved,
            Entry::Publish(publish) => EntryRef::Publish(publish.as_publish_ref()),
            Entry::PubRel => EntryRef::PubRel,
            Entry::Subscribe => EntryRef::Subscribe,
            Entry::Unsubscribe => EntryRef::Unsubscribe,
        }
    }

    /// Returns the state of the entry.
    #[must_use]
    pub fn state(&self) -> EntryState {
        self.as_entry_ref().state()
    }
}

#[cfg(feature = "alloc")]
impl From<EntryRef<'_>> for Entry {
    fn from(entry: EntryRef<'_>) -> Self {
        match entry {
            EntryRef::Reserved => Entry::Reserved,
            EntryRef::Publish(publish) => Entry::Publish(publish.into()),
            EntryRef::PubRel => Entry::PubRel,
            EntryRef::Subscribe => Entry::Subscribe,
            EntryRef::Unsubscribe => Entry::Unsubscribe,
        }
    }
}

/// What a packet identifier in use is waiting for.
///
/// See the [states](crate#states) for when it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum EntryState {
    /// The packet to be sent.
    Reserved,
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
            EntryState::PubAck | EntryState::PubRec | EntryState::PubComp
        )
    }
}

/// QoS of a stored PUBLISH, one with QoS 0 is never acknowledged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum StoredQos {
    /// At least once delivery.
    AtLeastOnce,
    /// Exactly once delivery.
    ExactlyOnce,
}

impl StoredQos {
    /// Returns what a PUBLISH that was sent is waiting for.
    fn sent(self) -> EntryState {
        match self {
            StoredQos::AtLeastOnce => EntryState::PubAck,
            StoredQos::ExactlyOnce => EntryState::PubRec,
        }
    }
}

/// PUBLISH packet to store, without the packet identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishRef<'a> {
    /// Topic of the message.
    pub topic: &'a str,
    /// Content of the message.
    pub payload: &'a [u8],
    /// QoS of the message.
    pub qos: StoredQos,
    /// Whether the retain flag is set.
    pub retain: bool,
}

/// Only the length of the payload is logged.
#[cfg(feature = "defmt")]
impl defmt::Format for PublishRef<'_> {
    fn format(&self, f: defmt::Formatter<'_>) {
        defmt::write!(
            f,
            "PublishRef topic({=str}) {} retain({=bool}) payload({=usize} bytes)",
            self.topic,
            self.qos,
            self.retain,
            self.payload.len()
        );
    }
}

impl<'a> PublishRef<'a> {
    /// Returns the length of the topic and of the payload.
    #[must_use]
    pub fn message_len(&self) -> usize {
        self.topic.len() + self.payload.len()
    }

    /// Returns the packet to store, or [`None`] if it has QoS 0.
    #[must_use]
    pub fn new(publish: &PublishBuilder<'a>) -> Option<Self> {
        let qos = match publish.publish_qos().level() {
            Qos::AtMostOnce => return None,
            Qos::AtLeastOnce => StoredQos::AtLeastOnce,
            Qos::ExactlyOnce => StoredQos::ExactlyOnce,
        };

        Some(Self {
            topic: publish.topic(),
            payload: publish.payload(),
            qos,
            retain: publish.is_retain(),
        })
    }

    /// Returns the packet to send the PUBLISH.
    ///
    /// The DUP flag must be set only if it was already sent [MQTT-3.3.1-1], with the original packet
    /// identifier [MQTT-4.4.0-1].
    #[must_use]
    pub fn builder(&self, pkid: NonZero<u16>, dup: bool) -> PublishBuilder<'a> {
        let qos = match self.qos {
            StoredQos::AtLeastOnce => PublishQos::AtLeastOnce { pkid, dup },
            StoredQos::ExactlyOnce => PublishQos::ExactlyOnce { pkid, dup },
        };

        let publish = PublishBuilder::new(self.topic, self.payload).qos(qos);

        if self.retain {
            publish.retain()
        } else {
            publish
        }
    }
}

/// Owned [`PublishRef`].
#[cfg(feature = "alloc")]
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

/// Logged like a [`PublishRef`].
#[cfg(all(feature = "alloc", feature = "defmt"))]
impl defmt::Format for StoredPublish {
    fn format(&self, f: defmt::Formatter<'_>) {
        self.as_publish_ref().format(f);
    }
}

#[cfg(feature = "alloc")]
impl StoredPublish {
    /// Returns the borrowed packet.
    #[must_use]
    pub fn as_publish_ref(&self) -> PublishRef<'_> {
        PublishRef {
            topic: &self.topic,
            payload: &self.payload,
            qos: self.qos,
            retain: self.retain,
        }
    }
}

#[cfg(feature = "alloc")]
impl From<PublishRef<'_>> for StoredPublish {
    fn from(publish: PublishRef<'_>) -> Self {
        let PublishRef {
            topic,
            payload,
            qos,
            retain,
        } = publish;

        Self {
            topic: topic.into(),
            payload: payload.into(),
            qos,
            retain,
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
                let stored = PublishRef::new(&publish).unwrap();

                assert_eq!(stored.builder(pkid, false), publish);
                assert_eq!(stored.builder(pkid, true), publish.qos(again));
            }
        }
    }

    #[test]
    fn qos0_is_not_stored() {
        assert_eq!(PublishRef::new(&PublishBuilder::new("a/b", b"")), None);
    }
}
