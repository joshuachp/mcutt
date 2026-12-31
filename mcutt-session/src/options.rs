//! Options of a connection.

use core::num::NonZero;

use mcutt_core::bytes::{Encode, Error, ErrorKind};
use mcutt_packets::v3::common::fixed::remaining_length::RemainingLengthSlice;

/// Size of the biggest packet of the protocol, with the fixed header.
pub const MAX_PACKET_SIZE: usize = 1 + 4 + 268_435_455;

/// Returns the size of a packet, with the fixed header.
///
/// The other values of the packet are not validated.
///
/// # Errors
///
/// With [`ErrorKind::PacketTooBig`] if it's bigger than [`MAX_PACKET_SIZE`].
pub fn packet_len<P, V>(value: &V) -> Result<usize, Error>
where
    P: Encode<V>,
    V: ?Sized,
{
    len_with_header(P::encode_len(value)?)
}

/// Returns the size of a packet from its remaining length, see [`packet_len`].
pub(crate) fn len_with_header(remaining: usize) -> Result<usize, Error> {
    u32::try_from(remaining)
        .ok()
        .and_then(|remaining| RemainingLengthSlice::encode_len(&remaining).ok())
        .and_then(|bytes| remaining.checked_add(1 + bytes))
        .ok_or(TOO_BIG)
}

const TOO_BIG: Error = Error::new(ErrorKind::PacketTooBig, "can't be sent");

/// Size of the buffer for the packets to send, as a multiple of [`Options::max_send_size`].
///
/// The packets of many tasks or threads are written together, so a bigger buffer can contain more of them
/// while the socket is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SendBuffer(usize);

impl SendBuffer {
    /// The smallest buffer, the biggest packet always fits in it when it's empty.
    pub const MIN: Self = Self(2);
    /// Default for [`Options::send_buffer`].
    pub const DEFAULT: Self = Self(9);

    /// Returns the size for a number of packets, or [`None`] if they are less than [`SendBuffer::MIN`].
    #[must_use]
    pub const fn new(packets: usize) -> Option<Self> {
        if packets < Self::MIN.0 {
            return None;
        }

        Some(Self(packets))
    }

    /// Returns the number of packets.
    #[must_use]
    pub const fn packets(self) -> usize {
        self.0
    }
}

impl Default for SendBuffer {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Limits of a connection.
///
/// The sizes are for the whole packet, with the fixed header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Options {
    max_inflight: NonZero<u16>,
    max_receive_size: usize,
    max_send_size: usize,
    send_buffer: SendBuffer,
}

impl Options {
    /// Default for [`Options::max_inflight`].
    pub const DEFAULT_MAX_INFLIGHT: NonZero<u16> = NonZero::new(64).unwrap();
    /// Default for [`Options::max_receive_size`].
    pub const DEFAULT_MAX_RECEIVE_SIZE: usize = 256 * 1024;
    /// Default for [`Options::max_send_size`].
    pub const DEFAULT_MAX_SEND_SIZE: usize = 64 * 1024;

    /// Returns the default options.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_inflight: Self::DEFAULT_MAX_INFLIGHT,
            max_receive_size: Self::DEFAULT_MAX_RECEIVE_SIZE,
            max_send_size: Self::DEFAULT_MAX_SEND_SIZE,
            send_buffer: SendBuffer::DEFAULT,
        }
    }

    /// Sets how many PUBLISH with QoS 1 or 2 can be sent and not completely acknowledged.
    ///
    /// A PUBLISH is in flight until the PUBACK for QoS 1, and the PUBCOMP for QoS 2. Use
    /// `NonZero::<u16>::MAX` to disable the limit, since there can't be more packet identifiers.
    ///
    /// The packets sent again on a new connection are never limited, but they are counted.
    #[must_use]
    pub const fn max_inflight(mut self, max: NonZero<u16>) -> Self {
        self.max_inflight = max;
        self
    }

    /// Sets the size of the biggest packet that can be received.
    ///
    /// It's also the size of the read buffer, allocated once for each connection.
    ///
    /// A bigger PUBLISH is acknowledged and skipped with a warning: the message is lost, but the
    /// Server doesn't send it again on every connection. Its topic and payload are not validated.
    /// For any other packet the connection is closed.
    #[must_use]
    pub const fn max_receive_size(mut self, max: usize) -> Self {
        self.max_receive_size = max;
        self
    }

    /// Sets the size of the biggest packet that can be sent.
    ///
    /// A bigger CONNECT, PUBLISH, SUBSCRIBE or UNSUBSCRIBE is an error with
    /// [`ErrorKind::PacketTooBig`], and nothing is sent.
    ///
    /// It's also the unit of the [send buffer](Options::send_buffer), allocated once for each client.
    ///
    /// The packets already in the store are always sent again on a new connection. If the limit was
    /// lowered, remove the bigger ones from the store to not send them.
    #[must_use]
    pub const fn max_send_size(mut self, max: usize) -> Self {
        self.max_send_size = max;
        self
    }

    /// Sets the size of the buffer for the packets to send.
    ///
    /// It's a multiple of [`Options::max_send_size`]. The methods to send a packet wait if it's full.
    ///
    /// The embedded client doesn't use it, since the size is part of its type.
    #[must_use]
    pub const fn send_buffer(mut self, size: SendBuffer) -> Self {
        self.send_buffer = size;
        self
    }

    /// Returns the size in bytes of the buffer for the packets to send.
    ///
    /// The biggest packet is at most the one of the protocol, [`MAX_PACKET_SIZE`].
    ///
    /// # Errors
    ///
    /// If it's bigger than the memory that can be addressed.
    pub fn send_buffer_size(&self) -> Result<usize, Error> {
        self.max_send_size
            .min(MAX_PACKET_SIZE)
            .checked_mul(self.send_buffer.packets())
            .filter(|size| isize::try_from(*size).is_ok())
            .ok_or(Error::new(ErrorKind::OutOfRange, "size of the send buffer"))
    }

    /// Returns the value of [`Options::max_inflight`].
    #[must_use]
    pub const fn get_max_inflight(&self) -> NonZero<u16> {
        self.max_inflight
    }

    /// Returns the value of [`Options::max_receive_size`].
    #[must_use]
    pub const fn get_max_receive_size(&self) -> usize {
        self.max_receive_size
    }

    /// Returns the value of [`Options::max_send_size`].
    #[must_use]
    pub const fn get_max_send_size(&self) -> usize {
        self.max_send_size
    }

    /// Checks that a packet can be sent.
    ///
    /// The other values of the packet are not validated.
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::PacketTooBig`] if it's bigger than [`Options::max_send_size`].
    pub fn check_send_size<P, V>(&self, value: &V) -> Result<(), Error>
    where
        P: Encode<V>,
        V: ?Sized,
    {
        self.check_send_len(packet_len::<P, V>(value)?)
    }

    /// Checks the size of a packet to send, like [`Options::check_send_size`].
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::PacketTooBig`] if it's bigger than [`Options::max_send_size`].
    pub fn check_send_len(&self, len: usize) -> Result<(), Error> {
        if len > self.max_send_size {
            return Err(TOO_BIG);
        }

        Ok(())
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use mcutt_packets::v3::publish::Publish;
    use mcutt_packets::v3::publish::builder::PublishBuilder;
    use pretty_assertions::assert_eq;
    use std::vec;

    use super::*;

    #[test]
    fn send_buffer_is_a_multiple_of_the_packet() {
        assert_eq!(SendBuffer::new(1), None);
        assert_eq!(SendBuffer::new(2), Some(SendBuffer::MIN));

        let options = Options::new();
        assert_eq!(options.send_buffer_size().unwrap(), 576 * 1024);

        let options = options.max_send_size(100).send_buffer(SendBuffer::MIN);
        assert_eq!(options.send_buffer_size().unwrap(), 200);

        // Never more than the biggest packet of the protocol
        let size = options.max_send_size(usize::MAX).send_buffer_size();
        assert_eq!(size.unwrap(), 2 * MAX_PACKET_SIZE);

        let packets = SendBuffer::new(usize::MAX).unwrap();
        let err = options.send_buffer(packets).send_buffer_size().unwrap_err();
        assert_eq!(err.kind(), ErrorKind::OutOfRange);
    }

    #[test]
    fn send_size_includes_the_fixed_header() {
        // The remaining length is 5 bytes more than the payload, encoded in 1 to 4 bytes
        for (payload, size) in [
            (0, 7),
            (122, 129),
            (123, 131),
            (16_378, 16_386),
            (16_379, 16_388),
            (2_097_146, 2_097_155),
            (2_097_147, 2_097_157),
        ] {
            let payload = vec![0; payload];
            let publish = PublishBuilder::new("a/b", &payload);

            Options::new()
                .max_send_size(size)
                .check_send_size::<Publish, _>(&publish)
                .unwrap();

            let err = Options::new()
                .max_send_size(size - 1)
                .check_send_size::<Publish, _>(&publish)
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PacketTooBig);
        }
    }
}
