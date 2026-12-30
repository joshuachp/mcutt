//! Handle PINGREQ and PINGRESP packets.

use core::fmt::Display;

use crate::v3::common::fixed::ControlPacketType;
use mcutt_core::bytes::{Decode, Encode, Input, Parsed, WriteBytes};

use super::common::fixed::FixedHeaderArray;
use super::common::fixed::builder::FixedHeaderBuilder;

pub mod resp;

/// The PINGREQ Packet is sent from a Client to the Server.
///
/// It can be used to:
///
/// 1. Indicate to the Server that the Client is alive in the absence of any other Control Packets
///    being sent from the Client to the Server.
/// 2. Request that the Server responds to confirm that it is alive.
/// 3. Exercise the network to indicate that the Network Connection is active.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PingReq {}

impl Display for PingReq {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", ControlPacketType::PingReq)
    }
}

impl Input<()> for PingReq {
    type Validated = ();

    fn validate_value(_value: &()) -> Result<Self::Validated, mcutt_core::bytes::Error> {
        Ok(())
    }
}

impl Parsed for PingReq {
    fn validate(&self) -> Result<(), mcutt_core::bytes::Error> {
        Ok(())
    }
}

impl Encode<()> for PingReq {
    fn encode_len(_value: &()) -> Result<usize, mcutt_core::bytes::Error> {
        Ok(0)
    }

    fn write_sync<W>(writer: &mut W, _value: &()) -> Result<usize, mcutt_core::bytes::Error>
    where
        W: WriteBytes,
    {
        FixedHeaderBuilder::new(ControlPacketType::PingReq).write_sync(writer)
    }
}

impl<'a> Decode<'a> for PingReq {
    type Out = Self;

    fn parse(buf: &'a [u8]) -> Result<(Self::Out, &'a [u8]), mcutt_core::bytes::Error> {
        let (fixed, rest) = FixedHeaderArray::<1>::parse(buf)?;
        if fixed.packet_type() != ControlPacketType::PingReq {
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
    use pretty_assertions::assert_eq;

    use mcutt_test::snapshot::{Hexdump, insta_snapshots};

    use super::*;

    #[test]
    fn should_encode_and_decode_pingreq() {
        let mut buf = Vec::new();

        let written = PingReq::write_sync(&mut buf, &()).unwrap();
        assert_eq!(buf.len(), written);

        PingReq::parse(&buf).unwrap();

        insta_snapshots!({
            insta::assert_snapshot!(Hexdump(buf));
        });
    }
}
