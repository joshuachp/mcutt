//! Handle subscribing to topics through the SUBSCRIBE packet.

use core::fmt::Display;

use crate::v3::common::fixed::ControlPacketType;
use mcutt_core::bytes::{Decode, Encode, Error, ErrorKind, Input, Parsed, WriteBytes};

use self::builder::SubscribeBuilder;
use self::iter::{RawSubscribeCursor, SubscriberCursor};
use self::topic::TopicFilter;

use super::common::fixed::FixedHeaderSlice;
use super::common::fixed::builder::FixedHeaderBuilder;
use super::common::packet_id::PacketId;

pub mod ack;
pub mod builder;
pub mod iter;
pub mod topic;

/// The SUBSCRIBE Packet is sent from the Client to the Server to create one or more Subscriptions.
///
/// Each Subscription registers a Client’s interest in one or more Topics. The Server sends PUBLISH
/// Packets to the Client in order to forward Application Messages that were published to Topics
/// that match these Subscriptions. The SUBSCRIBE Packet also specifies (for each Subscription) the
/// maximum QoS with which the Server can send Application Messages to the Client.
///
/// <https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html#_Toc398718063>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subscribe<'a> {
    pkid: &'a PacketId,
    filters: &'a [u8],
}

impl<'a> Subscribe<'a> {
    /// Return the packet identifier of the subscribe.
    pub fn pkid(&self) -> &PacketId {
        self.pkid
    }

    /// Return an iterator over the filters of the subscribe.
    pub fn filters(&self) -> impl Iterator<Item = TopicFilter<'_>> {
        SubscriberCursor(RawSubscribeCursor {
            bytes: self.filters,
            pos: 0,
        })
    }
}

impl<'a> Display for Subscribe<'a> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} pkid({}) [", ControlPacketType::Subscribe, self.pkid)?;

        let mut iter = self.filters();

        if let Some(i) = iter.next() {
            write!(f, "{i}")?;

            for i in iter {
                write!(f, ", {i}")?;
            }
        }

        write!(f, "]")
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for Subscribe<'_> {
    fn format(&self, f: defmt::Formatter<'_>) {
        defmt::write!(f, "Subscribe {} [", self.pkid);

        for (i, filter) in self.filters().enumerate() {
            if i != 0 {
                defmt::write!(f, ", ");
            }

            defmt::write!(f, "{}", filter);
        }

        defmt::write!(f, "]");
    }
}

impl<'a> Input<SubscribeBuilder<'a>> for Subscribe<'a> {
    type Validated = ();

    fn validate_value(value: &SubscribeBuilder<'a>) -> Result<Self::Validated, Error> {
        if value.filters.is_empty() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "SUBSCRIBE must have at least one topic filter",
            ));
        }

        value
            .filters
            .iter()
            .try_for_each(TopicFilter::validate_value)?;

        Ok(())
    }
}
impl<'a> Parsed for Subscribe<'a> {
    fn validate(&self) -> Result<(), Error> {
        RawSubscribeCursor {
            bytes: self.filters,
            pos: 0,
        }
        .try_for_each(|v| v.map(drop))
    }
}

impl<'a> Encode<SubscribeBuilder<'a>> for Subscribe<'a> {
    fn encode_len(value: &SubscribeBuilder<'a>) -> Result<usize, Error> {
        let len = PacketId::LEN;

        value.filters.iter().try_fold(len, |len, filter| {
            TopicFilter::encode_len(filter).and_then(|topic| {
                topic
                    .checked_add(len)
                    .ok_or(Error::new(ErrorKind::Overflow, "SUBSCRIBE packet len"))
            })
        })
    }

    fn write_sync<W>(writer: &mut W, value: &SubscribeBuilder<'a>) -> Result<usize, Error>
    where
        W: WriteBytes,
    {
        Self::validate_value(value)?;

        let rem_len = Self::encode_len(value)?;

        let mut written = FixedHeaderBuilder::new(ControlPacketType::Subscribe)
            .remaining_length(rem_len)?
            .write_sync(writer)?;

        written += PacketId::write_sync(writer, &value.pkid)?;

        value.filters.iter().try_fold(written, |acc, filter| {
            TopicFilter::write_sync(writer, filter).map(|written| acc + written)
        })
    }
}

impl<'a> Decode<'a> for Subscribe<'a> {
    type Out = Self;

    fn parse(buf: &'a [u8]) -> Result<(Self::Out, &'a [u8]), Error> {
        let (fixed, rest) = FixedHeaderSlice::parse(buf)?;
        if fixed.packet_type() != ControlPacketType::Subscribe {
            return Err(mcutt_core::bytes::Error::new(
                mcutt_core::bytes::ErrorKind::Invalid,
                "unexpected packet type",
            ));
        }

        let rem_len = fixed.remaining_length().read_len();

        let (packet, rest) = rest
            .split_at_checked(rem_len)
            .ok_or(Error::new(ErrorKind::NotEnoughSpace, "SUBSCRIBE packet"))?;

        let (pkid, packet) = PacketId::parse(packet)?;

        let this = Self {
            pkid,
            filters: packet,
        };

        this.validate()?;

        Ok((this, rest))
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZero;

    use pretty_assertions::assert_eq;

    use crate::v3::subscribe::Subscribe;
    use crate::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
    use mcutt_core::bytes::{Decode, Encode, ErrorKind};
    use mcutt_test::snapshot::{Hexdump, insta_snapshots};

    use super::topic::RequestedQos;

    #[test]
    fn subscribe_roundtrip() {
        let pkid = NonZero::try_from(10u16).unwrap();
        let packet = SubscribeBuilder::new(
            pkid,
            &[
                SubscribeFilter {
                    topic: "a/b",
                    qos: RequestedQos::AtLeastOnce,
                },
                SubscribeFilter {
                    topic: "c/d",
                    qos: RequestedQos::ExactlyOnce,
                },
            ],
        );

        let mut buf = Vec::new();

        let written = Subscribe::write_sync(&mut buf, &packet).unwrap();
        assert_eq!(written, buf.len());

        let subscribe = Subscribe::consume(&buf).unwrap();

        assert_eq!(subscribe.pkid.read(), pkid);

        let eq_filters = subscribe.filters().eq(packet.filters.iter().copied());
        assert!(eq_filters);

        insta_snapshots!({
            insta::assert_snapshot!(Hexdump(buf));
        });
    }

    #[test]
    fn subscribe_without_filters_is_rejected() {
        let packet = SubscribeBuilder::new(NonZero::new(10).unwrap(), &[]);

        let mut buf = Vec::new();

        let err = Subscribe::write_sync(&mut buf, &packet).unwrap_err();

        assert_eq!(err.kind(), ErrorKind::Invalid);
        assert!(buf.is_empty());
    }
}
