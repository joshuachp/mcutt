//! Handle the DISCONNECT Packet.

use crate::v3::common::fixed::{ControlPacketType, FixedHeaderArray};
use mcutt_core::bytes::{Decode, Encode, Input, Parsed, WriteBytes};

use super::common::fixed::builder::FixedHeaderBuilder;

/// The DISCONNECT Packet is the final Control Packet sent from the Client to the Server.
///
/// It indicates that the Client is disconnecting cleanly.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Disconnect {}

impl Input<()> for Disconnect {
    type Validated = ();

    fn validate_value(_value: &()) -> Result<Self::Validated, mcutt_core::bytes::Error> {
        Ok(())
    }
}

impl Parsed for Disconnect {
    fn validate(&self) -> Result<(), mcutt_core::bytes::Error> {
        Ok(())
    }
}

impl Encode<()> for Disconnect {
    fn encode_len(_value: &()) -> Result<usize, mcutt_core::bytes::Error> {
        Ok(0)
    }

    fn write_sync<W>(writer: &mut W, _value: &()) -> Result<usize, mcutt_core::bytes::Error>
    where
        W: WriteBytes,
    {
        FixedHeaderBuilder::new(ControlPacketType::Disconnect).write_sync(writer)
    }
}

impl<'a> Decode<'a> for Disconnect {
    type Out = Self;

    fn parse(buf: &'a [u8]) -> Result<(Self::Out, &'a [u8]), mcutt_core::bytes::Error> {
        let (fixed, rest) = FixedHeaderArray::<1>::parse(buf)?;
        if fixed.packet_type() != ControlPacketType::Disconnect {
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
    fn disconnect_roundtrip() {
        let mut buf = Vec::new();

        let written = Disconnect::write_sync(&mut buf, &()).unwrap();
        assert_eq!(buf.len(), written);

        Disconnect::parse(&buf).unwrap();

        insta_snapshots!({
            insta::assert_snapshot!(Hexdump(buf));
        });
    }
}
