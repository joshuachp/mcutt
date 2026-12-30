//! PUBCOMP packet for PUBLISH with [`QoS::ExactlyOnce`](crate::v3::Qos::ExactlyOnce).

use core::fmt::Display;
use core::num::NonZero;

use crate::v3::common::fixed::builder::FixedHeaderBuilder;
use crate::v3::common::fixed::{ControlPacketType, FixedHeaderArray};
use crate::v3::common::packet_id::PacketId;
use mcutt_core::bytes::{Decode, Encode, Error, Input, Parsed, WriteBytes};

/// A PUBREL Packet is the response to a PUBREC Packet.
///
/// It is the third packet of the QoS 2 protocol exchange.
///
/// <https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html#_Toc398718053>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct PubRel<'a> {
    pkid: &'a PacketId,
}

impl<'a> PubRel<'a> {
    /// Returns the packet identifier.
    #[must_use]
    pub fn pkid(&self) -> &PacketId {
        self.pkid
    }
}

impl<'a> Display for PubRel<'a> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} pkid({})", ControlPacketType::PubRel, self.pkid)
    }
}

impl<'a> Input<NonZero<u16>> for PubRel<'a> {
    type Validated = ();

    fn validate_value(_value: &NonZero<u16>) -> Result<Self::Validated, mcutt_core::bytes::Error> {
        Ok(())
    }
}

impl<'a> Parsed for PubRel<'a> {
    fn validate(&self) -> Result<(), mcutt_core::bytes::Error> {
        Ok(())
    }
}

impl<'a> Encode<NonZero<u16>> for PubRel<'a> {
    fn encode_len(value: &NonZero<u16>) -> Result<usize, Error> {
        PacketId::encode_len(value)
    }

    fn write_sync<W>(writer: &mut W, value: &NonZero<u16>) -> Result<usize, Error>
    where
        W: WriteBytes,
    {
        let mut written = FixedHeaderBuilder::new(ControlPacketType::PubRel)
            .remaining_length(Self::encode_len(value)?)?
            .write_sync(writer)?;

        written += PacketId::write_sync(writer, value)?;

        Ok(written)
    }
}

impl<'a> Decode<'a> for PubRel<'a> {
    type Out = Self;

    fn parse(buf: &'a [u8]) -> Result<(Self::Out, &'a [u8]), mcutt_core::bytes::Error> {
        let (fixed, rest) = FixedHeaderArray::<1>::parse(buf)?;
        if fixed.packet_type() != ControlPacketType::PubRel {
            return Err(mcutt_core::bytes::Error::new(
                mcutt_core::bytes::ErrorKind::Invalid,
                "unexpected packet type",
            ));
        }

        let (pkid, rest) = PacketId::parse(rest)?;

        let this = Self { pkid };

        this.validate()?;

        Ok((this, rest))
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use mcutt_test::snapshot::{Hexdump, insta_snapshots};

    use super::*;

    #[test]
    fn pubrec_roundtrip() {
        let pkid = NonZero::new(10u16).unwrap();

        let mut buf = Vec::new();

        let written = PubRel::write_sync(&mut buf, &pkid).unwrap();
        assert_eq!(written, buf.len());

        let res = PubRel::consume(&buf).unwrap();

        assert_eq!(res.pkid.read(), pkid);

        insta_snapshots!({
            insta::assert_snapshot!(Hexdump(buf));
        });
    }
}
