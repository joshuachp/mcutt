//! State of an MQTT connection, shared by the mcutt clients.
//!
//! Nothing in this crate opens a socket or waits for it. The clients read and write the socket, and
//! use these types to split the bytes in packets, assign the packet identifiers and respond to the
//! Server.

#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;
#[cfg(feature = "rustls")]
extern crate std;

use alloc::collections::VecDeque;
use core::num::NonZero;

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::connect::ack::ConnAck;
use mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_packets::v3::publish::{PublishAck, Response};
use mcutt_store::{Entry, EntryState, Store, StoredPublish};
use tracing::warn;

mod backoff;
pub mod frame;
mod incoming;
mod liveness;
mod options;
#[cfg(feature = "rustls")]
pub mod tls;

use self::frame::SkippedPublish;
use self::incoming::PendingAck;

pub use self::backoff::Backoff;
pub use self::liveness::Liveness;
pub use self::options::Options;

/// State of the MQTT connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The CONNECT was not sent yet.
    Init,
    /// Waiting for the Server to accept the CONNECT.
    Connecting,
    /// The Server accepted the CONNECT.
    Connected,
    /// The Network Connection was lost, or the Server refused it. The Client can reconnect.
    Lost,
    /// The Network Connection was closed by the application, it's final.
    Closed,
}

impl State {
    /// Checks that the CONNECT was accepted and the connection is still open.
    ///
    /// # Errors
    ///
    /// If a packet can't be sent in this state.
    pub fn ensure_connected(self) -> Result<(), Error> {
        match self {
            State::Connected => Ok(()),
            // The first packet MUST be a CONNECT [MQTT-3.1.0-1]
            State::Init => Err(Error::new(ErrorKind::Invalid, "CONNECT not sent")),
            State::Connecting | State::Lost | State::Closed => Err(closed_error()),
        }
    }

    /// Checks that the Client can reconnect.
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::Closed`] if the application closed the connection. Otherwise if the
    /// connection is still open, or the CONNECT was never sent.
    pub fn ensure_lost(self) -> Result<(), Error> {
        match self {
            State::Lost => Ok(()),
            State::Closed => Err(closed_error()),
            State::Init => Err(Error::new(ErrorKind::Invalid, "CONNECT not sent")),
            State::Connecting | State::Connected => {
                Err(Error::new(ErrorKind::Invalid, "still connected"))
            }
        }
    }

    /// Returns `true` if the Network Connection is open.
    #[must_use]
    pub fn is_open(self) -> bool {
        matches!(self, State::Connecting | State::Connected)
    }
}

/// Error for an operation on a closed connection.
#[must_use]
pub fn closed_error() -> Error {
    Error::new(ErrorKind::Closed, "connection")
}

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
#[must_use]
pub enum Resend<'a> {
    /// PUBLISH, with the DUP flag if it was already sent.
    Publish(PublishBuilder<'a>),
    /// PUBREL for a PUBLISH with QoS 2.
    PubRel(Response),
}

/// Packets exchanged with the Server and not completely acknowledged.
#[derive(Debug)]
pub struct Session<T> {
    pending_ack: PendingAck,
    store: T,
    /// Packets stored that still have to be sent on this connection.
    resend: VecDeque<NonZero<u16>>,
    /// Identifier of the last acknowledgement delivered, that is still in use.
    ///
    /// The application must know which packet was acknowledged before the identifier is reused for
    /// another one.
    acked: Option<NonZero<u16>>,
}

impl<T> Session<T>
where
    T: Store,
{
    /// Creates the state of a new connection, with the packets sent on the previous ones.
    #[must_use]
    pub fn new(store: T) -> Self {
        Self {
            pending_ack: PendingAck::default(),
            store,
            resend: VecDeque::new(),
            acked: None,
        }
    }

    /// Returns the store with the packets not acknowledged.
    #[must_use]
    pub fn into_store(mut self) -> T {
        if let Err(err) = self.release_acked() {
            // It will only be sent again
            warn!(%err, "couldn't remove an acknowledged packet");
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

        match self.store.session()? {
            Some(client_id) if client_id != connect.client_id() => Err(Error::new(
                ErrorKind::Invalid,
                "the store has the session of another client id",
            )),
            _ => Ok(()),
        }
    }

    /// Forgets the state of the previous connection, before sending a new CONNECT.
    ///
    /// The Server sends again a PUBLISH that was not acknowledged. The packet of the last
    /// acknowledgement delivered is removed, so it's not sent again.
    ///
    /// # Errors
    ///
    /// If the store failed.
    pub fn reset(&mut self) -> Result<(), Error> {
        self.pending_ack.clear();
        self.resend.clear();

        self.release_acked()
    }

    /// Returns how many PUBLISH are in flight, including the ones queued.
    ///
    /// # Errors
    ///
    /// If the store failed.
    pub fn in_flight(&self) -> Result<usize, Error> {
        self.store.unacked().map(|unacked| unacked.len())
    }

    /// Updates the state after the Server accepted the CONNECT.
    ///
    /// The previous Session is resumed only without a clean session, and if it was not a clean
    /// session itself [MQTT-3.1.2-6]. The packets not acknowledged must then be sent again with
    /// [`Session::resend`], before any other one [MQTT-4.4.0-1].
    ///
    /// It returns how many were discarded, they are not in flight anymore.
    ///
    /// The SUBSCRIBE and UNSUBSCRIBE packets are never sent again. The identifiers reserved by the
    /// application are always kept, and so are the PUBLISH [queued](Session::queue): they were never
    /// sent, so they are not part of the previous Session.
    ///
    /// # Errors
    ///
    /// If the Server resumed a clean session or the store failed, the Network Connection must be
    /// closed.
    pub fn connected(
        &mut self,
        connect: &ConnectBuilder<'_>,
        connack: &ConnAck,
    ) -> Result<usize, Error> {
        // MUST be 0 for a clean session [MQTT-3.2.2-1]
        if connect.is_clean_session() && connack.session_present() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "session present with a clean session",
            ));
        }

        let client_id = (!connect.is_clean_session()).then(|| connect.client_id());
        let resume = client_id.is_some() && self.store.session()?.as_deref() == client_id;

        if !resume {
            // First, so the packets are never resumed if one of the next operations fails
            self.store.set_session(None)?;
        }

        let mut discarded = 0;
        self.store.retain(|state| match state {
            EntryState::Reserved | EntryState::Queued => true,
            EntryState::PubAck | EntryState::PubRec | EntryState::PubComp => {
                discarded += usize::from(!resume);

                resume
            }
            EntryState::SubAck | EntryState::UnsubAck => false,
        })?;

        // If the Server lost the Session, a PUBLISH with the same identifier is a new message
        if !resume || !connack.session_present() {
            self.store.clear_received()?;
        }

        if !resume {
            self.store.set_session(client_id)?;
        }

        // The PUBREL are sent first. The ones for the PUBREC received on this connection are only for
        // the PUBLISH sent after them, so they are all in the order of the PUBREC [MQTT-4.6.0-4]
        self.resend.clear();
        let mut publish = VecDeque::new();
        // Always after the ones already sent, even if some of them were moved last when sent
        let mut queued = VecDeque::new();
        for pkid in self.store.unacked()? {
            match self.store.state(pkid)? {
                Some(EntryState::PubComp) => self.resend.push_back(pkid),
                Some(EntryState::Queued) => queued.push_back(pkid),
                _ => publish.push_back(pkid),
            }
        }
        self.resend.append(&mut publish);
        self.resend.append(&mut queued);

        Ok(discarded)
    }

    /// Sends the next packet stored, returning `false` if there are none.
    ///
    /// The packets have the original identifier [MQTT-4.4.0-1], and the PUBLISH packets are in the
    /// original order [MQTT-4.6.0-1]. The ones [queued](Session::queue) are the last.
    ///
    /// # Errors
    ///
    /// If the store or the `write` closure failed, the Network Connection must be closed.
    pub fn resend<F>(&mut self, write: F) -> Result<bool, Error>
    where
        F: FnOnce(Resend<'_>) -> Result<(), Error>,
    {
        while let Some(pkid) = self.resend.pop_front() {
            let queued = self.store.state(pkid)? == Some(EntryState::Queued);

            if queued {
                // Before writing it, so it's never sent again without the DUP flag
                self.store.mark_sent(pkid)?;
            }

            let entry = self.store.get(pkid)?;

            let packet = match entry.as_deref() {
                Some(Entry::Publish(publish)) => Resend::Publish(publish.builder(pkid, !queued)),
                Some(Entry::PubRel) => Resend::PubRel(Response::PubRel(pkid)),
                // Acknowledged in the meantime
                _ => continue,
            };

            return write(packet).map(|()| true);
        }

        Ok(false)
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
    /// flag. The caller limits how many are in flight: a slot is taken by [`Session::publish`], and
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

    /// Sends a PUBLISH, storing it until the acknowledgement for QoS 1 and 2.
    ///
    /// The packet identifier must be reserved with [`Session::reserve`]. A PUBLISH already sent and
    /// not acknowledged can be sent again with the DUP flag, the packet stored is not changed.
    ///
    /// Returns whether the slot was taken, see [`Session::needs_slot`].
    ///
    /// # Errors
    ///
    /// If the packet identifier can't be used, or the store or the `write` closure failed. The
    /// identifier is still reserved.
    ///
    /// An I/O error of the closure is ignored for QoS 1 and 2. The packet could have been sent, so
    /// it's still waiting for the acknowledgement and it's sent again on the next connection.
    ///
    /// It's also an error if it needs a slot and `has_slot` is `false`. The state could have changed
    /// after [`Session::needs_slot`], if the same identifier is used more than once.
    pub fn publish<F>(
        &mut self,
        publish: &PublishBuilder<'_>,
        has_slot: bool,
        write: F,
    ) -> Result<bool, Error>
    where
        F: FnOnce() -> Result<(), Error>,
    {
        let needs_slot = self.needs_slot(publish)?;

        let (true, Some(pkid), Some(stored)) =
            (needs_slot, publish.pkid(), StoredPublish::new(publish))
        else {
            let res = write();

            return match res {
                // Already stored
                Err(err) if err.is_io() && publish.pkid().is_some() => Ok(false),
                res => res.map(|()| false),
            };
        };

        if !has_slot {
            return Err(Error::new(
                ErrorKind::Invalid,
                "packet identifier used by another PUBLISH",
            ));
        }

        // Before writing it, so it's never sent without being stored
        self.store.set(pkid, Entry::Publish(stored))?;

        match write() {
            Err(err) if !err.is_io() => {
                self.store.set(pkid, Entry::Reserved)?;

                Err(err)
            }
            _ => Ok(true),
        }
    }

    /// Stores a PUBLISH with QoS 1 or 2 while there is no connection, to send it on the next one.
    ///
    /// The caller must check that the packet is valid. It does nothing for a PUBLISH not
    /// acknowledged that is sent again with the DUP flag, since it's already stored.
    ///
    /// Returns whether the slot was taken, see [`Session::needs_slot`].
    ///
    /// # Errors
    ///
    /// Like [`Session::publish`], or if it has QoS 0.
    pub fn queue(&mut self, publish: &PublishBuilder<'_>, has_slot: bool) -> Result<bool, Error> {
        let (Some(pkid), Some(stored)) = (publish.pkid(), StoredPublish::new(publish)) else {
            return Err(closed_error());
        };

        if !self.needs_slot(publish)? {
            return Ok(false);
        }

        if !has_slot {
            return Err(Error::new(
                ErrorKind::Invalid,
                "packet identifier used by another PUBLISH",
            ));
        }

        self.store.set(pkid, Entry::Queued(stored))?;

        Ok(true)
    }

    /// Sends a SUBSCRIBE with a new packet identifier, in use until the SUBACK.
    ///
    /// # Errors
    ///
    /// If all the identifiers are in use, or the store or the `write` closure failed.
    pub fn subscribe<F>(&mut self, write: F) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<(), Error>,
    {
        self.send(Entry::Subscribe, write)
    }

    /// Sends an UNSUBSCRIBE with a new packet identifier, in use until the UNSUBACK.
    ///
    /// # Errors
    ///
    /// If all the identifiers are in use, or the store or the `write` closure failed.
    pub fn unsubscribe<F>(&mut self, write: F) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<(), Error>,
    {
        self.send(Entry::Unsubscribe, write)
    }

    /// Sends a packet with a new packet identifier, that is released if the packet is invalid.
    fn send<F>(&mut self, entry: Entry, write: F) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<(), Error>,
    {
        let pkid = self.store.reserve()?;

        let res = self.store.set(pkid, entry).and_then(|()| write(pkid));

        if res.as_ref().is_err_and(|err| !err.is_io()) {
            self.store.remove(pkid)?;
        }

        res.map(|()| pkid)
    }

    /// Sends the acknowledgement of the application for the last PUBLISH received.
    ///
    /// # Errors
    ///
    /// If it's for another packet, it was already sent, or the `write` closure failed. The PUBLISH
    /// still has to be acknowledged in the latter case.
    pub fn ack<F>(&mut self, ack: PublishAck, write: F) -> Result<(), Error>
    where
        F: FnOnce() -> Result<(), Error>,
    {
        self.pending_ack.ensure_matches(ack)?;

        let is_qos2 = ack.qos() == Qos::ExactlyOnce;

        // Not when it's received: if the connection is closed before the application acknowledges it,
        // the PUBLISH sent again by the Server must be delivered
        if is_qos2 {
            self.store.insert_received(ack.pkid())?;
        }

        let res = write();

        if is_qos2 && res.as_ref().is_err_and(|err| !err.is_io()) {
            self.store.remove_received(ack.pkid())?;
        }

        res?;

        self.pending_ack.clear();

        Ok(())
    }

    /// Prepares to receive another packet, the application is done with the last one.
    ///
    /// If it was an acknowledgement, its packet identifier can be reused after this call
    /// [MQTT-2.3.1-3].
    ///
    /// # Errors
    ///
    /// If the last PUBLISH was not acknowledged, or the store failed.
    pub fn start_recv(&mut self) -> Result<(), Error> {
        self.pending_ack.ensure_acked()?;

        self.release_acked()
    }

    /// Removes the packet of the last acknowledgement delivered.
    fn release_acked(&mut self) -> Result<(), Error> {
        if let Some(pkid) = self.acked {
            self.store.remove(pkid)?;
            self.acked = None;
        }

        Ok(())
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
    /// application with [`Session::ack`].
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

        match ack {
            Some(ack) => {
                warn!(size, %ack, "skipping a PUBLISH that is too big, the message is lost")
            }
            None => warn!(
                size,
                "skipping a PUBLISH that is too big, the message is lost"
            ),
        }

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
                pkid,
                ?expected,
                ?state,
                "ignoring acknowledgement for a packet not in flight"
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
        // Send the PUBREL for a received PUBREC [MQTT-4.3.3-1]
        let response = Response::PubRel(pkid);

        match self.store.state(pkid)? {
            Some(EntryState::PubRec) => {
                self.store.set(pkid, Entry::PubRel)?;

                Ok(Handled::DELIVER.respond(response))
            }
            Some(EntryState::PubComp) => {
                warn!(pkid, "PUBREC already received, sending the PUBREL again");

                Ok(Handled::SKIP.respond(response))
            }
            state => {
                warn!(pkid, ?state, "ignoring PUBREC for a packet not in flight");

                Ok(Handled::SKIP)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use mcutt_core::bytes::Decode;
    use mcutt_store::MemoryStore;
    use pretty_assertions::assert_eq;

    use super::*;

    const PUBACK: u8 = 0x40;
    const PUBREC: u8 = 0x50;
    const PUBCOMP: u8 = 0x70;
    const UNSUBACK: u8 = 0xB0;

    fn session() -> Session<MemoryStore> {
        Session::new(MemoryStore::new())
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

    fn receive(session: &mut Session<MemoryStore>, header: u8, pkid: NonZero<u16>) -> Handled {
        let [msb, lsb] = pkid.get().to_be_bytes();

        session.start_recv().unwrap();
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

        let write = || panic!("must not be written");
        assert!(session.publish(&qos1(pkid(1), false), true, write).is_err());
        assert!(session.publish(&qos1(pkid(1), true), true, write).is_err());

        let id = session.reserve().unwrap();
        session.publish(&qos1(id, false), true, || Ok(())).unwrap();

        // Already sent
        assert!(session.publish(&qos1(id, false), true, write).is_err());
        assert!(session.publish(&qos2(id), true, write).is_err());
        assert!(session.release(id).is_err());

        // Sent again
        session.publish(&qos1(id, true), true, || Ok(())).unwrap();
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
    fn invalid_publish_keeps_the_reservation() {
        let mut session = session();
        let id = session.reserve().unwrap();

        let invalid = || Err(Error::new(ErrorKind::Invalid, "test"));
        session
            .publish(&qos1(id, false), true, invalid)
            .unwrap_err();
        assert_eq!(session.store.state(id).unwrap(), Some(EntryState::Reserved));

        session.publish(&qos1(id, false), true, || Ok(())).unwrap();
    }

    #[test]
    fn invalid_subscribe_releases_the_pkid() {
        let mut session = session();

        session
            .subscribe(|_| Err(Error::new(ErrorKind::Invalid, "test")))
            .unwrap_err();

        assert_eq!(session.unsubscribe(|_| Ok(())).unwrap(), pkid(1));
    }

    #[test]
    fn only_the_expected_ack_is_delivered() {
        let mut session = session();
        let id = session.reserve().unwrap();

        // Only reserved
        assert_eq!(receive(&mut session, PUBACK, id), Handled::SKIP);

        session.publish(&qos1(id, false), true, || Ok(())).unwrap();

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

        session.publish(&qos1(id, false), true, || Ok(())).unwrap();
        assert_eq!(receive(&mut session, PUBACK, id), Handled::FREED);

        // The application is still handling the PUBACK
        assert_ne!(session.reserve().unwrap(), id);
        assert!(session.publish(&qos1(id, true), true, || Ok(())).is_err());

        session.start_recv().unwrap();
        assert_eq!(session.reserve().unwrap(), id);
    }

    #[test]
    fn repeated_pubrec_is_answered_but_not_delivered() {
        let mut session = session();
        let id = session.reserve().unwrap();
        session.publish(&qos2(id), true, || Ok(())).unwrap();

        let response = Response::PubRel(id);
        assert_eq!(
            receive(&mut session, PUBREC, id),
            Handled::DELIVER.respond(response)
        );
        assert_eq!(
            receive(&mut session, PUBREC, id),
            Handled::SKIP.respond(response)
        );
        assert_eq!(receive(&mut session, PUBCOMP, id), Handled::FREED);
        assert_eq!(receive(&mut session, PUBREC, id), Handled::SKIP);
    }

    #[test]
    fn into_store_removes_the_acked_packet() {
        let mut session = session();
        let acked = session.reserve().unwrap();
        let unacked = session.reserve().unwrap();

        session
            .publish(&qos1(acked, false), true, || Ok(()))
            .unwrap();
        session
            .publish(&qos1(unacked, false), true, || Ok(()))
            .unwrap();
        assert_eq!(receive(&mut session, PUBACK, acked), Handled::FREED);

        assert_eq!(session.into_store().unacked().unwrap(), [unacked]);
    }

    fn persistent(client_id: &str) -> ConnectBuilder<'_> {
        ConnectBuilder::create(client_id).unwrap()
    }

    fn connack(session_present: bool) -> ConnAck {
        *ConnAck::consume(&[0x20, 2, session_present.into(), 0]).unwrap()
    }

    /// Returns the packet identifiers sent again, and if it's a PUBREL.
    fn resent(session: &mut Session<MemoryStore>) -> Vec<(NonZero<u16>, bool)> {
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

                Ok(())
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
        session
            .publish(&qos1(ids[2], false), true, || Ok(()))
            .unwrap();
        session.publish(&qos2(ids[1]), true, || Ok(())).unwrap();
        session.publish(&qos2(ids[0]), true, || Ok(())).unwrap();
        let subscribe = session.subscribe(|_| Ok(())).unwrap();
        let _ = receive(&mut session, PUBREC, ids[0]);

        let mut session = Session::new(session.into_store());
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
        ] {
            let mut session = session();
            session.connected(&first, &connack(false)).unwrap();

            let reserved = session.reserve().unwrap();
            let sent = session.reserve().unwrap();
            session
                .publish(&qos1(sent, false), true, || Ok(()))
                .unwrap();
            session.store.insert_received(pkid(9)).unwrap();

            let mut session = Session::new(session.into_store());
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
                session.ack(PublishAck::PubRec(pkid(9)), || Ok(())).unwrap();
            }

            let mut session = Session::new(session.into_store());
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
        assert!(!session.publish(&qos0, false, || Ok(())).unwrap());

        assert!(session.needs_slot(&qos1(pkid(1), false)).is_err());

        let [one, two] = std::array::from_fn(|_| session.reserve().unwrap());
        // Never sent, even if it has the DUP flag
        assert!(session.needs_slot(&qos1(one, true)).unwrap());
        assert!(session.needs_slot(&qos1(one, false)).unwrap());
        assert!(session.needs_slot(&qos2(two)).unwrap());

        let write = || panic!("must not be written");
        assert!(session.publish(&qos1(one, false), false, write).is_err());
        // An invalid packet doesn't take the slot
        let invalid = || Err(Error::new(ErrorKind::Invalid, "test"));
        assert!(session.publish(&qos1(one, false), true, invalid).is_err());
        assert!(session.needs_slot(&qos1(one, false)).unwrap());

        assert!(session.publish(&qos1(one, false), true, || Ok(())).unwrap());
        assert!(session.publish(&qos2(two), true, || Ok(())).unwrap());

        // In flight, the slot is not used
        assert!(session.needs_slot(&qos1(one, false)).is_err());
        assert!(!session.needs_slot(&qos1(one, true)).unwrap());
        assert!(!session.publish(&qos1(one, true), true, || Ok(())).unwrap());

        // Acknowledged
        let _ = receive(&mut session, PUBACK, one);
        assert!(session.needs_slot(&qos1(one, true)).is_err());
    }

    #[test]
    fn freed_by_the_last_acknowledgement() {
        let mut session = session();
        let [one, two, reserved] = std::array::from_fn(|_| session.reserve().unwrap());
        session.publish(&qos1(one, false), true, || Ok(())).unwrap();
        session.publish(&qos2(two), true, || Ok(())).unwrap();
        let unsubscribe = session.unsubscribe(|_| Ok(())).unwrap();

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
        let mut session = session();
        assert_eq!(session.connected(&connect, &connack(false)).unwrap(), 0);

        let ids: [_; 4] = std::array::from_fn(|_| session.reserve().unwrap());
        session
            .publish(&qos1(ids[0], false), true, || Ok(()))
            .unwrap();
        session.publish(&qos2(ids[1]), true, || Ok(())).unwrap();
        session.publish(&qos2(ids[2]), true, || Ok(())).unwrap();
        session.subscribe(|_| Ok(())).unwrap();
        let _ = receive(&mut session, PUBREC, ids[1]);

        let mut session = Session::new(session.into_store());
        assert_eq!(session.in_flight().unwrap(), 3);
        assert_eq!(session.connected(&connect, &connack(true)).unwrap(), 0);
        assert_eq!(session.in_flight().unwrap(), 3);

        session.queue(&qos1(ids[3], false), true).unwrap();
        let clean = connect.clean_session();
        assert_eq!(session.connected(&clean, &connack(false)).unwrap(), 3);
        // The one queued
        assert_eq!(session.in_flight().unwrap(), 1);
    }

    #[test]
    fn queued_packets_are_sent_last_without_dup() {
        let connect = persistent("id");
        let mut session = session();
        session.connected(&connect, &connack(false)).unwrap();

        let ids: [_; 3] = std::array::from_fn(|_| session.reserve().unwrap());
        session.publish(&qos2(ids[2]), true, || Ok(())).unwrap();
        assert!(session.queue(&qos1(ids[1], false), true).unwrap());
        assert!(session.queue(&qos2(ids[0]), true).unwrap());

        let sent = |session: &mut Session<MemoryStore>, count| {
            session.reset().unwrap();
            session.connected(&connect, &connack(true)).unwrap();

            let mut sent = Vec::new();
            while sent.len() < count
                && session
                    .resend(|packet| {
                        let Resend::Publish(publish) = packet else {
                            panic!("unexpected {packet:?}");
                        };
                        sent.push((publish.pkid().unwrap(), publish.publish_qos().dup()));

                        Ok(())
                    })
                    .unwrap()
            {}

            sent
        };

        // Lost before the last one is sent
        assert_eq!(sent(&mut session, 2), [(ids[2], true), (ids[1], false)]);
        assert_eq!(
            sent(&mut session, 9),
            [(ids[2], true), (ids[1], true), (ids[0], false)]
        );
        assert_eq!(
            sent(&mut session, 9),
            [(ids[2], true), (ids[1], true), (ids[0], true)]
        );
    }

    #[test]
    fn queue_needs_a_reserved_pkid_and_a_slot() {
        let mut session = session();
        let id = session.reserve().unwrap();

        let qos0 = PublishBuilder::new("a/b", b"payload");
        let err = session.queue(&qos0, true).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Closed);
        assert!(session.queue(&qos1(pkid(9), false), true).is_err());
        assert!(session.queue(&qos1(id, false), false).is_err());

        session.publish(&qos1(id, false), true, || Ok(())).unwrap();
        // Already stored
        assert!(!session.queue(&qos1(id, true), false).unwrap());
        assert!(session.queue(&qos1(id, false), true).is_err());
    }

    #[test]
    fn publish_is_stored_with_an_io_error() {
        let mut session = session();
        let id = session.reserve().unwrap();
        let fail = || {
            let kind = ErrorKind::StdIo(std::io::ErrorKind::BrokenPipe);

            Err(Error::new(kind, "test"))
        };

        let qos0 = PublishBuilder::new("a/b", b"payload");
        assert!(session.publish(&qos0, false, fail).is_err());

        assert!(session.publish(&qos1(id, false), true, fail).unwrap());
        assert!(!session.publish(&qos1(id, true), false, fail).unwrap());
        assert_eq!(session.store.state(id).unwrap(), Some(EntryState::PubAck));
    }

    #[test]
    fn reset_forgets_the_previous_connection() {
        let connect = persistent("id");
        let mut session = session();
        session.connected(&connect, &connack(false)).unwrap();

        let id = session.reserve().unwrap();
        session.publish(&qos1(id, false), true, || Ok(())).unwrap();
        assert_eq!(receive(&mut session, PUBACK, id), Handled::FREED);
        let publish = Packet::consume(&[0x32, 5, 0, 1, b'a', 0, 9]).unwrap();
        assert_eq!(session.handle(&publish).unwrap(), Handled::DELIVER);

        session.reset().unwrap();

        // The PUBLISH doesn't have to be acknowledged, and the one acknowledged is not sent again
        session.start_recv().unwrap();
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
