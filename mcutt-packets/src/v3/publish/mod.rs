//! Packets related publish operations.

use core::fmt::Display;
use core::num::NonZero;

use crate::v3::common::fixed::{ControlPacketType, TypeFlags};
use mcutt_core::bytes::{Decode, Encode, Error, ErrorKind, Input, Parsed, WriteBytes};

use self::builder::PublishBuilder;

use super::Qos;
use super::common::fixed::FixedHeaderSlice;
use super::common::fixed::builder::FixedHeaderBuilder;
use super::common::message::Buff;
use super::common::packet_id::PacketId;
use super::common::string::MqttStr;
use super::common::topic::validate_topic_name;

pub mod ack;
pub mod builder;
pub mod comp;
pub mod rec;
pub mod rel;

/// A PUBLISH Control Packet is sent from a Client to a Server or from Server to a Client to transport an Application Message.
///
/// <https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html#_Toc398718037>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Publish<'a> {
    fixed: &'a FixedHeaderSlice,
    topic: &'a MqttStr,
    packet_id: Option<&'a PacketId>,
    payload: &'a [u8],
}

impl<'a> Publish<'a> {
    /// Returns the topic of the PUBLISH
    pub fn topic(&self) -> &str {
        self.topic.as_str()
    }

    /// Returns the packet identifier if the QoS 1 or 2.
    pub fn pkid(&self) -> Option<&PacketId> {
        self.packet_id
    }

    /// Returns the payload of the PUBLISH.
    pub fn payload(&self) -> &[u8] {
        self.payload
    }

    /// Returns the QoS of the PUBLISH.
    pub fn qos(&self) -> Qos {
        self.fixed.flags().publish_qos()
    }

    /// Returns the acknowledgement to send for the PUBLISH.
    ///
    /// It's a PUBACK for QoS 1, a PUBREC for QoS 2 and [`None`] for QoS 0.
    pub fn ack(&self) -> Option<PublishAck> {
        let pkid = self.packet_id?.read();

        match self.qos() {
            Qos::AtMostOnce => None,
            Qos::AtLeastOnce => Some(PublishAck::PubAck(pkid)),
            Qos::ExactlyOnce => Some(PublishAck::PubRec(pkid)),
        }
    }
}

/// Acknowledgement for a received PUBLISH with QoS 1 or 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PublishAck {
    /// PUBACK for a PUBLISH with QoS 1.
    PubAck(NonZero<u16>),
    /// PUBREC for a PUBLISH with QoS 2.
    PubRec(NonZero<u16>),
}

impl PublishAck {
    /// Returns the packet identifier of the acknowledged PUBLISH.
    #[must_use]
    pub fn pkid(&self) -> NonZero<u16> {
        match self {
            PublishAck::PubAck(pkid) | PublishAck::PubRec(pkid) => *pkid,
        }
    }

    /// Returns the QoS of the acknowledged PUBLISH.
    #[must_use]
    pub fn qos(&self) -> Qos {
        match self {
            PublishAck::PubAck(_) => Qos::AtLeastOnce,
            PublishAck::PubRec(_) => Qos::ExactlyOnce,
        }
    }
}

impl Display for PublishAck {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let kind = match self {
            PublishAck::PubAck(_) => ControlPacketType::PubAck,
            PublishAck::PubRec(_) => ControlPacketType::PubRec,
        };

        write!(f, "{kind} pkid({})", self.pkid())
    }
}

impl Input<PublishAck> for PublishAck {
    type Validated = ();

    fn validate_value(_value: &PublishAck) -> Result<Self::Validated, Error> {
        Ok(())
    }
}

impl Encode<PublishAck> for PublishAck {
    fn encode_len(value: &PublishAck) -> Result<usize, Error> {
        PacketId::encode_len(&value.pkid())
    }

    fn write_sync<W>(writer: &mut W, value: &PublishAck) -> Result<usize, Error>
    where
        W: WriteBytes,
    {
        match value {
            PublishAck::PubAck(pkid) => ack::PubAck::write_sync(writer, pkid),
            PublishAck::PubRec(pkid) => rec::PubRec::write_sync(writer, pkid),
        }
    }
}

/// Packet the Client sends automatically, to respond to a received one.
///
/// The other acknowledgements are sent by the application, see [`PublishAck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[must_use]
pub enum Response {
    /// PUBACK for a PUBLISH that is not delivered to the application.
    PubAck(NonZero<u16>),
    /// PUBREC for a PUBLISH that is not delivered to the application, like a duplicate.
    PubRec(NonZero<u16>),
    /// PUBREL for a received PUBREC.
    PubRel(NonZero<u16>),
    /// PUBCOMP for a received PUBREL.
    PubComp(NonZero<u16>),
}

impl Response {
    /// Returns the packet identifier of the response.
    #[must_use]
    pub fn pkid(&self) -> NonZero<u16> {
        match self {
            Response::PubAck(pkid)
            | Response::PubRec(pkid)
            | Response::PubRel(pkid)
            | Response::PubComp(pkid) => *pkid,
        }
    }
}

impl Input<Response> for Response {
    type Validated = ();

    fn validate_value(_value: &Response) -> Result<Self::Validated, Error> {
        Ok(())
    }
}

impl Encode<Response> for Response {
    fn encode_len(value: &Response) -> Result<usize, Error> {
        PacketId::encode_len(&value.pkid())
    }

    fn write_sync<W>(writer: &mut W, value: &Response) -> Result<usize, Error>
    where
        W: WriteBytes,
    {
        match value {
            Response::PubAck(pkid) => ack::PubAck::write_sync(writer, pkid),
            Response::PubRec(pkid) => rec::PubRec::write_sync(writer, pkid),
            Response::PubRel(pkid) => rel::PubRel::write_sync(writer, pkid),
            Response::PubComp(pkid) => comp::PubComp::write_sync(writer, pkid),
        }
    }
}

impl<'a> Display for Publish<'a> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} topic({})", ControlPacketType::Publish, self.topic,)?;

        if let Some(pkid) = self.packet_id {
            write!(f, " {pkid}")?;
        }

        write!(f, " payload({} bytes)", self.payload.len())
    }
}

/// Only the length of the payload is logged.
#[cfg(feature = "defmt")]
impl defmt::Format for Publish<'_> {
    fn format(&self, f: defmt::Formatter<'_>) {
        defmt::write!(
            f,
            "Publish topic({}) {} {} payload({=usize} bytes)",
            self.topic,
            self.qos(),
            self.packet_id,
            self.payload.len()
        );
    }
}

impl<'a> Input<PublishBuilder<'a>> for Publish<'a> {
    type Validated = ();

    fn validate_value(value: &PublishBuilder<'a>) -> Result<Self::Validated, Error> {
        MqttStr::validate_value(value.topic)?;

        validate_topic_name(value.topic)
    }
}

impl<'a> Parsed for Publish<'a> {
    fn validate(&self) -> Result<(), mcutt_core::bytes::Error> {
        // The DUP flag MUST be 0 for QoS 0 messages [MQTT-3.3.1-2]
        if self.qos() == Qos::AtMostOnce && self.fixed.flags().contains(TypeFlags::PUBLISH_DUP) {
            return Err(Error::new(
                ErrorKind::Invalid,
                "PUBLISH QoS 0 with DUP flag",
            ));
        }

        validate_topic_name(self.topic.as_str())
    }
}

impl<'a> Encode<PublishBuilder<'a>> for Publish<'a> {
    fn encode_len(value: &PublishBuilder<'a>) -> Result<usize, Error> {
        let mut len = MqttStr::encode_len(value.topic)?;

        if let Some(pkid) = &value.pkid() {
            let packet_id = PacketId::encode_len(pkid)?;

            len = len
                .checked_add(packet_id)
                .ok_or(Error::new(ErrorKind::Overflow, "PUBLISH encode len"))?;
        }

        len.checked_add(value.payload.len())
            .ok_or(Error::new(ErrorKind::Overflow, "PUBLISH encode len"))
    }

    fn write_sync<W>(writer: &mut W, value: &PublishBuilder<'a>) -> Result<usize, Error>
    where
        W: WriteBytes,
    {
        Self::validate_value(value)?;

        let rem_len = Self::encode_len(value)?;

        let mut written = FixedHeaderBuilder::with_flags(ControlPacketType::Publish, value.flags())
            .remaining_length(rem_len)?
            .write_sync(writer)?;

        // Already validated
        written += Buff::write_sync(writer, value.topic.as_bytes())?;

        if let Some(pkid) = &value.pkid() {
            written += PacketId::write_sync(writer, pkid)?;
        }

        writer.write_bytes(value.payload, "while writing PUBLISH payload")?;

        Ok(written + value.payload.len())
    }
}

impl<'a> Decode<'a> for Publish<'a> {
    type Out = Self;

    fn parse(buff: &'a [u8]) -> Result<(Self::Out, &'a [u8]), Error> {
        let (fixed, rest) = FixedHeaderSlice::parse(buff)?;
        if fixed.packet_type() != ControlPacketType::Publish {
            return Err(mcutt_core::bytes::Error::new(
                mcutt_core::bytes::ErrorKind::Invalid,
                "unexpected packet type",
            ));
        }

        let rem_len = fixed.remaining_length().read_len();

        let (rest, rem) = rest
            .split_at_checked(rem_len)
            .ok_or(Error::new(ErrorKind::NotEnoughSpace, "PUBLISH packet"))?;

        let (topic, rest) = MqttStr::parse(rest)?;

        let (packet_id, rest) = if fixed.flags().publish_qos() != Qos::AtMostOnce {
            PacketId::parse(rest).map(|(v, r)| (Some(v), r))?
        } else {
            (None, rest)
        };

        let this = Self {
            fixed,
            topic,
            packet_id,
            payload: rest,
        };

        this.validate()?;

        Ok((this, rem))
    }
}

#[cfg(test)]
mod tests {

    use pretty_assertions::assert_eq;

    use crate::v3::common::fixed::TypeFlags;
    use crate::v3::publish::builder::PublishQos;
    use mcutt_test::snapshot::{Hexdump, insta_snapshots};

    use super::*;

    #[test]
    fn should_encode_and_decode_publish() {
        let pkid = NonZero::new(10).unwrap();
        let publish =
            PublishBuilder::new("a/b", &[42]).qos(PublishQos::AtLeastOnce { pkid, dup: true });

        let mut buf = Vec::new();

        let len = Publish::write_sync(&mut buf, &publish).unwrap();

        assert_eq!(buf.len(), len);

        let res = Publish::consume(&buf).unwrap();

        assert_eq!(
            res.fixed.flags(),
            TypeFlags::PUBLISH_QOS_1 | TypeFlags::PUBLISH_DUP
        );
        assert_eq!(res.packet_id.map(|p| p.read()), Some(pkid));
        assert_eq!(res.ack(), Some(PublishAck::PubAck(pkid)));
        assert_eq!(res.topic.as_str(), publish.topic);
        assert_eq!(res.payload, publish.payload);

        insta_snapshots!({
            insta::assert_snapshot!(Hexdump(buf));
        });
    }

    #[test]
    fn response_encodes_the_packet() {
        let pkid = NonZero::new(10).unwrap();

        for (response, header) in [
            (Response::PubRec(pkid), 0x50),
            (Response::PubRel(pkid), 0x62),
            (Response::PubComp(pkid), 0x70),
        ] {
            let mut buf = Vec::new();

            let len = Response::write_sync(&mut buf, &response).unwrap();

            assert_eq!(buf, [header, 2, 0, 10]);
            assert_eq!(len, buf.len());
        }
    }

    #[test]
    fn publish_flags_and_pkid_match_qos() {
        let pkid = NonZero::new(10).unwrap();

        for (qos, header, len) in [
            (PublishQos::AtMostOnce, 0x31, 6),
            (PublishQos::AtLeastOnce { pkid, dup: false }, 0x33, 8),
            (PublishQos::ExactlyOnce { pkid, dup: true }, 0x3D, 8),
        ] {
            let publish = PublishBuilder::new("a/b", &[42]).retain().qos(qos);

            let mut buf = Vec::new();
            Publish::write_sync(&mut buf, &publish).unwrap();

            assert_eq!(buf[..2], [header, len]);

            let res = Publish::consume(&buf).unwrap();
            assert_eq!(res.pkid().map(PacketId::read), qos.pkid());
            assert_eq!(res.qos(), qos.level());
        }
    }
}
