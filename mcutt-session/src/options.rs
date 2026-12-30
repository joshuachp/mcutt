//! Options of a connection.

use core::num::NonZero;

use mcutt_core::bytes::{Encode, Error, ErrorKind};
use mcutt_packets::v3::common::fixed::remaining_length::RemainingLengthSlice;

/// Limits of a connection.
///
/// The sizes are for the whole packet, with the fixed header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Options {
    max_inflight: NonZero<u16>,
    max_receive_size: usize,
    max_send_size: usize,
}

impl Options {
    /// Default for [`Options::max_inflight`].
    pub const DEFAULT_MAX_INFLIGHT: NonZero<u16> = NonZero::new(64).unwrap();
    /// Default for [`Options::max_receive_size`].
    pub const DEFAULT_MAX_RECEIVE_SIZE: usize = 256 * 1024;
    /// Default for [`Options::max_send_size`].
    pub const DEFAULT_MAX_SEND_SIZE: usize = 256 * 1024;

    /// Returns the default options.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            max_inflight: Self::DEFAULT_MAX_INFLIGHT,
            max_receive_size: Self::DEFAULT_MAX_RECEIVE_SIZE,
            max_send_size: Self::DEFAULT_MAX_SEND_SIZE,
        }
    }

    /// Sets how many PUBLISH with QoS 1 or 2 can be sent and not completely acknowledged.
    ///
    /// A PUBLISH is in flight until the PUBACK for QoS 1, and the PUBCOMP for QoS 2. Use
    /// `NonZero::<u16>::MAX` to disable the limit, since there can't be more packet identifiers.
    ///
    /// The packets sent again on a new connection are never limited, but they are counted. So are the
    /// ones published while the connection is lost, that are stored until the client reconnects.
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
    /// The packets already in the store are always sent again on a new connection. If the limit was
    /// lowered, remove the bigger ones from the store to not send them.
    #[must_use]
    pub const fn max_send_size(mut self, max: usize) -> Self {
        self.max_send_size = max;
        self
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
        const ERROR: Error = Error::new(ErrorKind::PacketTooBig, "can't be sent");

        let remaining = P::encode_len(value)?;

        // It's an error also if it's more than the maximum of the protocol
        let bytes = u32::try_from(remaining)
            .ok()
            .and_then(|remaining| RemainingLengthSlice::encode_len(&remaining).ok())
            .ok_or(ERROR)?;

        match remaining.checked_add(1 + bytes) {
            Some(len) if len <= self.max_send_size => Ok(()),
            _ => Err(ERROR),
        }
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
