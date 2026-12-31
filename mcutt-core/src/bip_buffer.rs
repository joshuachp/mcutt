//! Circular buffer where every packet is contiguous.
//!
//! A packet is written in the space [allocated](Producer::allocate) at one end, and it can be read from
//! the other one only after the [commit](Grant::commit). When it doesn't fit after the other packets, it's
//! put at the start of the buffer.
//!
//! The two ends can be used at the same time by different threads, without a lock. It's the design of
//! [The design and implementation of a lock-free ring-buffer][design]: the [`Producer`] is the only one
//! that changes the `write` and `watermark` positions, and the [`Consumer`] the `read` one.
//!
//! ```text
//! In order:                         After the end was reached:
//!
//! [    |#########|        ]         [####|      |########|   ]
//!      read      write                   write  read     watermark
//! ```
//!
//! There are two variants:
//!
//! - [`ArrayBuffer`] has a fixed size and never allocates. It can be in a `static`.
//! - `HeapBuffer` has a size chosen when it's created, with the `alloc` feature.
//!
//! ```
//! use mcutt_core::bip_buffer::ArrayBuffer;
//! use mcutt_core::bytes::WriteBytes;
//!
//! # fn main() -> Result<(), mcutt_core::bytes::Error> {
//! let mut buffer = ArrayBuffer::<16>::new();
//! let (mut producer, mut consumer) = buffer.split();
//!
//! let mut grant = producer.allocate(5).expect("the buffer is empty");
//! grant.write_bytes(b"hello", "greeting")?;
//! grant.commit();
//!
//! assert_eq!(consumer.read(), b"hello");
//! consumer.release(5);
//! # Ok(())
//! # }
//! ```
//!
//! [design]: https://ferrous-systems.com/blog/lock-free-ring-buffer/

#[cfg(feature = "alloc")]
use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::fmt::{self, Debug};
use core::ops::Range;

use crate::bytes::{Error, SliceWriter, WriteBytes};

use self::access::Access;

cfg_select! {
    all(test, loom) => {
        use loom::sync::atomic::{AtomicUsize, Ordering};
    }
    _ => {
        use portable_atomic::{AtomicUsize, Ordering};
    }
}

#[cfg(feature = "alloc")]
cfg_select! {
    all(test, loom) => {
        use loom::sync::Arc;
    }
    target_has_atomic = "ptr" => {
        use alloc::sync::Arc;
    }
    _ => {
        use portable_atomic_util::Arc;
    }
}

#[cfg(not(all(test, loom)))]
mod access {
    use core::ops::Range;

    /// Tells loom which bytes are accessed, it does nothing outside of its tests.
    #[derive(Clone)]
    pub(super) struct Access;

    impl Access {
        pub(super) const fn new(_capacity: usize) -> Self {
            Self
        }

        #[inline]
        pub(super) fn read(&self, _range: Range<usize>) {}

        #[inline]
        pub(super) fn write(&self, _range: Range<usize>) {}
    }
}

#[cfg(all(test, loom))]
mod access {
    use core::ops::Range;

    use loom::cell::UnsafeCell;

    /// Tells loom which bytes are accessed, so it can check that they are synchronized.
    ///
    /// The cells of loom can't be borrowed as a slice, so there is an empty one for each byte.
    #[derive(Clone)]
    pub(super) struct Access(std::sync::Arc<[UnsafeCell<()>]>);

    // SAFETY: the cells have no data, and loom runs only one thread at a time.
    unsafe impl Send for Access {}

    impl Access {
        pub(super) fn new(capacity: usize) -> Self {
            Self((0..capacity).map(|_| UnsafeCell::new(())).collect())
        }

        pub(super) fn read(&self, range: Range<usize>) {
            for cell in &self.0[range] {
                cell.with(|_| ());
            }
        }

        pub(super) fn write(&self, range: Range<usize>) {
            for cell in &self.0[range] {
                cell.with_mut(|_| ());
            }
        }
    }
}

mod sealed {
    use core::cell::UnsafeCell;

    /// Where the bytes are.
    ///
    /// It must always return the same slice, since the unsafe code relies on it.
    pub trait Storage {
        fn cells(&self) -> &[UnsafeCell<u8>];
    }

    /// See [`Handle`](super::Handle), it must always return the same buffer.
    pub trait Reference: Sized {
        type Storage: Storage;

        fn buffer(&self) -> &super::BipBuffer<Self::Storage>;

        /// Returns two references to a new buffer, or [`None`] if the size is fixed.
        fn with_capacity(capacity: usize) -> Option<(Self, Self)>;
    }
}

use self::sealed::{Reference, Storage};

/// Reference to the [`BipBuffer`] owned by each end, it can't be implemented by other types.
///
/// It's `&ArrayBuffer`, or `Arc<HeapBuffer>` with the `alloc` feature. The `Arc` is the one of
/// [portable-atomic-util](https://docs.rs/portable-atomic-util) on the targets where `alloc` doesn't have it.
pub trait Handle: Reference {}

impl<H> Handle for H where H: Reference {}

/// Bytes of an [`ArrayBuffer`].
pub struct Array<const N: usize>([UnsafeCell<u8>; N]);

impl<const N: usize> Storage for Array<N> {
    fn cells(&self) -> &[UnsafeCell<u8>] {
        &self.0
    }
}

/// Bytes of a [`HeapBuffer`].
#[cfg(feature = "alloc")]
pub struct Heap(Box<[UnsafeCell<u8>]>);

#[cfg(feature = "alloc")]
impl Storage for Heap {
    fn cells(&self) -> &[UnsafeCell<u8>] {
        &self.0
    }
}

/// [`BipBuffer`] of `N` bytes, that never allocates.
pub type ArrayBuffer<const N: usize> = BipBuffer<Array<N>>;

/// [`BipBuffer`] with a size chosen when it's created.
#[cfg(feature = "alloc")]
pub type HeapBuffer = BipBuffer<Heap>;

/// Circular buffer where every packet is contiguous, see the [module](self).
pub struct BipBuffer<S> {
    /// First byte to read. Changed only by the consumer.
    read: AtomicUsize,
    /// End of the bytes committed. Changed only by the producer.
    ///
    /// If it's before `read` the bytes continue at the start of the buffer. If they are equal the buffer
    /// is empty, so the producer never reaches `read` after the end of the buffer.
    write: AtomicUsize,
    /// End of the bytes before the ones at the start, valid only if `write` is before `read`.
    ///
    /// Changed only by the producer.
    watermark: AtomicUsize,
    access: Access,
    storage: S,
}

// SAFETY: the bytes are accessed only by the two ends, and there is only one of each. The producer writes
// only the free ones and the consumer reads only the committed ones, see `free` and `committed`.
unsafe impl<S> Sync for BipBuffer<S> where S: Storage + Send {}

// The atomics of loom can't be created in a const
#[cfg(not(all(test, loom)))]
impl<const N: usize> ArrayBuffer<N> {
    /// Creates an empty buffer.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_storage(Array([const { UnsafeCell::new(0) }; N]), N)
    }
}

impl<const N: usize> ArrayBuffer<N> {
    /// Returns the two ends, the bytes left by the previous ones can still be read.
    pub fn split(&mut self) -> (Producer<&Self>, Consumer<&Self>) {
        (Producer(self), Consumer(self))
    }
}

#[cfg(not(all(test, loom)))]
impl<const N: usize> Default for ArrayBuffer<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "alloc")]
impl HeapBuffer {
    /// Allocates an empty buffer.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        // Already zero, so the pages of the memory are used only when they are written
        let cells = Box::<[UnsafeCell<u8>]>::new_zeroed_slice(capacity);

        // SAFETY: zero is a valid value for the bytes.
        Self::with_storage(Heap(unsafe { cells.assume_init() }), capacity)
    }

    /// Returns the two ends, the buffer is freed when both are dropped.
    #[must_use]
    pub fn into_split(self) -> (Producer<Arc<Self>>, Consumer<Arc<Self>>) {
        let buffer = Arc::new(self);

        (Producer(Arc::clone(&buffer)), Consumer(buffer))
    }
}

impl<S> BipBuffer<S> {
    #[cfg(not(all(test, loom)))]
    const fn with_storage(storage: S, capacity: usize) -> Self {
        Self {
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            watermark: AtomicUsize::new(0),
            access: Access::new(capacity),
            storage,
        }
    }

    /// The same as the other one, but the functions of loom are not const.
    #[cfg(all(test, loom))]
    fn with_storage(storage: S, capacity: usize) -> Self {
        Self {
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            watermark: AtomicUsize::new(0),
            access: Access::new(capacity),
            storage,
        }
    }
}

impl<S> BipBuffer<S>
where
    S: Storage,
{
    fn capacity(&self) -> usize {
        self.storage.cells().len()
    }

    /// Returns the start of a contiguous space for the bytes, if there is one.
    ///
    /// Only for the producer. The space is free until it changes `write`, since the consumer can only
    /// free more of it.
    fn free(&self, len: usize) -> Option<usize> {
        // Synchronizes with the consumer, that must have finished to read the bytes it released
        let read = self.read.load(Ordering::Acquire);
        let write = self.write.load(Ordering::Relaxed);

        if write < read {
            // One byte is left, or it would be the same as an empty buffer
            return (len < read - write).then_some(write);
        }

        if len <= self.capacity() - write {
            return Some(write);
        }

        (len < read).then_some(0)
    }

    /// Returns the oldest contiguous bytes that can be read, empty if there are none.
    ///
    /// Only for the consumer. They stay valid until it changes `read`, since the producer never writes
    /// them.
    fn committed(&self) -> Range<usize> {
        // Synchronizes with the producer, that must have written the bytes and the watermark
        let write = self.write.load(Ordering::Acquire);
        let read = self.read.load(Ordering::Relaxed);

        if write >= read {
            return read..write;
        }

        // The producer can't change it until `read` returns to the start
        let watermark = self.watermark.load(Ordering::Relaxed);
        if read < watermark {
            read..watermark
        } else {
            0..write
        }
    }

    /// Returns the pointer to a byte, valid for all the ones after it.
    fn pointer(&self, start: usize) -> *mut u8 {
        let cells: *const [UnsafeCell<u8>] = &raw const self.storage.cells()[start..];

        UnsafeCell::raw_get(cells.cast())
    }
}

impl<S> Reference for &BipBuffer<S>
where
    S: Storage,
{
    type Storage = S;

    fn buffer(&self) -> &BipBuffer<S> {
        self
    }

    fn with_capacity(_capacity: usize) -> Option<(Self, Self)> {
        None
    }
}

#[cfg(feature = "alloc")]
impl Reference for Arc<HeapBuffer> {
    type Storage = Heap;

    fn buffer(&self) -> &HeapBuffer {
        self
    }

    fn with_capacity(capacity: usize) -> Option<(Self, Self)> {
        let buffer = Arc::new(HeapBuffer::with_capacity(capacity));

        Some((Arc::clone(&buffer), buffer))
    }
}

/// End of a [`BipBuffer`] where the packets are written.
pub struct Producer<H>(H);

impl<H> Producer<H>
where
    H: Handle,
{
    /// Returns the size of the buffer.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.0.buffer().capacity()
    }

    /// Returns `true` if there is contiguous space for the bytes.
    ///
    /// A packet of at most half of the capacity always fits when the buffer is empty. A bigger one could
    /// need a [reset](Producer::reset).
    #[must_use]
    pub fn fits(&self, len: usize) -> bool {
        self.0.buffer().free(len).is_some()
    }

    /// Allocates contiguous space for a packet, or returns [`None`] if there isn't any.
    ///
    /// Nothing can be read until the [`Grant`] is committed.
    pub fn allocate(&mut self, len: usize) -> Option<Grant<'_>> {
        let buffer = self.0.buffer();
        let start = buffer.free(len)?;

        Some(Grant {
            space: buffer.pointer(start),
            len,
            written: 0,
            start,
            write: &buffer.write,
            watermark: &buffer.watermark,
            access: buffer.access.clone(),
        })
    }

    /// Discards all the bytes and starts again from the beginning of the buffer.
    ///
    /// A packet as big as the whole buffer fits after it.
    ///
    /// # Panics
    ///
    /// If the consumer is of another buffer.
    pub fn reset(&mut self, consumer: &mut Consumer<H>) {
        let buffer = self.0.buffer();
        assert!(
            core::ptr::eq(buffer, consumer.0.buffer()),
            "the two ends must be of the same buffer"
        );

        // Both ends are borrowed, so no other thread is using the positions
        buffer.read.store(0, Ordering::Release);
        buffer.write.store(0, Ordering::Release);
    }

    /// Replaces the buffer with an empty one of another size, discarding all the bytes.
    ///
    /// Returns `false` for an [`ArrayBuffer`], that is not changed since its size is fixed.
    pub fn resize(&mut self, consumer: &mut Consumer<H>, capacity: usize) -> bool {
        let Some((producer, new)) = H::with_capacity(capacity) else {
            return false;
        };

        self.0 = producer;
        consumer.0 = new;

        true
    }
}

/// Space allocated for a packet by [`Producer::allocate`].
///
/// The packet is written with [`WriteBytes`]. If it's dropped without a [commit](Grant::commit) the space is
/// free again, for example because the packet is not valid.
#[must_use = "nothing is added to the buffer without a commit"]
pub struct Grant<'a> {
    /// Free bytes of the buffer, valid for `len`.
    ///
    /// It's not a reference, since the consumer can already read them before [`Grant::commit`] returns.
    space: *mut u8,
    len: usize,
    written: usize,
    start: usize,
    write: &'a AtomicUsize,
    watermark: &'a AtomicUsize,
    access: Access,
}

impl Grant<'_> {
    /// Returns how many bytes were written.
    #[must_use]
    pub fn written(&self) -> usize {
        self.written
    }

    /// Adds the bytes written to the ones that can be read, returning how many they are.
    ///
    /// The space not used is free again.
    pub fn commit(self) -> usize {
        if self.written == 0 {
            return 0;
        }

        let write = self.write.load(Ordering::Relaxed);
        if self.start != write {
            // The packet is at the start of the buffer, the other bytes must be read before it
            self.watermark.store(write, Ordering::Relaxed);
        }

        // Synchronizes with the consumer, for the bytes and the watermark
        self.write
            .store(self.start + self.written, Ordering::Release);

        self.written
    }
}

impl WriteBytes for Grant<'_> {
    /// It's an error with [`ErrorKind::NotEnoughSpace`](crate::bytes::ErrorKind::NotEnoughSpace) if the bytes don't fit, and none is written.
    fn write_bytes(&mut self, bytes: &[u8], context: &'static str) -> Result<(), Error> {
        self.access.write(self.start..self.start + self.len);

        // SAFETY: the bytes are inside the buffer and initialized. They are free, so the consumer doesn't
        // read them before the commit. The grant borrows the only producer, so there isn't another one.
        let space = unsafe { core::slice::from_raw_parts_mut(self.space, self.len) };

        SliceWriter::new(&mut space[self.written..]).write_bytes(bytes, context)?;

        self.written += bytes.len();

        Ok(())
    }
}

/// End of a [`BipBuffer`] where the packets are read.
pub struct Consumer<H>(H);

impl<H> Consumer<H>
where
    H: Handle,
{
    /// Returns the oldest contiguous bytes, without removing them.
    ///
    /// It's empty only if there is nothing to read. There could be more bytes after these ones are
    /// [released](Consumer::release).
    #[must_use]
    pub fn read(&self) -> &[u8] {
        let buffer = self.0.buffer();
        let range = buffer.committed();
        buffer.access.read(range.clone());

        // SAFETY: the bytes are inside the buffer and initialized. They are committed, so the producer
        // doesn't write them before they are released, which needs a mutable borrow of the only consumer.
        unsafe { core::slice::from_raw_parts(buffer.pointer(range.start), range.len()) }
    }

    /// Frees the first bytes returned by [`Consumer::read`], at most all of them.
    pub fn release(&mut self, len: usize) {
        let buffer = self.0.buffer();
        let range = buffer.committed();
        let mut read = range.start + len.min(range.len());
        // The slice returned by `read` could be used until now
        buffer.access.read(range.start..read);

        // The bytes at the end are finished, so the producer can use that space immediately
        if buffer.write.load(Ordering::Acquire) < read
            && buffer.watermark.load(Ordering::Relaxed) == read
        {
            read = 0;
        }

        // Synchronizes with the producer, that can write the bytes after it
        buffer.read.store(read, Ordering::Release);
    }
}

impl<S> Debug for BipBuffer<S>
where
    S: Storage,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BipBuffer")
            .field("capacity", &self.capacity())
            .field("read", &self.read)
            .field("write", &self.write)
            .field("watermark", &self.watermark)
            .finish_non_exhaustive()
    }
}

impl<const N: usize> Debug for Array<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Array").finish_non_exhaustive()
    }
}

#[cfg(feature = "alloc")]
impl Debug for Heap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Heap").finish_non_exhaustive()
    }
}

impl<H> Debug for Producer<H>
where
    H: Handle,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Producer").field(self.0.buffer()).finish()
    }
}

impl<H> Debug for Consumer<H>
where
    H: Handle,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Consumer").field(self.0.buffer()).finish()
    }
}

impl Debug for Grant<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grant")
            .field("len", &self.len)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

#[cfg(all(test, loom, feature = "std"))]
mod loom_tests;

#[cfg(all(test, not(loom), feature = "std"))]
mod tests {
    use std::collections::VecDeque;
    use std::vec::Vec;

    use pretty_assertions::assert_eq;

    use super::*;
    use crate::bytes::ErrorKind;

    /// Adds a packet, returning whether there was space.
    fn push<H: Handle>(producer: &mut Producer<H>, bytes: &[u8]) -> bool {
        let fits = producer.fits(bytes.len());

        let Some(mut grant) = producer.allocate(bytes.len()) else {
            // The opposite can happen, if the consumer released some bytes in the meantime
            assert!(!fits);

            return false;
        };

        grant.write_bytes(bytes, "packet").unwrap();
        assert_eq!(grant.commit(), bytes.len());

        true
    }

    /// Calls the function with both the variants, of the same size.
    macro_rules! for_each_variant {
        ($size:literal, $test:ident) => {{
            let mut buffer = ArrayBuffer::<$size>::new();
            let (producer, consumer) = buffer.split();
            $test(producer, consumer);

            let (producer, consumer) = HeapBuffer::with_capacity($size).into_split();
            $test(producer, consumer);
        }};
    }

    #[test]
    fn packets_are_contiguous() {
        fn test<H: Handle>(mut producer: Producer<H>, mut consumer: Consumer<H>) {
            assert_eq!(producer.capacity(), 8);
            assert_eq!(consumer.read(), b"");

            assert!(push(&mut producer, b"abc"));
            assert!(push(&mut producer, b"def"));
            assert_eq!(consumer.read(), b"abcdef");

            // Only two bytes at the end, and none at the start
            assert!(!push(&mut producer, b"ghi"));
            consumer.release(3);
            // The one before `read` must stay free
            assert!(!push(&mut producer, b"ghi"));
            consumer.release(1);
            assert!(push(&mut producer, b"ghi"));

            assert_eq!(consumer.read(), b"ef");
            // Not after the ones at the end anymore
            assert!(!push(&mut producer, b"j"));
            consumer.release(2);
            assert_eq!(consumer.read(), b"ghi");
            assert!(push(&mut producer, b"jkl"));
            assert_eq!(consumer.read(), b"ghijkl");

            // More than all of them
            consumer.release(100);
            assert_eq!(consumer.read(), b"");
        }

        for_each_variant!(8, test);
    }

    #[test]
    fn exact_fit() {
        fn test<H: Handle>(mut producer: Producer<H>, mut consumer: Consumer<H>) {
            assert!(push(&mut producer, b"12345678"));
            assert!(!push(&mut producer, b"9"));
            assert_eq!(consumer.read(), b"12345678");

            consumer.release(8);
            assert_eq!(consumer.read(), b"");
            assert!(push(&mut producer, b"9"));
            assert_eq!(consumer.read(), b"9");
        }

        for_each_variant!(8, test);
    }

    #[test]
    fn only_the_bytes_committed_are_added() {
        fn test<H: Handle>(mut producer: Producer<H>, consumer: Consumer<H>) {
            let mut grant = producer.allocate(4).unwrap();
            grant.write_bytes(b"lost", "packet").unwrap();
            drop(grant);
            assert_eq!(consumer.read(), b"");

            assert_eq!(producer.allocate(4).unwrap().commit(), 0);
            assert_eq!(consumer.read(), b"");

            let mut grant = producer.allocate(4).unwrap();
            grant.write_bytes(b"ab", "packet").unwrap();
            let err = grant.write_bytes(b"cde", "packet").unwrap_err();
            assert_eq!(err.kind(), ErrorKind::NotEnoughSpace);
            assert_eq!(grant.commit(), 2);

            assert!(push(&mut producer, b"c"));
            assert_eq!(consumer.read(), b"abc");
        }

        for_each_variant!(8, test);
    }

    /// The biggest packet fits in an empty buffer of twice its size, whatever the position.
    #[test]
    fn half_of_the_buffer_always_fits_when_empty() {
        fn test<H: Handle>(mut producer: Producer<H>, mut consumer: Consumer<H>) {
            for position in 0..=16 {
                producer.reset(&mut consumer);
                for _ in 0..position {
                    assert!(push(&mut producer, b"x"));
                    consumer.release(1);
                }

                assert!(push(&mut producer, b"12345678"), "{position}");
                assert_eq!(consumer.read(), b"12345678");
            }
        }

        for_each_variant!(16, test);
    }

    #[test]
    fn whole_buffer_fits_after_a_reset() {
        fn test<H: Handle>(mut producer: Producer<H>, mut consumer: Consumer<H>) {
            assert!(push(&mut producer, b"abcde"));
            consumer.release(5);
            assert!(!push(&mut producer, b"12345678"));

            // Also with some bytes left on both sides
            assert!(push(&mut producer, b"fgh"));
            assert!(push(&mut producer, b"ijk"));
            producer.reset(&mut consumer);
            assert_eq!(consumer.read(), b"");

            assert!(push(&mut producer, b"12345678"));
            assert_eq!(consumer.read(), b"12345678");
        }

        for_each_variant!(8, test);
    }

    #[test]
    #[should_panic(expected = "the two ends must be of the same buffer")]
    fn reset_with_another_buffer() {
        let (mut producer, _) = HeapBuffer::with_capacity(8).into_split();
        let (_, mut consumer) = HeapBuffer::with_capacity(8).into_split();

        producer.reset(&mut consumer);
    }

    #[test]
    fn resize() {
        let (mut producer, mut consumer) = HeapBuffer::with_capacity(2).into_split();
        assert!(push(&mut producer, b"a"));
        assert!(producer.resize(&mut consumer, 4));
        assert_eq!(consumer.read(), b"");
        assert!(push(&mut producer, b"abcd"));
        assert_eq!(consumer.read(), b"abcd");

        let mut buffer = ArrayBuffer::<2>::new();
        let (mut producer, mut consumer) = buffer.split();
        assert!(push(&mut producer, b"a"));
        assert!(!producer.resize(&mut consumer, 4));
        assert_eq!(consumer.read(), b"a");
    }

    #[test]
    fn split_again() {
        let mut buffer = ArrayBuffer::<8>::new();

        let (mut producer, _) = buffer.split();
        assert!(push(&mut producer, b"abc"));

        let (mut producer, mut consumer) = buffer.split();
        assert!(push(&mut producer, b"def"));
        assert_eq!(consumer.read(), b"abcdef");
        consumer.release(6);
    }

    #[test]
    fn without_space() {
        fn test<H: Handle>(mut producer: Producer<H>, mut consumer: Consumer<H>) {
            assert!(!push(&mut producer, b"a"));
            assert!(push(&mut producer, b""));
            assert_eq!(consumer.read(), b"");
            consumer.release(1);
        }

        for_each_variant!(0, test);
    }

    /// Different sizes, always the same ones.
    fn sizes(seed: u64, max: usize) -> impl Iterator<Item = usize> {
        let mut state = seed;

        core::iter::repeat_with(move || {
            // Xorshift
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;

            usize::try_from(state % (max as u64 + 1)).unwrap()
        })
    }

    #[test]
    fn same_bytes_of_a_queue() {
        fn test<H: Handle>(mut producer: Producer<H>, mut consumer: Consumer<H>) {
            let steps = if cfg!(miri) { 500 } else { 100_000 };
            let mut expected = VecDeque::new();
            let mut next = 0_u8;
            let mut pushed = 0;

            let sizes = sizes(0x2545_F491_4F6C_DD1D, 20).zip(sizes(0x9E37_79B9_7F4A_7C15, 25));
            for (push_len, release_len) in sizes.take(steps) {
                let packet: Vec<u8> = (0..push_len)
                    .map(|i| next.wrapping_add(u8::try_from(i).unwrap()))
                    .collect();
                if push(&mut producer, &packet) {
                    next = next.wrapping_add(u8::try_from(push_len).unwrap());
                    expected.extend(packet);
                    pushed += 1;
                }

                let read = consumer.read();
                assert_eq!(read.is_empty(), expected.is_empty());
                assert!(read.iter().eq(expected.iter().take(read.len())));

                let len = release_len.min(read.len());
                consumer.release(len);
                expected.drain(..len);
            }

            assert!(pushed > steps / 2, "{pushed}");
        }

        for_each_variant!(64, test);
    }

    /// The bytes arrive in order while the two ends are used at the same time.
    #[test]
    fn two_threads() {
        static BUFFER: std::sync::Mutex<ArrayBuffer<64>> =
            std::sync::Mutex::new(ArrayBuffer::new());

        fn test<H: Handle + Send>(mut producer: Producer<H>, mut consumer: Consumer<H>) {
            let total = if cfg!(miri) { 1_000 } else { 1_000_000 };

            std::thread::scope(|scope| {
                let mut sender = Some(scope.spawn(move || {
                    let mut sent = 0_usize;

                    for len in sizes(0x2545_F491_4F6C_DD1D, 32) {
                        let packet: Vec<u8> = (sent..total)
                            .take(len)
                            .map(|i| u8::try_from(i % 251).unwrap())
                            .collect();
                        while !push(&mut producer, &packet) {
                            std::thread::yield_now();
                        }

                        sent += packet.len();
                        if sent == total {
                            break;
                        }
                    }
                }));

                let mut received = 0;
                for len in sizes(0x9E37_79B9_7F4A_7C15, 40) {
                    // Joining it also synchronizes the threads, so all the bytes can be read
                    if let Some(sender) = sender.take_if(|sender| sender.is_finished()) {
                        sender.join().unwrap();
                    }

                    let read = consumer.read();
                    if read.is_empty() {
                        assert!(sender.is_some(), "received only {received} bytes");
                        std::thread::yield_now();
                    }

                    let len = len.min(read.len());
                    for byte in &read[..len] {
                        assert_eq!(usize::from(*byte), received % 251);
                        received += 1;
                    }
                    consumer.release(len);

                    if received == total {
                        break;
                    }
                }
                assert_eq!(consumer.read(), b"");
            });
        }

        let mut buffer = BUFFER.lock().unwrap();
        let (producer, consumer) = buffer.split();
        test(producer, consumer);

        let (producer, consumer) = HeapBuffer::with_capacity(64).into_split();
        test(producer, consumer);
    }
}
