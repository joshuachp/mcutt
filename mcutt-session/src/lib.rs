//! State of an MQTT connection, shared by the mcutt clients.
//!
//! Nothing in this crate does I/O. The clients read and write the socket, and use these types to
//! split the bytes in packets, assign the packet identifiers and respond to the Server.

#![warn(missing_docs, missing_debug_implementations)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

use core::num::NonZero;
use core::time::Duration;

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_packets::v3::connect::KeepAlive;
use mcutt_packets::v3::packet::Packet;
use mcutt_packets::v3::publish::{PublishAck, Response};

pub mod frame;
mod incoming;
mod outgoing;

use self::incoming::{Incoming, PendingAck};
use self::outgoing::Outgoing;

pub use self::outgoing::Inflight;

/// State of the MQTT connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The CONNECT was not sent yet.
    Init,
    /// The Server accepted the CONNECT.
    Connected,
    /// The Network Connection is closed.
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
            State::Closed => Err(closed_error()),
        }
    }
}

/// Error for an operation on a closed connection.
#[must_use]
pub fn closed_error() -> Error {
    Error::new(ErrorKind::Invalid, "connection closed")
}

/// Returns how often to check if a PINGREQ must be sent, or [`None`] if the keep alive is disabled.
///
/// It's half of the keep alive. A PINGREQ is sent on a tick if no other packet was sent since the
/// previous one, so the interval between packets never exceeds the keep alive [MQTT-3.1.2-23].
#[must_use]
pub fn ping_interval(keep_alive: KeepAlive) -> Option<Duration> {
    keep_alive.is_enabled().then(|| keep_alive.read() / 2)
}

/// Packets exchanged with the Server and not completely acknowledged.
#[derive(Debug, Default)]
pub struct Session {
    incoming: Incoming,
    outgoing: Outgoing,
    pending_ack: PendingAck,
}

impl Session {
    /// Creates the state of a new connection.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends a packet with a new packet identifier, that is in use until the acknowledgement.
    ///
    /// The identifier is never one already in use [MQTT-2.3.1-2].
    ///
    /// # Errors
    ///
    /// If all the identifiers are in use or the `write` closure failed. The identifier is not used
    /// in the latter case.
    pub fn send<F>(&mut self, inflight: Inflight, write: F) -> Result<NonZero<u16>, Error>
    where
        F: FnOnce(NonZero<u16>) -> Result<(), Error>,
    {
        self.outgoing.try_insert(inflight, write)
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

        write()?;

        self.pending_ack.clear();

        Ok(())
    }

    /// Checks that another packet can be received.
    ///
    /// # Errors
    ///
    /// If the last PUBLISH was not acknowledged.
    pub fn ensure_acked(&self) -> Result<(), Error> {
        self.pending_ack.ensure_acked()
    }

    /// Returns the response if the frame is a duplicate PUBLISH, that must not be delivered.
    ///
    /// It must be called before [`Session::handle`]. Until the PUBREL, the same PUBLISH with QoS 2
    /// MUST be acknowledged but not delivered again [MQTT-4.3.3-2].
    ///
    /// # Errors
    ///
    /// If the packet is malformed.
    pub fn duplicate(&self, frame: &[u8]) -> Result<Option<Response>, Error> {
        self.incoming
            .duplicate(frame)
            .map(|pkid| pkid.map(Response::PubRec))
    }

    /// Updates the state for a packet received after the CONNACK, returning the response to send.
    ///
    /// The Network Connection must be closed if the response can't be sent.
    ///
    /// There is no response for a PUBLISH, since it's acknowledged by the application with
    /// [`Session::ack`].
    ///
    /// # Errors
    ///
    /// If the packet is a protocol violation, the Network Connection must be closed.
    pub fn handle(&mut self, packet: &Packet<'_>) -> Result<Option<Response>, Error> {
        match packet {
            Packet::Publish(publish) => {
                if let Some(ack) = publish.ack() {
                    self.incoming.received(ack);
                    self.pending_ack.set(ack);
                }
            }
            Packet::PubAck(puback) => {
                self.outgoing
                    .release(puback.pkid().read(), Inflight::PubAck);
            }
            Packet::PubRec(pubrec) => {
                let pkid = pubrec.pkid().read();

                // Send the PUBREL for a received PUBREC [MQTT-4.3.3-1]
                if self.outgoing.pubrec(pkid) {
                    return Ok(Some(Response::PubRel(pkid)));
                }
            }
            Packet::PubComp(pubcomp) => {
                self.outgoing
                    .release(pubcomp.pkid().read(), Inflight::PubComp);
            }
            Packet::SubAck(suback) => {
                self.outgoing
                    .release(suback.pkid().read(), Inflight::SubAck);
            }
            Packet::UnsubAck(unsuback) => {
                self.outgoing
                    .release(unsuback.pkid().read(), Inflight::UnsubAck);
            }
            Packet::PubRel(pubrel) => {
                let pkid = pubrel.pkid().read();

                // The PUBLISH is released, a new one with the same identifier is a new message
                self.incoming.released(pkid);

                // Respond to the PUBREL with a PUBCOMP [MQTT-4.3.3-2]
                return Ok(Some(Response::PubComp(pkid)));
            }
            // Only the first packet from the Server is a CONNACK [MQTT-3.2.0-1]
            Packet::ConnAck(_) => {
                return Err(Error::new(ErrorKind::Invalid, "CONNACK already received"));
            }
            Packet::PingResp(_) => {}
        }

        Ok(None)
    }
}
