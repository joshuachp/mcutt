//! Splits the bytes received in packets.

use alloc::boxed::Box;
use alloc::vec;

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_packets::v3::common::fixed::FixedHeaderSlice;
use mcutt_packets::v3::common::fixed::remaining_length::RemainingLengthSlice;

/// Buffer for the packet being received.
///
/// Read into the slice returned by [`FrameBuffer::unfilled`] and call [`FrameBuffer::advance`],
/// until it returns [`None`]. The packet is then in [`FrameBuffer::frame`], until it's released
/// with [`FrameBuffer::consume`].
#[derive(Debug)]
pub struct FrameBuffer {
    buf: Box<[u8]>,
    /// Start of the current frame.
    pos: usize,
    /// Length of the current frame, if known.
    frame: Option<usize>,
    /// End of the bytes read.
    filled: usize,
}

impl FrameBuffer {
    /// Bytes to read for the longest fixed header.
    const MIN: usize = 1 + RemainingLengthSlice::MAX_BYTES;

    /// Capacity of the [`Default`] buffer.
    pub const DEFAULT_CAPACITY: usize = 8 * 1024;

    /// Creates a buffer, the capacity is the size of the biggest packet that can be received.
    ///
    /// Returns [`None`] if it can't store a fixed header.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Option<Self> {
        if capacity < Self::MIN {
            return None;
        }

        Some(Self {
            // TODO: Box::new_uninit_slice
            buf: vec![0; capacity].into_boxed_slice(),
            pos: 0,
            frame: None,
            filled: 0,
        })
    }

    /// Returns the free space to read into, or [`None`] if the current packet is complete.
    ///
    /// The slice is never empty. It can be longer than the rest of the packet, to read many small
    /// packets at once. They are returned one at a time, after each [`FrameBuffer::consume`].
    ///
    /// # Errors
    ///
    /// If the fixed header is malformed or the packet is bigger than the buffer.
    pub fn unfilled(&mut self) -> Result<Option<&mut [u8]>, Error> {
        if self.frame.is_none() {
            self.frame = FixedHeaderSlice::next_frame(self.frame())?;
        }

        let needed = match self.frame {
            Some(frame) if frame > self.buf.len() => {
                return Err(Error::new(ErrorKind::OutOfRange, "payload is too big"));
            }
            Some(frame) => frame,
            None => Self::MIN,
        };

        if self.filled - self.pos >= needed {
            if self.frame.is_none() {
                return Err(Error::new(ErrorKind::Invalid, "fixed header"));
            }

            return Ok(None);
        }

        // The bytes left are moved only when needed, so at most once for each time the buffer is
        // filled. An empty buffer always starts from the beginning.
        if self.pos == self.filled || self.pos + needed > self.buf.len() {
            self.backshift();
        }

        Ok(Some(&mut self.buf[self.filled..]))
    }

    /// Marks the bytes as read into the [`FrameBuffer::unfilled`] slice.
    pub fn advance(&mut self, read: usize) {
        self.filled = self.filled.saturating_add(read).min(self.buf.len());
    }

    /// Returns the bytes read of the current packet.
    ///
    /// The bytes after it are the start of the next one. Before the length of the packet is known,
    /// it returns all the bytes read.
    #[must_use]
    pub fn frame(&self) -> &[u8] {
        let end = self
            .frame
            .map_or(self.filled, |frame| self.filled.min(self.pos + frame));

        &self.buf[self.pos..end]
    }

    /// Releases the current packet, to read the next one.
    ///
    /// It does nothing if the packet is not complete.
    pub fn consume(&mut self) {
        if let Some(frame) = self.frame
            && self.filled >= self.pos + frame
        {
            self.pos += frame;
            self.frame = None;
        }
    }

    /// Moves the bytes left to the start of the buffer.
    fn backshift(&mut self) {
        self.buf.copy_within(self.pos..self.filled, 0);
        self.filled -= self.pos;
        self.pos = 0;
    }
}

impl Default for FrameBuffer {
    fn default() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
            .expect("the default capacity is greater than the fixed header")
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use pretty_assertions::assert_eq;

    use super::*;

    /// Reads all the packets, with at most `chunk` bytes for each read.
    fn read_all(buffer: &mut FrameBuffer, mut input: &[u8], chunk: usize) -> Vec<Vec<u8>> {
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

            frames.push(buffer.frame().to_vec());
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
        buffer.unfilled().unwrap().unwrap()[..2].copy_from_slice(&[0x30, 8]);
        buffer.advance(2);
        assert_eq!(buffer.unfilled().unwrap_err().kind(), ErrorKind::OutOfRange);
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
        assert_eq!(buffer.frame(), packet);

        buffer.consume();
        assert!(buffer.frame().is_empty());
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
            assert_eq!(buffer.frame(), ack);
            buffer.consume();
        }

        // Moved to the start, so there is space for the rest of it
        let space = buffer.unfilled().unwrap().unwrap();
        assert_eq!(space.len(), 12);
        space[..2].copy_from_slice(&[0x03, 0x04]);
        buffer.advance(2);

        assert!(buffer.unfilled().unwrap().is_none());
        assert_eq!(buffer.frame(), [0x40, 0x04, 0x01, 0x02, 0x03, 0x04]);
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
        assert!(FrameBuffer::with_capacity(4).is_none());
        assert!(FrameBuffer::with_capacity(5).is_some());
    }
}
