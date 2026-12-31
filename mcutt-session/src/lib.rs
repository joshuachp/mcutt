//! State of an MQTT connection, shared by the mcutt clients.
//!
//! Nothing in this crate opens a socket or waits for it. The clients read and write the socket, and
//! use these types to split the bytes in packets, assign the packet identifiers and respond to the
//! Server.
//!
//! # Feature flags
//!
//! - `alloc`: Enables the types that need an allocator, like the URL of the broker.
//! - `std`: Enables `Backoff::new`, with a random number generator seeded by the operating system.
//! - `heapless`: Keeps the packets to send again in a queue with a fixed size.
//! - `rustls`: Enables the state of the TLS sessions.
//! - `tracing`: Logs with [tracing](https://docs.rs/tracing), that needs an allocator.
//! - `log`: Logs with [log](https://docs.rs/log).
//! - `defmt`: Logs with [defmt](https://docs.rs/defmt), and implements its `Format` for the types.
//!
//! Only one crate is used to log, the first enabled of `tracing`, `log` and `defmt`.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(test), no_std)]

#[cfg(feature = "alloc")]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

use core::num::NonZero;

use mcutt_core::bip_buffer::Grant;
use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_core::logging::warn;
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_packets::v3::publish::{PublishAck, Response};
use mcutt_store::{EntryRef, EntryState, PublishRef, Store};

mod backoff;
#[cfg(feature = "alloc")]
mod broker_url;
mod builder_state;
pub mod client;
pub mod frame;
mod incoming;
mod liveness;
mod options;
mod percentage;
mod queue;
pub mod records;
#[cfg(feature = "alloc")]
mod settings;
mod state;
#[cfg(feature = "rustls")]
pub mod tls;
pub mod traits;
#[cfg(feature = "alloc")]
mod transport;

use self::frame::SkippedPublish;
use self::incoming::PendingAck;

pub use self::backoff::Backoff;
#[cfg(feature = "alloc")]
pub use self::broker_url::BrokerUrl;
pub use self::builder_state::NeedsStore;
pub use self::liveness::Liveness;
pub use self::options::{MAX_PACKET_SIZE, Options, SendBuffer, packet_len};
pub use self::percentage::Percentage;
pub use self::queue::PkidQueue;
#[cfg(feature = "alloc")]
pub use self::settings::ConnectSettings;
pub use self::state::{State, Status, closed_error};
#[cfg(feature = "alloc")]
pub use self::transport::{NeedsTls, TlsChosen, Transport};
pub use rand;

/// Maximum bytes for a single write on Windows, it's the default size of the send buffer.
const WINDOWS_MAX_WRITE: usize = 64 * 1024;

/// Returns the first bytes of the buffer, to pass to a single write of a non blocking socket.
///
/// On Windows a non blocking write accepts all the bytes, whatever the size, if the send buffer is
/// not already full. A big packet would be copied in the memory of the system even if the Server is
/// not reading, so the write never waits and a slow Server can't be told from a dead one. With
/// smaller writes the socket is full after the size of the send buffer.
///
/// On the other platforms it's the whole buffer, since only the bytes that fit are written.
#[must_use]
pub fn write_chunk(buf: &[u8]) -> &[u8] {
    if cfg!(windows) {
        &buf[..buf.len().min(WINDOWS_MAX_WRITE)]
    } else {
        buf
    }
}

/// What to do with a received packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use]
pub struct Handled {
    /// Whether the packet must be returned to the application.
    pub deliver: bool,
    /// Response to send to the Server.
    pub response: Option<Response>,
    /// Whether a PUBLISH sent is not in flight anymore, see [`Session::needs_slot`].
    pub freed: bool,
}

impl Handled {
    /// The packet is returned to the application.
    const DELIVER: Self = Self {
        deliver: true,
        response: None,
        freed: false,
    };
    /// The packet is returned to the application, and a PUBLISH is not in flight anymore.
    const FREED: Self = Self {
        freed: true,
        ..Self::DELIVER
    };
    /// The packet is ignored.
    const SKIP: Self = Self {
        deliver: false,
        response: None,
        freed: false,
    };

    /// Sets the response to send.
    fn respond(self, response: Response) -> Self {
        Self {
            response: Some(response),
            ..self
        }
    }
}

/// Packet stored to send on a new connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use]
pub enum Resend<'a> {
    /// PUBLISH, with the DUP flag.
    Publish(PublishBuilder<'a>),
    /// PUBREL for a PUBLISH with QoS 2.
    PubRel(Response),
}

/// Result of [`Session::commit_resend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Resent {
    /// The packet was added to the send buffer, there could be others.
    Added,
    /// There is no space for the next packet.
    NoSpace,
    /// There are no other packets to send again.
    Finished,
}

/// [`Session`] without a limit for the packets to send again, see [`PkidQueue`].
#[cfg(feature = "alloc")]
pub type AllocSession<T> = Session<T, alloc::collections::VecDeque<NonZero<u16>>>;

/// Result of [`Session::start_recv`], for the last acknowledgement that the application handled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use]
pub struct Released {
    /// Whether its packet identifier can be reserved again.
    pub pkid: bool,
    /// PUBREL to send to the Server, for a PUBREC.
    pub response: Option<Response>,
}

/// PUBLISH packets of the previous connections, after [`Session::connected`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Resumed {
    /// The ones removed from the store without an acknowledgement, the application has to send them again.
    ///
    /// The PUBREL packets are not counted, since the Server already has the message.
    pub discarded: usize,
    /// The ones still in flight, also with a PUBREL.
    pub in_flight: usize,
}

/// Returns the client id of the Session to store, a clean one is never resumed.
#[must_use]
pub fn session_id<'a>(connect: &ConnectBuilder<'a>) -> Option<&'a str> {
    (!connect.is_clean_session()).then(|| connect.client_id())
}

/// Packets exchanged with the Server and not completely acknowledged.
///
/// The type parameters are the store, and the [`PkidQueue`] of the packets to send again.
#[derive(Debug)]
pub struct Session<T, Q> {
    pending_ack: PendingAck,
    store: T,
    /// Packets stored that still have to be sent on this connection.
    resend: Q,
    /// Identifier of the last acknowledgement delivered, the state of its packet is not updated yet.
    ///
    /// The application must know which packet was acknowledged before it's removed from the store, or the
    /// identifier is reused for another one.
    acked: Option<NonZero<u16>>,
}

impl<T, Q> Session<T, Q>
where
    T: Store,
    Q: PkidQueue,
{
    /// Creates the state of a new connection, with the packets sent on the previous ones.
    #[must_use]
    pub fn new(store: T) -> Self {
        Self {
            pending_ack: PendingAck::default(),
            store,
            resend: Q::default(),
            acked: None,
        }
    }

    /// Returns the store with the packets not acknowledged.
    #[must_use]
    pub fn into_store(mut self) -> T {
        if let Err(err) = self.release_acked() {
            // It will only be sent again
            warn!("couldn't update an acknowledged packet: {}", err);
        }

        self.store
    }

    /// Checks that the CONNECT can be sent with the packets stored.
    ///
    /// The state belongs to the Session of a client id [MQTT-3.1.3-2]. With another one, the
    /// application has to discard it by connecting with a clean session.
    ///
    /// # Errors
    ///
    /// If the packets are of another client id, or the store failed.
    pub fn check_session(&self, connect: &ConnectBuilder<'_>) -> Result<(), Error> {
        if connect.is_clean_session() {
            return Ok(());
        }

        let is_valid = self
            .store
            .session(|client_id| client_id.is_none_or(|id| id == connect.client_id()))?;

        if !is_valid {
            return Err(Error::new(
                ErrorKind::Invalid,
                "the store has the session of another client id",
            ));
        }

        Ok(())
    }

    /// Forgets the state of the previous connection, before sending a new CONNECT.
    ///
    /// The Server sends again a PUBLISH that was not acknowledged. The application handled the last
    /// acknowledgement delivered, so its PUBLISH is not sent again.
    ///
    /// # Errors
    ///
    /// If the store failed.
    pub fn reset(&mut self) -> Result<(), Error> {
        self.pending_ack.clear();
        self.resend.clear();

        // The PUBREL is sent on the new connection, if the session is resumed
        let _ = self.release_acked()?;

        Ok(())
    }

    /// Returns how many PUBLISH are in flight.
    ///
    /// # Errors
    ///
    /// If the store failed.
    pub fn in_flight(&self) -> Result<usize, Error> {
        let mut in_flight = 0;
        self.store.unacked(|_| {
            in_flight += 1;

            Ok(())
        })?;

        Ok(in_flight)
    }

    /// Returns whether the previous Session continues, see [`Session::connected`].
    ///
    /// # Errors
    ///
    /// If the Server resumed a clean session or the store failed.
    fn resumes(&self, connect: &ConnectBuilder<'_>, connack: &ConnAck) -> Result<bool, Error> {
        // MUST be 0 for a clean session [MQTT-3.2.2-1]
        if connect.is_clean_session() && connack.session_present() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "session present with a clean session",
            ));
        }

        let client_id = session_id(connect);

        // The packets belong to the Session, that ended if the Server discarded its state (4.1). In v3.1.1
        // it's implicit in [MQTT-4.4.0-1], while v5 requires to discard them [MQTT-3.2.2-5].
        Ok(connack.session_present()
            && client_id.is_some()
            && self.store.session(|stored| stored == client_id)?)
    }

    /// Updates the state after the Server accepted the CONNECT.
    ///
    /// The previous Session is resumed only if the Server still has it, without a clean session, and if it
    /// was not a clean session itself [MQTT-3.1.2-6]. The packets not acknowledged must then be sent again
    /// with [`Session::commit_resend`], before any other one [MQTT-4.4.0-1].
    ///
    /// Otherwise they are discarded, and the application sends again the messages without a PUBACK or
    /// PUBREC. With the PUBREC the Server accepted the ownership of the message, so the PUBREL is not needed.
    ///
    /// The SUBSCRIBE and UNSUBSCRIBE packets are never sent again. The identifiers reserved by the
    /// application are always kept.
    ///
    /// # Errors
    ///
    /// If the Server resumed a clean session or the store failed, the Network Connection must be
    /// closed.
    pub fn connected(
        &mut self,
        connect: &ConnectBuilder<'_>,
        connack: &ConnAck,
    ) -> Result<Resumed, Error> {
        let client_id = session_id(connect);
        let resume = self.resumes(connect, connack)?;

        if !resume {
            // First, so the packets are never resumed if one of the next operations fails
            self.store.set_session(None)?;
        }

        // Packets not acknowledged, for each step
        let (mut released, mut sent) = (0, 0);
        self.store.retain(|state| {
            let count = match state {
                EntryState::Reserved => return true,
                EntryState::SubAck | EntryState::UnsubAck => return false,
                EntryState::PubComp => &mut released,
                EntryState::PubAck | EntryState::PubRec => &mut sent,
            };
            *count += 1;

            resume
        })?;
        self.resend.clear();

        if !resume {
            // A PUBLISH with the same identifier is a new message
            self.store.clear_received()?;
            self.store.set_session(client_id)?;

            return Ok(Resumed {
                discarded: sent,
                in_flight: 0,
            });
        }

        // The PUBREL are sent first. The ones for the PUBREC received on this connection are only for
        // the PUBLISH sent after them, so they are all in the order of the PUBREC [MQTT-4.6.0-4]
        self.push_resend(released, |state| state == EntryState::PubComp)?;
        self.push_resend(sent, |state| {
            matches!(state, EntryState::PubAck | EntryState::PubRec)
        })?;

        Ok(Resumed {
            discarded: 0,
            in_flight: released + sent,
        })
    }

    /// Adds the packets in one of the states to the ones to send again, in their order.
    ///
    /// The store is not read if there are none.
    fn push_resend(
        &mut self,
        count: usize,
        filter: impl Fn(EntryState) -> bool,
    ) -> Result<(), Error> {
        if count == 0 {
            return Ok(());
        }

        let Self { store, resend, .. } = self;
        store.unacked(|pkid| match store.state(pkid)? {
            Some(state) if filter(state) => resend.push_back(pkid),
            _ => Ok(()),
        })
    }

    /// Reserves a packet identifier for a PUBLISH.
    ///
    /// # Errors
    ///
    /// If all the identifiers are in use, or the store failed.
    pub fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        self.store.reserve()
    }

    /// Releases a packet identifier that was reserved, but not used.
    ///
    /// # Errors
    ///
    /// If it's not reserved or the PUBLISH was already sent, or the store failed.
    pub fn release(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if self.store.state(pkid)? != Some(EntryState::Reserved) {
            return Err(Error::new(
                ErrorKind::Invalid,
                "packet identifier is not reserved",
            ));
        }

        self.store.remove(pkid)
    }

    /// Returns `true` if the PUBLISH will be a new one in flight.
    ///
    /// It's `false` for QoS 0, and for a PUBLISH not acknowledged that is sent again with the DUP
    /// flag. The caller limits how many are in flight: a slot is taken by [`Session::commit_publish`], and
    /// it's free after [`Handled::freed`].
    ///
    /// # Errors
    ///
    /// If the packet identifier can't be used, or the store failed.
    pub fn needs_slot(&self, publish: &PublishBuilder<'_>) -> Result<bool, Error> {
        let (pkid, dup, sent) = match publish.publish_qos() {
            PublishQos::AtMostOnce => return Ok(false),
            PublishQos::AtLeastOnce { pkid, dup } => (pkid, dup, EntryState::PubAck),
            PublishQos::ExactlyOnce { pkid, dup } => (pkid, dup, EntryState::PubRec),
        };

        match self.store.state(pkid)? {
            // Also with the DUP flag, since it was never sent
            Some(EntryState::Reserved) => Ok(true),
            Some(state) if dup && state == sent && self.acked != Some(pkid) => Ok(false),
            _ => Err(Error::new(
                ErrorKind::Invalid,
                "packet identifier is not reserved for the PUBLISH",
            )),
        }
    }

    /// Stores a PUBLISH and adds it to the send buffer.
    ///
    /// The grant must contain the packet encoded. It's committed only after the packet is stored, so one is
    /// never sent without being stored, and nothing is stored if it can't be sent.
    ///
    /// The packet identifier must be reserved with [`Session::reserve`]. A PUBLISH already sent and
    /// not acknowledged can be sent again with the DUP flag, the packet stored is not changed.
    ///
    /// Returns whether the slot was taken, see [`Session::needs_slot`].
    ///
    /// # Errors
    ///
    /// If the packet identifier can't be used, or the store failed. Then nothing is sent.
    pub fn commit_publish(
        &mut self,
        publish: &PublishBuilder<'_>,
        grant: Grant<'_>,
    ) -> Result<bool, Error> {
        let needs_slot = self.needs_slot(publish)?;

        // Otherwise it's not stored, or it already is
        if needs_slot && let (Some(pkid), Some(stored)) = (publish.pkid(), PublishRef::new(publish))
        {
            self.store.set(pkid, EntryRef::Publish(stored))?;
        }

        grant.commit();

        Ok(needs_slot)
    }

    /// Adds a SUBSCRIBE to the send buffer, with a new packet identifier in use until the SUBACK.
    ///
    /// The closure encodes the packet in the grant that it returns.
    ///
    /// # Errors
    ///
    /// If all the identifiers are in use, or the store or the closure failed. Then nothing is sent.
    pub fn commit_subscribe<'g, F>(&mut self, encode: F) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<Grant<'g>, Error>,
    {
        self.commit(EntryRef::Subscribe, encode)
    }

    /// Adds an UNSUBSCRIBE to the send buffer, like [`Session::commit_subscribe`].
    ///
    /// # Errors
    ///
    /// Like [`Session::commit_subscribe`].
    pub fn commit_unsubscribe<'g, F>(&mut self, encode: F) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<Grant<'g>, Error>,
    {
        self.commit(EntryRef::Unsubscribe, encode)
    }

    fn commit<'g, F>(&mut self, entry: EntryRef<'_>, encode: F) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<Grant<'g>, Error>,
    {
        let pkid = self.store.reserve()?;

        let res = encode(pkid).and_then(|grant| {
            self.store.set(pkid, entry)?;

            Ok(grant)
        });

        match res {
            Ok(grant) => {
                grant.commit();

                Ok(pkid)
            }
            Err(err) => {
                self.store.remove(pkid)?;

                Err(err)
            }
        }
    }

    /// Adds the acknowledgement of the application for the last PUBLISH received to the send buffer.
    ///
    /// The grant must contain the packet encoded.
    ///
    /// # Errors
    ///
    /// If it's for another packet, it was already sent, or the store failed. Then nothing is sent, and the
    /// PUBLISH still has to be acknowledged.
    pub fn commit_ack(&mut self, ack: PublishAck, grant: Grant<'_>) -> Result<(), Error> {
        self.accept_ack(ack)?;
        grant.commit();

        Ok(())
    }

    /// Acknowledges the last PUBLISH received, without sending the packet.
    ///
    /// # Errors
    ///
    /// Like [`Session::commit_ack`].
    fn accept_ack(&mut self, ack: PublishAck) -> Result<(), Error> {
        self.pending_ack.ensure_matches(ack)?;

        // Not when it's received: if the connection is closed before the application acknowledges it,
        // the PUBLISH sent again by the Server must be delivered
        if ack.qos() == Qos::ExactlyOnce {
            self.store.insert_received(ack.pkid())?;
        }

        self.pending_ack.clear();

        Ok(())
    }

    /// Adds the next packet to send again to the send buffer.
    ///
    /// The closure encodes the packet in the grant that it returns, or returns [`None`] if there is no
    /// space. Then the packet is the next one also for the following call.
    ///
    /// # Errors
    ///
    /// If the store or the closure failed, the Network Connection must be closed.
    pub fn commit_resend<'g, F>(&mut self, encode: F) -> Result<Resent, Error>
    where
        F: FnOnce(Resend<'_>) -> Result<Option<Grant<'g>>, Error>,
    {
        // Called only once, for the first packet that was not acknowledged
        let mut encode = Some(encode);

        while let Some(pkid) = self.resend.front() {
            let grant = self.store.get(pkid, |entry| {
                let packet = match entry {
                    Some(EntryRef::Publish(publish)) => {
                        Resend::Publish(publish.builder(pkid, true))
                    }
                    Some(EntryRef::PubRel) => Resend::PubRel(Response::PubRel(pkid)),
                    // Acknowledged in the meantime
                    _ => return None,
                };

                encode.take().map(|encode| encode(packet))
            })?;

            match grant.transpose()? {
                Some(Some(grant)) => {
                    grant.commit();
                    self.resend.pop_front();

                    return Ok(Resent::Added);
                }
                Some(None) => return Ok(Resent::NoSpace),
                None => {
                    self.resend.pop_front();
                }
            }
        }

        Ok(Resent::Finished)
    }

    /// Prepares to receive another packet, the application is done with the last one.
    ///
    /// If it was an acknowledgement, the state of its packet is updated only now. After a PUBREC the message
    /// is removed from the store and the PUBREL must be sent [MQTT-4.3.3-1], after the other ones the packet
    /// identifier can be reused [MQTT-2.3.1-3].
    ///
    /// # Errors
    ///
    /// If the last PUBLISH was not acknowledged, or the store failed.
    pub fn start_recv(&mut self) -> Result<Released, Error> {
        self.pending_ack.ensure_acked()?;

        self.release_acked()
    }

    /// Updates the state of the packet of the last acknowledgement delivered.
    fn release_acked(&mut self) -> Result<Released, Error> {
        let Some(pkid) = self.acked else {
            return Ok(Released::default());
        };

        let response = if self.store.state(pkid)? == Some(EntryState::PubRec) {
            self.store.set(pkid, EntryRef::PubRel)?;

            Some(Response::PubRel(pkid))
        } else {
            self.store.remove(pkid)?;

            None
        };
        self.acked = None;

        Ok(Released {
            pkid: response.is_none(),
            response,
        })
    }

    /// Updates the state for a packet received after the CONNACK.
    ///
    /// The Network Connection must be closed if the response can't be sent.
    ///
    /// These packets are not delivered:
    ///
    /// - A duplicate PUBLISH with QoS 2, before the PUBREL [MQTT-4.3.3-2].
    /// - An acknowledgement that doesn't match a packet sent.
    ///
    /// There is no response for a PUBLISH that is delivered, since it's acknowledged by the
    /// application with [`Session::commit_ack`]. The one for a PUBREC is returned by the next
    /// [`Session::start_recv`], when the application has handled it.
    ///
    /// # Errors
    ///
    /// If the packet is a protocol violation or the store failed, the Network Connection must be
    /// closed.
    pub fn handle(&mut self, packet: &Packet<'_>) -> Result<Handled, Error> {
        match packet {
            Packet::Publish(publish) => {
                let Some(ack) = publish.ack() else {
                    return Ok(Handled::DELIVER);
                };

                // Until the PUBREL, the same PUBLISH MUST be acknowledged but not delivered again
                // [MQTT-4.3.3-2]
                if ack.qos() == Qos::ExactlyOnce && self.store.is_received(ack.pkid())? {
                    return Ok(Handled::SKIP.respond(Response::PubRec(ack.pkid())));
                }

                self.pending_ack.set(ack);

                Ok(Handled::DELIVER)
            }
            Packet::PubRec(pubrec) => self.pubrec(pubrec.pkid().read()),
            Packet::PubAck(puback) => self.acked(puback.pkid().read(), EntryState::PubAck),
            Packet::PubComp(pubcomp) => self.acked(pubcomp.pkid().read(), EntryState::PubComp),
            Packet::SubAck(suback) => self.acked(suback.pkid().read(), EntryState::SubAck),
            Packet::UnsubAck(unsuback) => self.acked(unsuback.pkid().read(), EntryState::UnsubAck),
            Packet::PubRel(pubrel) => {
                let pkid = pubrel.pkid().read();

                // The PUBLISH is released, a new one with the same identifier is a new message
                self.store.remove_received(pkid)?;

                // Respond to the PUBREL with a PUBCOMP [MQTT-4.3.3-2]
                Ok(Handled::DELIVER.respond(Response::PubComp(pkid)))
            }
            // Only the first packet from the Server is a CONNACK [MQTT-3.2.0-1]
            Packet::ConnAck(_) => Err(Error::new(ErrorKind::Invalid, "CONNACK already received")),
            Packet::PingResp(_) => Ok(Handled::DELIVER),
        }
    }

    /// Updates the state for a PUBLISH that was too big to be received, returning the response.
    ///
    /// It's acknowledged, or the Server would send it again on every connection.
    ///
    /// # Errors
    ///
    /// If the store failed, the Network Connection must be closed.
    pub fn skip(&mut self, publish: &SkippedPublish) -> Result<Option<Response>, Error> {
        let SkippedPublish { size, ack } = *publish;

        warn!(
            "skipping a PUBLISH of {} bytes that is too big, the message is lost: {:?}",
            size, ack
        );

        match ack {
            None => Ok(None),
            Some(PublishAck::PubAck(pkid)) => Ok(Some(Response::PubAck(pkid))),
            Some(PublishAck::PubRec(pkid)) => {
                self.store.insert_received(pkid)?;

                Ok(Some(Response::PubRec(pkid)))
            }
        }
    }

    /// Handles the last acknowledgement of a packet.
    fn acked(&mut self, pkid: NonZero<u16>, expected: EntryState) -> Result<Handled, Error> {
        let state = self.store.state(pkid)?;

        if state != Some(expected) {
            warn!(
                "ignoring acknowledgement for packet {} not in flight: expected {:?}, state {:?}",
                pkid, expected, state
            );

            return Ok(Handled::SKIP);
        }

        self.acked = Some(pkid);

        match expected {
            EntryState::PubAck | EntryState::PubComp => Ok(Handled::FREED),
            _ => Ok(Handled::DELIVER),
        }
    }

    /// Handles a PUBREC, the packet identifier stays in use until the PUBCOMP.
    fn pubrec(&mut self, pkid: NonZero<u16>) -> Result<Handled, Error> {
        match self.store.state(pkid)? {
            Some(EntryState::PubRec) => {
                // The message is still stored, until the application knows that it was delivered
                self.acked = Some(pkid);

                Ok(Handled::DELIVER)
            }
            Some(EntryState::PubComp) => {
                warn!(
                    "PUBREC already received for packet {}, sending the PUBREL again",
                    pkid
                );

                Ok(Handled::SKIP.respond(Response::PubRel(pkid)))
            }
            state => {
                warn!(
                    "ignoring PUBREC for packet {} not in flight: {:?}",
                    pkid, state
                );

                Ok(Handled::SKIP)
            }
        }
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use mcutt_core::bip_buffer::ArrayBuffer;
    use mcutt_core::bytes::Decode;
    use mcutt_store::MemoryStore;
    use pretty_assertions::assert_eq;

    use super::*;

    const PUBACK: u8 = 0x40;
    const PUBREC: u8 = 0x50;
    const PUBCOMP: u8 = 0x70;
    const UNSUBACK: u8 = 0xB0;

    fn session() -> AllocSession<MemoryStore> {
        AllocSession::new(MemoryStore::new())
    }

    fn pkid(pkid: u16) -> NonZero<u16> {
        NonZero::new(pkid).unwrap()
    }

    fn qos1(pkid: NonZero<u16>, dup: bool) -> PublishBuilder<'static> {
        PublishBuilder::new("a/b", b"payload").qos(PublishQos::AtLeastOnce { pkid, dup })
    }

    fn qos2(pkid: NonZero<u16>) -> PublishBuilder<'static> {
        PublishBuilder::new("a/b", b"payload").qos(PublishQos::ExactlyOnce { pkid, dup: false })
    }

    /// Adds the packets to a buffer, that is then dropped.
    trait Send {
        fn publish(&mut self, publish: &PublishBuilder<'_>) -> Result<bool, Error>;
        fn subscribe(&mut self) -> Result<NonZero<u16>, Error>;
        fn unsubscribe(&mut self) -> Result<NonZero<u16>, Error>;
        fn ack(&mut self, ack: PublishAck) -> Result<(), Error>;
        fn resend(&mut self, packet: impl FnMut(Resend<'_>)) -> Result<bool, Error>;
    }

    impl Send for AllocSession<MemoryStore> {
        fn publish(&mut self, publish: &PublishBuilder<'_>) -> Result<bool, Error> {
            let mut buffer = ArrayBuffer::<8>::new();
            let (mut tx, _rx) = buffer.split();

            self.commit_publish(publish, tx.allocate(8).unwrap())
        }

        fn subscribe(&mut self) -> Result<NonZero<u16>, Error> {
            let mut buffer = ArrayBuffer::<8>::new();
            let (mut tx, _rx) = buffer.split();

            self.commit_subscribe(|_| Ok(tx.allocate(8).unwrap()))
        }

        fn unsubscribe(&mut self) -> Result<NonZero<u16>, Error> {
            let mut buffer = ArrayBuffer::<8>::new();
            let (mut tx, _rx) = buffer.split();

            self.commit_unsubscribe(|_| Ok(tx.allocate(8).unwrap()))
        }

        fn ack(&mut self, ack: PublishAck) -> Result<(), Error> {
            let mut buffer = ArrayBuffer::<8>::new();
            let (mut tx, _rx) = buffer.split();

            self.commit_ack(ack, tx.allocate(8).unwrap())
        }

        fn resend(&mut self, mut packet: impl FnMut(Resend<'_>)) -> Result<bool, Error> {
            let mut buffer = ArrayBuffer::<8>::new();
            let (mut tx, _rx) = buffer.split();

            let resent = self.commit_resend(|resend| {
                packet(resend);

                Ok(tx.allocate(8))
            })?;

            Ok(resent == Resent::Added)
        }
    }

    fn receive(session: &mut AllocSession<MemoryStore>, header: u8, pkid: NonZero<u16>) -> Handled {
        let [msb, lsb] = pkid.get().to_be_bytes();

        let _ = session.start_recv().unwrap();
        session
            .handle(&Packet::consume(&[header, 2, msb, lsb]).unwrap())
            .unwrap()
    }

    #[test]
    fn write_chunk_is_limited_only_on_windows() {
        let buf = vec![0x42; WINDOWS_MAX_WRITE + 1];
        let expected = if cfg!(windows) {
            WINDOWS_MAX_WRITE
        } else {
            buf.len()
        };

        assert_eq!(write_chunk(&buf).len(), expected);
        assert_eq!(write_chunk(&buf[..10]), &buf[..10]);
        assert!(write_chunk(&[]).is_empty());
    }

    #[test]
    fn publish_needs_a_reserved_pkid() {
        let mut session = session();

        assert!(session.publish(&qos1(pkid(1), false)).is_err());
        assert!(session.publish(&qos1(pkid(1), true)).is_err());

        let id = session.reserve().unwrap();
        session.publish(&qos1(id, false)).unwrap();

        // Already sent
        assert!(session.publish(&qos1(id, false)).is_err());
        assert!(session.publish(&qos2(id)).is_err());
        assert!(session.release(id).is_err());

        // Sent again
        session.publish(&qos1(id, true)).unwrap();
    }

    #[test]
    fn release_only_a_reserved_pkid() {
        let mut session = session();

        let id = session.reserve().unwrap();
        session.release(id).unwrap();
        assert!(session.release(id).is_err());

        assert_eq!(session.reserve().unwrap(), id);
    }

    #[test]
    fn invalid_subscribe_releases_the_pkid() {
        let mut session = session();

        session
            .commit_subscribe(|_| Err(Error::new(ErrorKind::Invalid, "test")))
            .unwrap_err();

        assert_eq!(session.unsubscribe().unwrap(), pkid(1));
    }

    #[test]
    fn only_the_expected_ack_is_delivered() {
        let mut session = session();
        let id = session.reserve().unwrap();

        // Only reserved
        assert_eq!(receive(&mut session, PUBACK, id), Handled::SKIP);

        session.publish(&qos1(id, false)).unwrap();

        for header in [PUBREC, PUBCOMP, UNSUBACK] {
            assert_eq!(receive(&mut session, header, id), Handled::SKIP);
        }
        assert_eq!(receive(&mut session, PUBACK, pkid(9)), Handled::SKIP);

        assert_eq!(receive(&mut session, PUBACK, id), Handled::FREED);
        assert_eq!(receive(&mut session, PUBACK, id), Handled::SKIP);
    }

    #[test]
    fn pkid_released_by_the_next_recv() {
        let mut session = session();
        let id = session.reserve().unwrap();

        session.publish(&qos1(id, false)).unwrap();
        assert_eq!(receive(&mut session, PUBACK, id), Handled::FREED);

        // The application is still handling the PUBACK
        assert_ne!(session.reserve().unwrap(), id);
        assert!(session.publish(&qos1(id, true)).is_err());

        let _ = session.start_recv().unwrap();
        assert_eq!(session.reserve().unwrap(), id);
    }

    #[test]
    fn repeated_pubrec_is_answered_but_not_delivered() {
        let mut session = session();
        let id = session.reserve().unwrap();
        session.publish(&qos2(id)).unwrap();

        assert_eq!(receive(&mut session, PUBREC, id), Handled::DELIVER);
        assert_eq!(
            receive(&mut session, PUBREC, id),
            Handled::SKIP.respond(Response::PubRel(id))
        );
        assert_eq!(receive(&mut session, PUBCOMP, id), Handled::FREED);
        assert_eq!(receive(&mut session, PUBREC, id), Handled::SKIP);
    }

    /// The message is stored until the application handled the PUBREC.
    #[test]
    fn pubrec_handled_by_the_next_recv() {
        let mut session = session();
        let id = session.reserve().unwrap();
        session.publish(&qos2(id)).unwrap();

        assert_eq!(receive(&mut session, PUBREC, id), Handled::DELIVER);
        assert_eq!(session.store.state(id).unwrap(), Some(EntryState::PubRec));
        // It can't be sent again
        let dup = PublishQos::ExactlyOnce {
            pkid: id,
            dup: true,
        };
        assert!(
            session
                .publish(&PublishBuilder::new("a/b", b"payload").qos(dup))
                .is_err()
        );

        let expected = Released {
            pkid: false,
            response: Some(Response::PubRel(id)),
        };
        assert_eq!(session.start_recv().unwrap(), expected);
        assert_eq!(session.store.state(id).unwrap(), Some(EntryState::PubComp));
        assert_eq!(session.start_recv().unwrap(), Released::default());

        assert_eq!(receive(&mut session, PUBCOMP, id), Handled::FREED);
        assert_eq!(session.store.state(id).unwrap(), Some(EntryState::PubComp));
        let expected = Released {
            pkid: true,
            response: None,
        };
        assert_eq!(session.start_recv().unwrap(), expected);
        assert_eq!(session.store.state(id).unwrap(), None);
    }

    /// Without the reader, there is no other call to handle it.
    #[test]
    fn pubrec_handled_by_reset_and_into_store() {
        for reset in [false, true] {
            let mut session = session();
            let id = session.reserve().unwrap();
            session.publish(&qos2(id)).unwrap();
            let _ = receive(&mut session, PUBREC, id);
            if reset {
                session.reset().unwrap();
            }

            let store = session.into_store();
            assert_eq!(store.state(id).unwrap(), Some(EntryState::PubComp));
        }
    }

    #[test]
    fn into_store_removes_the_acked_packet() {
        let mut session = session();
        let acked = session.reserve().unwrap();
        let unacked = session.reserve().unwrap();

        session.publish(&qos1(acked, false)).unwrap();
        session.publish(&qos1(unacked, false)).unwrap();
        assert_eq!(receive(&mut session, PUBACK, acked), Handled::FREED);

        assert_eq!(mcutt_test::unacked(&session.into_store()), [unacked]);
    }

    fn persistent(client_id: &str) -> ConnectBuilder<'_> {
        ConnectBuilder::create(client_id).unwrap()
    }

    fn connack(session_present: bool) -> ConnAck {
        *ConnAck::consume(&[0x20, 2, session_present.into(), 0]).unwrap()
    }

    /// Returns the packet identifiers sent again, and if it's a PUBREL.
    fn resent(session: &mut AllocSession<MemoryStore>) -> Vec<(NonZero<u16>, bool)> {
        let mut resent = Vec::new();

        while session
            .resend(|packet| {
                resent.push(match packet {
                    Resend::Publish(publish) => {
                        assert!(publish.publish_qos().dup());
                        (publish.pkid().unwrap(), false)
                    }
                    Resend::PubRel(response) => (response.pkid(), true),
                });
            })
            .unwrap()
        {}

        resent
    }

    #[test]
    fn resends_the_unacked_packets() {
        let connect = persistent("id");
        let mut session = session();
        session.connected(&connect, &connack(false)).unwrap();
        assert_eq!(resent(&mut session), []);

        let ids: [_; 4] = std::array::from_fn(|_| session.reserve().unwrap());
        // Not in the order of the identifiers
        session.publish(&qos1(ids[2], false)).unwrap();
        session.publish(&qos2(ids[1])).unwrap();
        session.publish(&qos2(ids[0])).unwrap();
        let subscribe = session.subscribe().unwrap();
        let _ = receive(&mut session, PUBREC, ids[0]);

        let mut session = AllocSession::new(session.into_store());
        session.check_session(&connect).unwrap();
        session.connected(&connect, &connack(true)).unwrap();

        assert_eq!(
            resent(&mut session),
            [(ids[0], true), (ids[2], false), (ids[1], false)]
        );
        assert_eq!(session.store.state(subscribe).unwrap(), None);
        assert_eq!(
            session.store.state(ids[3]).unwrap(),
            Some(EntryState::Reserved)
        );
    }

    #[test]
    fn clean_session_is_never_resumed() {
        let clean = persistent("id").clean_session();

        for (first, second) in [
            (persistent("id"), clean),
            (clean, persistent("id")),
            (clean, clean),
            // The Server lost it
            (persistent("id"), persistent("id")),
        ] {
            let mut session = session();
            session.connected(&first, &connack(false)).unwrap();

            let reserved = session.reserve().unwrap();
            let sent = session.reserve().unwrap();
            session.publish(&qos1(sent, false)).unwrap();
            session.store.insert_received(pkid(9)).unwrap();

            let mut session = AllocSession::new(session.into_store());
            session.check_session(&second).unwrap();
            session.connected(&second, &connack(false)).unwrap();

            assert_eq!(resent(&mut session), []);
            let store = session.into_store();
            assert_eq!(store.state(reserved).unwrap(), Some(EntryState::Reserved));
            assert_eq!(store.state(sent).unwrap(), None);
            assert!(!store.is_received(pkid(9)).unwrap());
        }
    }

    #[test]
    fn session_of_another_client_id_is_rejected() {
        let mut session = session();
        session
            .connected(&persistent("id"), &connack(false))
            .unwrap();

        assert!(session.check_session(&persistent("other")).is_err());
        session
            .check_session(&persistent("other").clean_session())
            .unwrap();
    }

    #[test]
    fn session_present_with_a_clean_session_is_an_error() {
        let clean = persistent("id").clean_session();

        assert!(session().connected(&clean, &connack(true)).is_err());
    }

    #[test]
    fn received_qos2_kept_only_if_acked_and_the_session_is_present() {
        for (acked, session_present, duplicate) in [
            (true, true, true),
            (false, true, false),
            (true, false, false),
        ] {
            let connect = persistent("id");
            let frame = [0x34, 5, 0, 1, b'a', 0, 9];
            let publish = Packet::consume(&frame).unwrap();

            let mut session = session();
            session.connected(&connect, &connack(false)).unwrap();
            assert_eq!(session.handle(&publish).unwrap(), Handled::DELIVER);
            if acked {
                session.ack(PublishAck::PubRec(pkid(9))).unwrap();
            }

            let mut session = AllocSession::new(session.into_store());
            session
                .connected(&connect, &connack(session_present))
                .unwrap();
            assert_eq!(session.handle(&publish).unwrap().deliver, !duplicate);
        }
    }

    #[test]
    fn needs_slot() {
        let mut session = session();
        let qos0 = PublishBuilder::new("a/b", b"payload");
        assert!(!session.needs_slot(&qos0).unwrap());
        assert!(!session.publish(&qos0).unwrap());

        assert!(session.needs_slot(&qos1(pkid(1), false)).is_err());

        let [one, two] = std::array::from_fn(|_| session.reserve().unwrap());
        // Never sent, even if it has the DUP flag
        assert!(session.needs_slot(&qos1(one, true)).unwrap());
        assert!(session.needs_slot(&qos1(one, false)).unwrap());
        assert!(session.needs_slot(&qos2(two)).unwrap());

        assert!(session.publish(&qos1(one, false)).unwrap());
        assert!(session.publish(&qos2(two)).unwrap());

        // In flight, the slot is not used
        assert!(session.needs_slot(&qos1(one, false)).is_err());
        assert!(!session.needs_slot(&qos1(one, true)).unwrap());
        assert!(!session.publish(&qos1(one, true)).unwrap());

        // Acknowledged
        let _ = receive(&mut session, PUBACK, one);
        assert!(session.needs_slot(&qos1(one, true)).is_err());
    }

    #[test]
    fn freed_by_the_last_acknowledgement() {
        let mut session = session();
        let [one, two, reserved] = std::array::from_fn(|_| session.reserve().unwrap());
        session.publish(&qos1(one, false)).unwrap();
        session.publish(&qos2(two)).unwrap();
        let unsubscribe = session.unsubscribe().unwrap();

        for (header, pkid, freed) in [
            // Ignored
            (PUBACK, reserved, false),
            (PUBACK, two, false),
            (PUBCOMP, two, false),
            (UNSUBACK, unsubscribe, false),
            (PUBACK, one, true),
            (PUBACK, one, false),
            (PUBREC, two, false),
            (PUBREC, two, false),
            (PUBCOMP, two, true),
            (PUBCOMP, two, false),
        ] {
            let handled = receive(&mut session, header, pkid);
            assert_eq!(handled.freed, freed, "{header:02x} {pkid}");
        }
    }

    #[test]
    fn connected_returns_the_packets_discarded() {
        let connect = persistent("id");
        let resumed = |discarded, in_flight| Resumed {
            discarded,
            in_flight,
        };

        for lost in [connect, connect.clean_session()] {
            let mut session = session();
            assert_eq!(
                session.connected(&connect, &connack(false)).unwrap(),
                resumed(0, 0)
            );

            let ids: [_; 3] = std::array::from_fn(|_| session.reserve().unwrap());
            session.publish(&qos1(ids[0], false)).unwrap();
            session.publish(&qos2(ids[1])).unwrap();
            session.publish(&qos2(ids[2])).unwrap();
            session.subscribe().unwrap();
            let _ = receive(&mut session, PUBREC, ids[1]);

            let mut session = AllocSession::new(session.into_store());
            assert_eq!(session.in_flight().unwrap(), 3);
            assert_eq!(
                session.connected(&connect, &connack(true)).unwrap(),
                resumed(0, 3)
            );
            assert_eq!(session.in_flight().unwrap(), 3);

            // The PUBREL is not counted, the message was delivered
            assert_eq!(
                session.connected(&lost, &connack(false)).unwrap(),
                resumed(2, 0)
            );
            assert_eq!(session.in_flight().unwrap(), 0);
            assert_eq!(resent(&mut session), []);
        }
    }

    #[test]
    fn reset_forgets_the_previous_connection() {
        let connect = persistent("id");
        let mut session = session();
        session.connected(&connect, &connack(false)).unwrap();

        let id = session.reserve().unwrap();
        session.publish(&qos1(id, false)).unwrap();
        assert_eq!(receive(&mut session, PUBACK, id), Handled::FREED);
        let publish = Packet::consume(&[0x32, 5, 0, 1, b'a', 0, 9]).unwrap();
        assert_eq!(session.handle(&publish).unwrap(), Handled::DELIVER);

        session.reset().unwrap();

        // The PUBLISH doesn't have to be acknowledged, and the one acknowledged is not sent again
        let _ = session.start_recv().unwrap();
        session.connected(&connect, &connack(true)).unwrap();
        assert_eq!(resent(&mut session), []);
        assert_eq!(session.store.state(id).unwrap(), None);
    }

    #[test]
    fn skipped_publish_is_acknowledged() {
        let mut session = session();
        let mut skip = |ack| session.skip(&SkippedPublish { size: 100, ack }).unwrap();

        let id = pkid(9);
        assert_eq!(skip(None), None);
        assert_eq!(
            skip(Some(PublishAck::PubAck(id))),
            Some(Response::PubAck(id))
        );
        assert_eq!(
            skip(Some(PublishAck::PubRec(id))),
            Some(Response::PubRec(id))
        );

        // Not delivered if it's sent again, even if it's now small enough
        let frame = [0x3C, 5, 0, 1, b'a', 0, 9];
        let handled = session.handle(&Packet::consume(&frame).unwrap()).unwrap();
        assert_eq!(handled, Handled::SKIP.respond(Response::PubRec(id)));
    }
}
