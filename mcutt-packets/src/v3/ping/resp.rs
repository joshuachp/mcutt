//! Handle PINGRESP packet for KeepAlive processing.

use core::fmt::Display;

use crate::v3::common::fixed::builder::FixedHeaderBuilder;
use crate::v3::common::fixed::{ControlPacketType, FixedHeaderArray};
use mcutt_core::bytes::{Decode, Encode, Input, Parsed, WriteBytes};

/// The PINGRESP Packet is sent by the Server to the Client in response to a PINGREQ Packet.
///
/// It indicates that the server is alive.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PingResp {}

impl Display for PingResp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", ControlPacketType::PingResp)
    }
}

impl Input<()> for PingResp {
    type Validated = ();

    fn validate_value(_value: &()) -> Result<Self::Validated, mcutt_core::bytes::Error> {
        Ok(())
    }
}

impl Parsed for PingResp {
    fn validate(&self) -> Result<(), mcutt_core::bytes::Error> {
        Ok(())
    }
}

impl Encode<()> for PingResp {
    fn encode_len(_value: &()) -> Result<usize, mcutt_core::bytes::Error> {
        Ok(0)
    }

    fn write_sync<W>(writer: &mut W, _value: &()) -> Result<usize, mcutt_core::bytes::Error>
    where
        W: WriteBytes,
    {
        FixedHeaderBuilder::new(ControlPacketType::PingResp).write_sync(writer)
    }
}

impl<'a> Decode<'a> for PingResp {
    type Out = Self;

    fn parse(buf: &'a [u8]) -> Result<(Self::Out, &'a [u8]), mcutt_core::bytes::Error> {
        let (fixed, rest) = FixedHeaderArray::<1>::parse(buf)?;
        if fixed.packet_type() != ControlPacketType::PingResp {
            return Err(mcutt_core::bytes::Error::new(
                mcutt_core::bytes::ErrorKind::Invalid,
                "unexpected packet type",
            ));
        }

        Ok((Self {}, rest))
    }
}

#[cfg(test)]
mod tests {
    use mcutt_test::snapshot::{Hexdump, insta_snapshots};

    use super::*;

    #[test]
    fn should_encode_and_decode_pingresp() {
        let mut buf = Vec::new();

        let written = PingResp::write_sync(&mut buf, &()).unwrap();
        assert_eq!(buf.len(), written);

        PingResp::parse(&buf).unwrap();

        insta_snapshots!({
            insta::assert_snapshot!(Hexdump(buf));
        });
    }
}
