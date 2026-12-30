//! Splits the bytes received in packets.

#[cfg(feature = "alloc")]
use alloc::boxed::Box;
#[cfg(feature = "alloc")]
use alloc::vec;

use core::num::NonZero;

use mcutt_core::bytes::{Decode, Error, ErrorKind};
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::common::fixed::remaining_length::RemainingLengthSlice;
use mcutt_packets::v3::common::fixed::{ControlPacketType, FixedHeaderSlice, TypeFlags};
use mcutt_packets::v3::publish::PublishAck;

/// Packet returned by [`FrameBuffer::frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame<'a> {
    /// Bytes of the packet.
    Packet(&'a [u8]),
    /// The packet was bigger than the buffer.
    Skipped(SkippedPublish),
}

/// PUBLISH that was discarded, since it's bigger than the buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SkippedPublish {
    /// Size of the whole packet.
    pub size: usize,
    /// Acknowledgement to send, if it's not QoS 0.
    pub ack: Option<PublishAck>,
}

/// PUBLISH being discarded.
///
/// Only the bytes needed to acknowledge it are kept. They can arrive in different reads.
#[derive(Debug)]
struct Discard {
    /// Size of the whole packet.
    size: usize,
    qos: Qos,
    /// Length of the packet without the fixed header.
    len: usize,
    /// Bytes already discarded, without the fixed header.
    seen: usize,
    topic_len: [u8; 2],
    pkid: [u8; 2],
}

impl Discard {
    /// Parses the fixed header of a packet, returning also its length.
    fn new(buf: &[u8], size: usize) -> Result<(Self, usize), Error> {
        let (fixed, _) = FixedHeaderSlice::parse(buf)?;

        // The other packets can't be ignored
        if fixed.packet_type() != ControlPacketType::Publish {
            return Err(Error::new(ErrorKind::PacketTooBig, "can't be received"));
        }

        let qos = fixed.flags().publish_qos();

        // The DUP flag MUST be 0 for QoS 0 messages [MQTT-3.3.1-2]
        if qos == Qos::AtMostOnce && fixed.flags().contains(TypeFlags::PUBLISH_DUP) {
            return Err(Error::new(
                ErrorKind::Invalid,
                "PUBLISH QoS 0 with DUP flag",
            ));
        }

        let len = fixed.remaining_length().read_len();

        let this = Self {
            size,
            qos,
            len,
            seen: 0,
            topic_len: [0; 2],
            pkid: [0; 2],
        };

        Ok((this, size - len))
    }

    fn is_complete(&self) -> bool {
        self.seen == self.len
    }

    /// Copies the bytes at the offset of the packet, returning `true` when `out` is filled.
    fn copy(out: &mut [u8; 2], offset: usize, seen: usize, bytes: &[u8]) -> bool {
        for (i, out) in out.iter_mut().enumerate() {
            if let Some(byte) = (offset + i).checked_sub(seen).and_then(|i| bytes.get(i)) {
                *out = *byte;
            }
        }

        seen + bytes.len() >= offset + 2
    }

    /// Discards the bytes of this packet, returning how many.
    fn feed(&mut self, bytes: &[u8]) -> Result<usize, Error> {
        let bytes = &bytes[..bytes.len().min(self.len - self.seen)];
        let seen = self.seen;
        self.seen += bytes.len();

        if Self::copy(&mut self.topic_len, 0, seen, bytes) {
            let topic_len = usize::from(u16::from_be_bytes(self.topic_len));
            let pkid = 2 + topic_len;
            let has_pkid = self.qos != Qos::AtMostOnce;

            if topic_len == 0 || pkid + if has_pkid { 2 } else { 0 } > self.len {
                return Err(Error::new(ErrorKind::Invalid, "PUBLISH topic length"));
            }

            if has_pkid && Self::copy(&mut self.pkid, pkid, seen, bytes) {
                self.pkid()?;
            }
        } else if self.is_complete() {
            return Err(Error::new(ErrorKind::Invalid, "PUBLISH without a topic"));
        }

        Ok(bytes.len())
    }

    fn pkid(&self) -> Result<NonZero<u16>, Error> {
        NonZero::new(u16::from_be_bytes(self.pkid))
            .ok_or(Error::new(ErrorKind::Invalid, "packet identifier is zero"))
    }

    /// Returns the packet, it must be complete.
    fn skipped(&self) -> SkippedPublish {
        let ack = self.pkid().ok().and_then(|pkid| match self.qos {
            Qos::AtMostOnce => None,
            Qos::AtLeastOnce => Some(PublishAck::PubAck(pkid)),
            Qos::ExactlyOnce => Some(PublishAck::PubRec(pkid)),
        });

        SkippedPublish {
            size: self.size,
            ack,
        }
    }
}

/// Buffer for the packet being received.
///
/// Read into the slice returned by [`FrameBuffer::unfilled`] and call [`FrameBuffer::advance`],
/// until it returns [`None`]. The packet is then in [`FrameBuffer::frame`], until it's released
/// with [`FrameBuffer::consume`].
///
/// A PUBLISH bigger than the buffer is discarded while it's received, using the same space.
///
/// The type parameter is where the bytes are stored, like a boxed slice or an array.
#[derive(Debug)]
pub struct FrameBuffer<B> {
    buf: B,
    /// Start of the current frame.
    pos: usize,
    /// Length of the current frame, if known.
    frame: Option<usize>,
    /// End of the bytes read.
    filled: usize,
    /// The current packet is bigger than the buffer.
    discard: Option<Discard>,
}

/// Bytes to read for the longest fixed header.
const MIN: usize = 1 + RemainingLengthSlice::MAX_BYTES;

#[cfg(feature = "alloc")]
impl FrameBuffer<Box<[u8]>> {
    /// Allocates a buffer, the capacity is the size of the biggest packet that can be received.
    ///
    /// Returns [`None`] if it can't store a fixed header.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Option<Self> {
        if capacity < MIN {
            return None;
        }

        // TODO: Box::new_uninit_slice
        Self::new(vec![0; capacity].into_boxed_slice())
    }
}

impl<B> FrameBuffer<B>
where
    B: AsRef<[u8]> + AsMut<[u8]>,
{
    /// Uses a buffer, its length is the size of the biggest packet that can be received.
    ///
    /// Returns [`None`] if it can't store a fixed header.
    #[must_use]
    pub fn new(buf: B) -> Option<Self> {
        if buf.as_ref().len() < MIN {
            return None;
        }

        Some(Self {
            buf,
            pos: 0,
            frame: None,
            filled: 0,
            discard: None,
        })
    }

    /// Returns the size of the biggest packet that can be received.
    fn capacity(&self) -> usize {
        self.buf.as_ref().len()
    }

    /// Returns the free space to read into, or [`None`] if the current packet is complete.
    ///
    /// The slice is never empty. It can be longer than the rest of the packet, to read many small
    /// packets at once. They are returned one at a time, after each [`FrameBuffer::consume`].
    ///
    /// # Errors
    ///
    /// If the fixed header is malformed, or the packet is bigger than the buffer and it's not a valid
    /// PUBLISH.
    pub fn unfilled(&mut self) -> Result<Option<&mut [u8]>, Error> {
        if self.frame.is_none() && self.discard.is_none() {
            let capacity = self.capacity();
            self.frame = FixedHeaderSlice::next_frame(self.bytes())?;

            if let Some(size) = self.frame.take_if(|size| *size > capacity) {
                let (discard, header) = Discard::new(self.bytes(), size)?;

                self.discard = Some(discard);
                self.pos += header;
            }
        }

        if let Some(discard) = &mut self.discard {
            self.pos += discard.feed(&self.buf.as_ref()[self.pos..self.filled])?;

            if discard.is_complete() {
                return Ok(None);
            }

            // All the bytes read were discarded
            self.pos = 0;
            self.filled = 0;

            return Ok(Some(self.buf.as_mut()));
        }

        let needed = match self.frame {
            Some(frame) => frame,
            None => MIN,
        };

        if self.filled - self.pos >= needed {
            if self.frame.is_none() {
                return Err(Error::new(ErrorKind::Invalid, "fixed header"));
            }

            return Ok(None);
        }

        // The bytes left are moved only when needed, so at most once for each time the buffer is
        // filled. An empty buffer always starts from the beginning.
        if self.pos == self.filled || self.pos + needed > self.capacity() {
            self.backshift();
        }

        Ok(Some(&mut self.buf.as_mut()[self.filled..]))
    }

    /// Marks the bytes as read into the [`FrameBuffer::unfilled`] slice.
    pub fn advance(&mut self, read: usize) {
        self.filled = self.filled.saturating_add(read).min(self.capacity());
    }

    /// Returns the current packet, after [`FrameBuffer::unfilled`] returned [`None`].
    #[must_use]
    pub fn frame(&self) -> Frame<'_> {
        match &self.discard {
            Some(discard) => Frame::Skipped(discard.skipped()),
            None => Frame::Packet(self.bytes()),
        }
    }

    /// Returns the bytes of the current packet.
    ///
    /// # Errors
    ///
    /// If it was bigger than the buffer.
    pub fn packet(&self) -> Result<&[u8], Error> {
        match self.frame() {
            Frame::Packet(bytes) => Ok(bytes),
            Frame::Skipped(_) => Err(Error::new(ErrorKind::PacketTooBig, "can't be received")),
        }
    }

    /// Returns the bytes read of the current packet.
    ///
    /// The bytes after it are the start of the next one. Before the length of the packet is known,
    /// it returns all the bytes read.
    fn bytes(&self) -> &[u8] {
        let end = self
            .frame
            .map_or(self.filled, |frame| self.filled.min(self.pos + frame));

        &self.buf.as_ref()[self.pos..end]
    }

    /// Releases the current packet, to read the next one.
    ///
    /// It does nothing if the packet is not complete.
    pub fn consume(&mut self) {
        // Its bytes were already released
        self.discard.take_if(|discard| discard.is_complete());

        if let Some(frame) = self.frame
            && self.filled >= self.pos + frame
        {
            self.pos += frame;
            self.frame = None;
        }
    }

    /// Discards all the bytes read, to use the buffer for a new connection.
    pub fn reset(&mut self) {
        self.pos = 0;
        self.frame = None;
        self.filled = 0;
        self.discard = None;
    }

    /// Moves the bytes left to the start of the buffer.
    fn backshift(&mut self) {
        self.buf.as_mut().copy_within(self.pos..self.filled, 0);
        self.filled -= self.pos;
        self.pos = 0;
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use std::vec::Vec;

    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn reset_discards_a_partial_packet() {
        const PINGRESP: [u8; 2] = [0xD0, 0];

        // The start of a small packet, and of a PUBLISH that is too big
        for partial in [&[0x40, 2, 0][..], &[0x30, 100, 0, 1, b'a', 1]] {
            let mut buffer = FrameBuffer::with_capacity(16).unwrap();
            buffer.unfilled().unwrap().unwrap()[..partial.len()].copy_from_slice(partial);
            buffer.advance(partial.len());
            assert!(buffer.unfilled().unwrap().is_some());

            buffer.reset();

            assert_eq!(read_all(&mut buffer, &PINGRESP, 16), [PINGRESP]);
        }
    }

    /// Reads all the packets, with at most `chunk` bytes for each read.
    fn read_all(
        buffer: &mut FrameBuffer<Box<[u8]>>,
        mut input: &[u8],
        chunk: usize,
    ) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();

        loop {
            while let Some(space) = buffer.unfilled().unwrap() {
                assert!(!space.is_empty());

                let read = space.len().min(chunk).min(input.len());
                if read == 0 {
                    return frames;
                }

                let (bytes, rest) = input.split_at(read);
                space[..read].copy_from_slice(bytes);
                input = rest;
                buffer.advance(read);
            }

            frames.push(buffer.packet().unwrap().to_vec());
            buffer.consume();
        }
    }

    #[test]
    fn splits_the_packets() {
        let mut big = vec![0x30, 0xAC, 0x02];
        big.resize(3 + 300, 0x42);

        let packets = [
            vec![0xD0, 0x00],
            vec![0xD0, 0x00],
            vec![0x40, 0x02, 0x00, 0x01],
            big,
            vec![0xD0, 0x00],
        ];
        let input = packets.concat();

        for chunk in [1, 2, 3, 7, 1024] {
            let mut buffer = FrameBuffer::with_capacity(512).unwrap();

            assert_eq!(read_all(&mut buffer, &input, chunk), packets);
        }
    }

    #[test]
    fn packet_as_big_as_the_buffer() {
        let mut packet = vec![0x30, 8];
        packet.resize(10, 0x42);

        let mut buffer = FrameBuffer::with_capacity(10).unwrap();
        assert_eq!(read_all(&mut buffer, &packet, 4), [packet]);

        let mut buffer = FrameBuffer::with_capacity(9).unwrap();
        buffer.unfilled().unwrap().unwrap()[..2].copy_from_slice(&[0x90, 8]);
        buffer.advance(2);
        assert_eq!(
            buffer.unfilled().unwrap_err().kind(),
            ErrorKind::PacketTooBig
        );
    }

    #[test]
    fn consume_keeps_an_incomplete_packet() {
        let packet = [0x40, 0x02, 0x00, 0x01];
        let mut buffer = FrameBuffer::with_capacity(10).unwrap();

        for byte in packet {
            buffer.consume();
            buffer.unfilled().unwrap().unwrap()[0] = byte;
            buffer.advance(1);
        }

        assert!(buffer.unfilled().unwrap().is_none());
        assert_eq!(buffer.packet().unwrap(), packet);

        buffer.consume();
        assert!(buffer.packet().unwrap().is_empty());
    }

    #[test]
    fn many_packets_in_a_single_read() {
        let mut buffer = FrameBuffer::with_capacity(16).unwrap();
        let ack = [0x40, 0x02, 0x00, 0x01];

        // The last packet is split at the end of the buffer
        let input = [&ack[..], &ack, &ack, &[0x40, 0x04, 0x01, 0x02]].concat();
        buffer.unfilled().unwrap().unwrap().copy_from_slice(&input);
        buffer.advance(input.len());

        for _ in 0..3 {
            assert!(buffer.unfilled().unwrap().is_none());
            assert_eq!(buffer.packet().unwrap(), ack);
            buffer.consume();
        }

        // Moved to the start, so there is space for the rest of it
        let space = buffer.unfilled().unwrap().unwrap();
        assert_eq!(space.len(), 12);
        space[..2].copy_from_slice(&[0x03, 0x04]);
        buffer.advance(2);

        assert!(buffer.unfilled().unwrap().is_none());
        assert_eq!(
            buffer.packet().unwrap(),
            [0x40, 0x04, 0x01, 0x02, 0x03, 0x04]
        );
    }

    #[test]
    fn malformed_remaining_length() {
        let mut buffer = FrameBuffer::with_capacity(10).unwrap();

        buffer.unfilled().unwrap().unwrap()[..5].copy_from_slice(&[0x30, 0xFF, 0xFF, 0xFF, 0xFF]);
        buffer.advance(5);

        assert!(buffer.unfilled().is_err());
    }

    #[test]
    fn capacity_for_the_fixed_header() {
        assert!(FrameBuffer::new([0; 4]).is_none());
        assert!(FrameBuffer::new([0; 5]).is_some());
        assert!(FrameBuffer::with_capacity(4).is_none());
        assert!(FrameBuffer::with_capacity(5).is_some());
    }

    /// Creates a PUBLISH with a payload of the length.
    fn publish(header: u8, topic: &str, pkid: Option<u16>, payload: usize) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend(u16::try_from(topic.len()).unwrap().to_be_bytes());
        body.extend(topic.as_bytes());
        body.extend(pkid.iter().flat_map(|pkid| pkid.to_be_bytes()));
        body.resize(body.len() + payload, 0x42);

        let len = body.len();
        let mut packet = vec![
            header,
            0x80 | u8::try_from(len % 128).unwrap(),
            0x80 | u8::try_from(len / 128 % 128).unwrap(),
            u8::try_from(len / 128 / 128).unwrap(),
        ];
        packet.extend(body);

        packet
    }

    #[test]
    fn skips_a_big_publish() {
        let id = NonZero::new(0x0102).unwrap();
        let long = "a".repeat(300);
        let next = [0x40, 0x02, 0x00, 0x01];

        for topic in ["a", "topic/name", &long] {
            for (header, pkid, ack) in [
                (0x30, None, None),
                (0x32, Some(id), Some(PublishAck::PubAck(id))),
                (0x3C, Some(id), Some(PublishAck::PubRec(id))),
            ] {
                let packet = publish(header, topic, pkid.map(NonZero::get), 1000);
                let skipped = SkippedPublish {
                    size: packet.len(),
                    ack,
                };
                let input = [&next[..], &packet, &packet, &next].concat();

                for (chunk, capacity) in [1, 2, 3, 7, 1024]
                    .into_iter()
                    .flat_map(|chunk| [5, 16, 257].map(|capacity| (chunk, capacity)))
                {
                    let mut buffer = FrameBuffer::with_capacity(capacity).unwrap();
                    let mut input = &input[..];

                    for exp in [
                        Frame::Packet(&next),
                        Frame::Skipped(skipped),
                        Frame::Skipped(skipped),
                        Frame::Packet(&next),
                    ] {
                        while let Some(space) = buffer.unfilled().unwrap() {
                            let read = space.len().min(chunk).min(input.len());
                            assert_ne!(read, 0);
                            space[..read].copy_from_slice(&input[..read]);
                            input = &input[read..];
                            buffer.advance(read);
                        }

                        assert_eq!(buffer.frame(), exp);
                        // It's still complete
                        assert!(buffer.unfilled().unwrap().is_none());
                        buffer.consume();
                    }
                }
            }
        }
    }

    #[test]
    fn malformed_big_publish() {
        let mut topic_too_long = publish(0x30, "a", None, 100);
        topic_too_long[4..6].copy_from_slice(&[0x00, 0xFF]);
        // The topic fits, but not the packet identifier
        let mut no_pkid = publish(0x32, "a", None, 100);
        no_pkid[4..6].copy_from_slice(&[0, 100]);

        for packet in [
            publish(0x36, "a", Some(1), 100),
            publish(0x38, "a", None, 100),
            publish(0x32, "a", Some(0), 100),
            publish(0x30, "", None, 100),
            topic_too_long,
            no_pkid,
        ] {
            let mut buffer = FrameBuffer::with_capacity(5).unwrap();
            let mut input = &packet[..];

            let err = loop {
                match buffer.unfilled() {
                    Ok(space) => {
                        let space = space.expect("must not be complete");
                        let read = space.len().min(input.len());
                        assert_ne!(read, 0, "accepted {packet:02x?}");
                        space[..read].copy_from_slice(&input[..read]);
                        input = &input[read..];
                        buffer.advance(read);
                    }
                    Err(err) => break err,
                }
            };
            assert_eq!(err.kind(), ErrorKind::Invalid);
        }
    }
}
