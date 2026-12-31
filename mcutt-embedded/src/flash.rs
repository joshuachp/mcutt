//! Store on a NOR flash, to keep the packets after a restart.
//!
//! The packets are records of a map of [`sequential_storage`], that only appends and erases a page when it's
//! full. Each change is a single record, so it's either stored or not if the power is lost.
//!
//! - The [`Index`] has the state of all the identifiers in RAM, without the messages.
//! - The [`Records`] are on the flash, their operations are async. The [`Store`] is not, so it uses only the
//!   [`Blocking`] flashes, that are always ready.

use core::cell::RefCell;
use core::fmt::{Debug, Display};
use core::num::NonZero;
use core::ops::Range;

use embassy_futures::block_on;
use embedded_storage::nor_flash::{ErrorType, NorFlash, ReadNorFlash};
use embedded_storage_async::nor_flash::{
    NorFlash as AsyncNorFlash, ReadNorFlash as AsyncReadNorFlash,
};
use heapless::{Deque, String, Vec};
use mcutt_core::bytes::{Error, ErrorKind, SliceWriter, WriteBytes};
use mcutt_core::logging::error;
use mcutt_store::{EntryRef, EntryState, PublishRef, Store, StoredQos};
use sequential_storage::cache::Cache;
use sequential_storage::cache::key_pointers::ArrayKeyPointers;
use sequential_storage::cache::page_pointers::ArrayPagePointers;
use sequential_storage::cache::page_states::CalculatedPageStates;
use sequential_storage::map::{MapConfig, MapStorage, SerializationError, Value};

use crate::BoundedStore;
use crate::macros::impl_debug;

/// Version of the records, it's stored with them.
const VERSION: u8 = 1;

/// Longest client id that can be stored, in bytes.
const MAX_CLIENT_ID: usize = 64;

/// Biggest word of a flash supported by [`sequential_storage`].
const MAX_WORD: usize = 32;

/// Pages with the position of their free space in RAM, the other ones are scanned for each record written.
const CACHED_PAGES: usize = 16;

/// Key of a record.
type Key = [u8; 3];

const KEY_VERSION: Key = [1, 0, 0];
const KEY_SESSION: Key = [2, 0, 0];
const KEY_RECEIVED: Key = [3, 0, 0];

fn packet_key(pkid: NonZero<u16>) -> Key {
    let [low, high] = pkid.get().to_le_bytes();

    [0, low, high]
}

// First byte of a record
const KIND_VERSION: u8 = 0;
const KIND_NO_SESSION: u8 = 1;
const KIND_SESSION: u8 = 2;
const KIND_RECEIVED: u8 = 3;
const KIND_EMPTY: u8 = 4;
const KIND_PUBLISH: u8 = 5;
const KIND_PUBREL: u8 = 6;

const FLAG_QOS2: u8 = 1;
const FLAG_RETAIN: u8 = 1 << 1;

/// Bytes of a PUBLISH record that are not the topic and the payload: the key, the kind, the position, the
/// flags and the length of the topic.
const PUBLISH_OVERHEAD: usize = size_of::<Key>() + 1 + 8 + 1 + 2;

const VERSION_LEN: usize = size_of::<Key>() + 2;

/// Length of the biggest session record.
const SESSION_LEN: usize = size_of::<Key>() + 1 + MAX_CLIENT_ID;

/// Length of the biggest record of the identifiers received.
const fn received_len(received: usize) -> usize {
    size_of::<Key>() + 1 + 2 * received
}

/// Same as [`PUBLISH_OVERHEAD`] for a PUBLISH packet: the shortest fixed header, the length of the topic and the
/// identifier.
const PACKET_OVERHEAD: usize = 2 + 2 + 2;

/// Content of a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record<'a> {
    Version(u8),
    Session(Option<&'a str>),
    /// The identifiers in little endian.
    Received(&'a [[u8; 2]]),
    /// The packet was removed.
    Empty {
        seq: u64,
    },
    Publish {
        seq: u64,
        publish: PublishRef<'a>,
    },
    PubRel {
        seq: u64,
    },
}

/// Copies the parts of a record, returning its length.
fn write_all(buffer: &mut [u8], parts: &[&[u8]]) -> Result<usize, SerializationError> {
    let mut writer = SliceWriter::new(buffer);

    for part in parts {
        writer
            .write_bytes(part, "record")
            .map_err(|_| SerializationError::BufferTooSmall)?;
    }

    Ok(writer.written())
}

impl<'a> Value<'a> for Record<'a> {
    fn serialize_into(&self, buffer: &mut [u8]) -> Result<usize, SerializationError> {
        match self {
            Record::Version(version) => write_all(buffer, &[&[KIND_VERSION, *version]]),
            Record::Session(None) => write_all(buffer, &[&[KIND_NO_SESSION]]),
            Record::Session(Some(id)) => write_all(buffer, &[&[KIND_SESSION], id.as_bytes()]),
            Record::Received(pkids) => write_all(buffer, &[&[KIND_RECEIVED], pkids.as_flattened()]),
            Record::Empty { seq } => write_all(buffer, &[&[KIND_EMPTY], &seq.to_le_bytes()]),
            Record::PubRel { seq } => write_all(buffer, &[&[KIND_PUBREL], &seq.to_le_bytes()]),
            Record::Publish { seq, publish } => {
                let mut flags = 0;
                if publish.qos == StoredQos::ExactlyOnce {
                    flags |= FLAG_QOS2;
                }
                if publish.retain {
                    flags |= FLAG_RETAIN;
                }
                let topic_len = u16::try_from(publish.topic.len())
                    .map_err(|_| SerializationError::InvalidData)?;

                write_all(
                    buffer,
                    &[
                        &[KIND_PUBLISH],
                        &seq.to_le_bytes(),
                        &[flags],
                        &topic_len.to_le_bytes(),
                        publish.topic.as_bytes(),
                        publish.payload,
                    ],
                )
            }
        }
    }

    fn deserialize_from(buffer: &'a [u8]) -> Result<(Self, usize), SerializationError> {
        parse(buffer)
            .map(|record| (record, buffer.len()))
            .ok_or(SerializationError::InvalidFormat)
    }
}

/// Splits the position in the order of the packets from the rest of a record.
fn split_seq(record: &[u8]) -> Option<(u64, &[u8])> {
    let (seq, rest) = record.split_first_chunk()?;

    Some((u64::from_le_bytes(*seq), rest))
}

/// Parses a whole record, or returns [`None`] if it's not valid.
fn parse(buffer: &[u8]) -> Option<Record<'_>> {
    let (kind, rest) = buffer.split_first()?;

    Some(match *kind {
        KIND_VERSION => Record::Version(*rest.first()?),
        KIND_NO_SESSION => Record::Session(None),
        KIND_SESSION => Record::Session(Some(str::from_utf8(rest).ok()?)),
        KIND_RECEIVED => {
            let (pkids, []) = rest.as_chunks() else {
                return None;
            };

            Record::Received(pkids)
        }
        KIND_EMPTY => Record::Empty {
            seq: split_seq(rest)?.0,
        },
        KIND_PUBREL => Record::PubRel {
            seq: split_seq(rest)?.0,
        },
        KIND_PUBLISH => {
            let (seq, rest) = split_seq(rest)?;
            let (flags, rest) = rest.split_first()?;
            let (topic_len, rest) = rest.split_first_chunk()?;
            let topic_len = u16::from_le_bytes(*topic_len);
            let (topic, payload) = rest.split_at_checked(topic_len.into())?;

            let publish = PublishRef {
                topic: str::from_utf8(topic).ok()?,
                payload,
                qos: if flags & FLAG_QOS2 == 0 {
                    StoredQos::AtLeastOnce
                } else {
                    StoredQos::ExactlyOnce
                },
                retain: flags & FLAG_RETAIN != 0,
            };

            Record::Publish { seq, publish }
        }
        _ => return None,
    })
}

/// Error returned when a [`FlashStore`] can't be opened.
///
/// The type parameter is the error of the flash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
#[non_exhaustive]
pub enum FlashError<E> {
    /// The flash failed.
    Flash(E),
    /// The range is not in the flash, or it's not made of at least two whole pages.
    Range,
    /// The range is too small for all the packets, see [`FlashStore::open`].
    TooSmall,
    /// The content was written by a version of the store that is not supported.
    Version(u8),
    /// The content is not valid, or it doesn't fit in the sizes of the store.
    ///
    /// Use [`FlashStore::format`] to discard it.
    Invalid,
}

impl<E> Display for FlashError<E>
where
    E: Debug,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FlashError::Flash(error) => write!(f, "the flash failed: {error:?}"),
            FlashError::Range => write!(f, "invalid range of the flash for the store"),
            FlashError::TooSmall => write!(f, "the range of the flash is too small for the store"),
            FlashError::Version(version) => {
                write!(f, "unsupported version {version} of the flash store")
            }
            FlashError::Invalid => write!(f, "invalid content of the flash store"),
        }
    }
}

impl<E> core::error::Error for FlashError<E> where E: Debug {}

type MapError<E> = sequential_storage::Error<E>;

impl<E> From<MapError<E>> for FlashError<E> {
    fn from(error: MapError<E>) -> Self {
        match error {
            MapError::Storage { value, .. } => FlashError::Flash(value),
            MapError::FullStorage | MapError::ItemTooBig => FlashError::TooSmall,
            _ => FlashError::Invalid,
        }
    }
}

/// Converts the error of an operation, logging the reason.
fn failed<E>(msg: &'static str) -> impl FnOnce(MapError<E>) -> Error {
    move |error| {
        let reason = match error {
            MapError::Storage { .. } => "the flash failed",
            MapError::FullStorage => "no space left",
            MapError::Corrupted { .. } => "corrupted",
            _ => "invalid record",
        };
        error!("{}: {}", msg, reason);

        Error::new(ErrorKind::Store, msg)
    }
}

/// Flash without async operations, its futures are always ready.
struct Blocking<F>(F);

impl<F> ErrorType for Blocking<F>
where
    F: ErrorType,
{
    type Error = F::Error;
}

impl<F> AsyncReadNorFlash for Blocking<F>
where
    F: ReadNorFlash,
{
    const READ_SIZE: usize = F::READ_SIZE;

    async fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), F::Error> {
        self.0.read(offset, bytes)
    }

    fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

impl<F> AsyncNorFlash for Blocking<F>
where
    F: NorFlash,
{
    const WRITE_SIZE: usize = F::WRITE_SIZE;
    const ERASE_SIZE: usize = F::ERASE_SIZE;

    async fn erase(&mut self, from: u32, to: u32) -> Result<(), F::Error> {
        self.0.erase(from, to)
    }

    async fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), F::Error> {
        self.0.write(offset, bytes)
    }
}

/// Buffer for a record, with the alignment needed by the DMA of some flashes.
#[repr(align(4))]
struct Buffer<const BUF: usize>([u8; BUF]);

type RecordsCache<const SLOTS: usize> =
    Cache<CalculatedPageStates, ArrayPagePointers<CACHED_PAGES>, ArrayKeyPointers<Key, SLOTS>, Key>;

/// Records on the flash.
struct Records<F, const SLOTS: usize, const BUF: usize>
where
    F: AsyncNorFlash,
{
    map: MapStorage<Key, F, RecordsCache<SLOTS>>,
    buffer: Buffer<BUF>,
}

impl<F, const SLOTS: usize, const BUF: usize> Records<F, SLOTS, BUF>
where
    F: AsyncNorFlash,
{
    /// The smallest part of the flash that can be both read and written.
    const WORD: usize = if F::WRITE_SIZE > F::READ_SIZE {
        F::WRITE_SIZE
    } else {
        F::READ_SIZE
    };

    /// Uses the range, that must have the space for the records in the worst case.
    ///
    /// `others` are the lengths of the records that are not packets.
    fn new(flash: F, range: Range<u32>, others: &[usize]) -> Result<Self, FlashError<F::Error>> {
        if usize::try_from(range.end).map_or(true, |end| end > flash.capacity()) {
            return Err(FlashError::Range);
        }

        // It also checks the sizes of the flash
        let config = MapConfig::try_new(range.clone()).map_err(|_| FlashError::Range)?;
        let pages = range.len() / F::ERASE_SIZE;

        if !Self::has_space(pages, others) {
            return Err(FlashError::TooSmall);
        }

        let cache = Cache::new(
            CalculatedPageStates::new(pages),
            ArrayPagePointers::new(),
            ArrayKeyPointers::new(),
        );

        Ok(Self {
            map: MapStorage::new(flash, config, cache),
            buffer: Buffer([0; BUF]),
        })
    }

    /// Checks that a record can always be written.
    ///
    /// Otherwise a packet acknowledged couldn't be removed, since it needs another record. One page is always
    /// free, to move there the records of the oldest one. In each of the others the space left at the end is
    /// smaller than the biggest record.
    fn has_space(pages: usize, others: &[usize]) -> bool {
        let size = |len: usize| {
            MapStorage::<Key, F, RecordsCache<SLOTS>>::item_overhead_size() as usize
                + len.next_multiple_of(Self::WORD)
        };
        let biggest = size(BUF);

        let others: usize = others.iter().map(|len| size(*len)).sum();
        let needed = SLOTS
            .checked_mul(biggest)
            .and_then(|packets| packets.checked_add(others));
        // Without the two words with the state of the page
        let available = (F::ERASE_SIZE - 2 * Self::WORD)
            .checked_sub(biggest)
            .and_then(|page| page.checked_mul(pages - 1));

        match (needed, available) {
            (Some(needed), Some(available)) => needed <= available,
            _ => false,
        }
    }

    async fn erase_all(&mut self) -> Result<(), MapError<F::Error>> {
        self.map.erase_all().await
    }

    /// Writes a record, replacing the one with the same key.
    async fn write(&mut self, key: Key, record: Record<'_>) -> Result<(), MapError<F::Error>> {
        self.map.store_item(&mut self.buffer.0, &key, &record).await
    }

    /// Reads a record, or returns [`None`] if there isn't one.
    async fn read(&mut self, key: Key) -> Result<Option<Record<'_>>, MapError<F::Error>> {
        self.map.fetch_item(&mut self.buffer.0, &key).await
    }

    /// Calls the closure with all the records, the ones replaced are before the current ones.
    async fn load(
        &mut self,
        mut f: impl FnMut(Key, Record<'_>) -> Result<(), FlashError<F::Error>>,
    ) -> Result<(), FlashError<F::Error>> {
        let mut records = self.map.fetch_all_items(&mut self.buffer.0).await?;

        while let Some((key, record)) = records.next(&mut self.buffer.0).await? {
            f(key, record)?;
        }

        Ok(())
    }
}

/// State of a packet identifier, that is the index + 1.
#[derive(Debug, Clone, Copy)]
struct Slot {
    /// It's [`None`] if the identifier is not in use.
    state: Option<EntryState>,
    /// Position in the order the packets were sent.
    seq: u64,
}

impl Slot {
    /// Only the packets in flight are on the flash, the others are not needed after a restart.
    fn is_stored(self) -> bool {
        self.state.is_some_and(EntryState::is_unacked)
    }
}

/// What is in the records, except for the messages.
struct Index<const SLOTS: usize, const RECEIVED: usize> {
    slots: [Slot; SLOTS],
    next_seq: u64,
    session: Option<String<MAX_CLIENT_ID>>,
    /// In little endian, like in the record.
    received: Vec<[u8; 2], RECEIVED>,
}

impl<const SLOTS: usize, const RECEIVED: usize> Index<SLOTS, RECEIVED> {
    const fn new() -> Self {
        Self {
            slots: [Slot {
                state: None,
                seq: 0,
            }; SLOTS],
            next_seq: 0,
            session: None,
            received: Vec::new(),
        }
    }

    fn slot(&self, pkid: NonZero<u16>) -> Option<Slot> {
        self.slots.get(usize::from(pkid.get()) - 1).copied()
    }

    fn slot_mut(&mut self, pkid: NonZero<u16>) -> Option<&mut Slot> {
        self.slots.get_mut(usize::from(pkid.get()) - 1)
    }

    /// Updates an identifier after it was written, moving it last in the order.
    fn update(&mut self, pkid: NonZero<u16>, state: Option<EntryState>) {
        let seq = self.next_seq;

        if let Some(slot) = self.slot_mut(pkid) {
            *slot = Slot { state, seq };
            self.next_seq += 1;
        }
    }

    /// Updates the index with the record of a packet, or returns [`None`] if it's not valid.
    ///
    /// A packet outside the slots is ignored.
    fn load(&mut self, pkid: NonZero<u16>, record: Record<'_>) -> Option<()> {
        let (seq, state) = match record {
            Record::Empty { seq } => (seq, None),
            Record::PubRel { seq } => (seq, Some(EntryState::PubComp)),
            Record::Publish { seq, publish } => (seq, Some(EntryRef::Publish(publish).state())),
            _ => return None,
        };

        self.next_seq = self.next_seq.max(seq.checked_add(1)?);
        if let Some(slot) = self.slot_mut(pkid) {
            *slot = Slot { state, seq };
        }

        Some(())
    }

    /// Returns the next packet in flight, in the order they were sent.
    fn next_unacked(&self, last: Option<u64>) -> Option<(u64, NonZero<u16>)> {
        pkids()
            .zip(&self.slots)
            .filter(|(_, slot)| slot.is_stored() && last.is_none_or(|last| slot.seq > last))
            .map(|(pkid, slot)| (slot.seq, pkid))
            .min()
    }
}

/// Returns all the packet identifiers, in the order of the slots.
fn pkids() -> impl Iterator<Item = NonZero<u16>> {
    (1..=u16::MAX).filter_map(NonZero::new)
}

/// Stores the packets on a NOR flash, so they are kept after a restart or if the power is lost.
///
/// Only the packets in flight are stored: the ones that are waiting to be sent, the identifiers that are only
/// reserved, and the SUBSCRIBE and UNSUBSCRIBE packets are not. The messages are only on the flash, and they are
/// read only to send them again on a new connection.
///
/// It uses the [`NorFlash`] of the HAL or of the driver, and it needs a range that is not used by
/// anything else. A mutable reference to the flash can also be used.
///
/// The type parameters are:
///
/// - `SLOTS`: Packet identifiers that can be in use at the same time. It includes the ones only reserved,
///   and the ones of the SUBSCRIBE and UNSUBSCRIBE packets. With at least 3 more than the ones really used the
///   flash is read much less, since the position of all the records is in RAM.
/// - `RECEIVED`: PUBLISH with QoS 2 that can be received and not released yet by the Server. When it's
///   full another one can't be acknowledged.
/// - `BUF`: Size of the buffer for a message. Use [`flash_buffer_size`] with the size of the biggest packet that
///   can be sent, the `TX` of [`ClientBuilder::build`](crate::ClientBuilder::build). Then every
///   packet that can be sent can also be stored. If it's smaller, a message that doesn't fit is refused
///   with [`ErrorKind::PacketTooBig`].
///
/// It uses about `BUF + SLOTS * 32 + 128` bytes of RAM. The client id can be at most 64 bytes, without a clean
/// session.
///
/// ```no_run
/// use mcutt_embedded::embassy_sync::blocking_mutex::raw::NoopRawMutex;
/// use mcutt_embedded::embedded_storage::nor_flash::NorFlash;
/// use mcutt_embedded::{Client, FlashStore, flash_buffer_size};
///
/// /// Size of the biggest packet.
/// const SIZE: usize = 512;
///
/// type Store<F> = FlashStore<F, 8, 8, { flash_buffer_size(SIZE) }>;
///
/// fn client<F: NorFlash>(flash: F) -> Client<'static, NoopRawMutex, Store<F>, SIZE, SIZE> {
///     // The addresses reserved for the store, for example in the linker script
///     let store = Store::open(flash, 0x1F_0000..0x1F_4000).expect("valid store");
///
///     Client::builder("client-id").store(store).build().expect("valid settings")
/// }
/// ```
///
/// # Blocking
///
/// The operations of the flash are not async: nothing else runs on the executor while a record is written,
/// or a page is erased when the last one is full. An erase can take from some milliseconds to more than a second,
/// see the datasheet of the flash. Smaller pages are better.
///
/// The state of the client is locked in the meantime, so with a
/// [`CriticalSectionRawMutex`](embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex) the interrupts are also
/// disabled. Use a [`NoopRawMutex`](embassy_sync::blocking_mutex::raw::NoopRawMutex) if it's possible.
///
/// # Wear
///
/// The pages are used in turn, and each one is erased only when all the others are full. With more pages they last
/// longer. A PUBLISH sent writes the message and then a small record for each acknowledgement: one with QoS 1, and two
/// with QoS 2. A PUBLISH with QoS 2 received writes two small records, the other ones received nothing.
///
/// # Errors
///
/// - A message that can't be read is an error only when it's sent again. The connection is then closed with
///   [`ErrorKind::Store`], and so are the next ones since the order must be kept. Connect with a
///   [clean session](crate::ClientBuilder::clean_session) to discard all the packets, they are also
///   discarded if the Server [lost the session](mcutt_store#lost-session).
/// - A record that is damaged before [`FlashStore::open`] is ignored. The CRC finds the error, but not which
///   packet it was, so that message is lost.
///
/// # Security
///
/// The messages are not encrypted, and the ones removed are still on the flash until their page is erased.
pub struct FlashStore<F, const SLOTS: usize, const RECEIVED: usize, const BUF: usize>
where
    F: NorFlash,
{
    index: Index<SLOTS, RECEIVED>,
    /// The flash is needed also to read.
    records: RefCell<Records<Blocking<F>, SLOTS, BUF>>,
}

/// Returns the size of the buffer of a [`FlashStore`], to store all the packets of at most `packet` bytes.
#[must_use]
pub const fn flash_buffer_size(packet: usize) -> usize {
    let publish = packet.saturating_sub(PACKET_OVERHEAD) + PUBLISH_OVERHEAD;
    let size = if publish > SESSION_LEN {
        publish
    } else {
        SESSION_LEN
    };

    // The records are padded to a word
    size.next_multiple_of(MAX_WORD)
}

impl<F, const SLOTS: usize, const RECEIVED: usize, const BUF: usize>
    FlashStore<F, SLOTS, RECEIVED, BUF>
where
    F: NorFlash,
{
    /// Longest client id that can be stored, in bytes.
    pub const MAX_CLIENT_ID: usize = MAX_CLIENT_ID;

    /// Lengths of the records that are not packets.
    const OTHERS: [usize; 3] = [VERSION_LEN, SESSION_LEN, received_len(RECEIVED)];

    /// Opens the store in a range of addresses of the flash, with the packets of the previous one.
    ///
    /// The range must have been erased, or used only by another [`FlashStore`]. Use [`FlashStore::format`] to
    /// erase it the first time. The sizes of the store can be changed, if the packets that are already stored fit.
    ///
    /// The range must be big enough for all the `SLOTS` at the same time. A record has 8 bytes more, and both are
    /// padded to a word of the flash:
    ///
    /// ```text
    /// record = 8 + BUF
    /// (pages - 1) * (page size - 2 * word - record) >= SLOTS * record + 101 + 2 * RECEIVED
    /// ```
    ///
    /// # Errors
    ///
    /// If the flash failed, the range is not valid or too small, or the content is not valid.
    pub fn open(flash: F, range: Range<u32>) -> Result<Self, FlashError<F::Error>> {
        Self::create(flash, range, false)
    }

    /// Erases the range of the flash, then opens an empty store like [`FlashStore::open`].
    ///
    /// # Errors
    ///
    /// If the flash failed, or the range is not valid or too small.
    pub fn format(flash: F, range: Range<u32>) -> Result<Self, FlashError<F::Error>> {
        Self::create(flash, range, true)
    }

    fn create(flash: F, range: Range<u32>, erase: bool) -> Result<Self, FlashError<F::Error>> {
        const {
            assert!(
                SLOTS > 0 && SLOTS <= u16::MAX as usize,
                "the slots must be between 1 and 65535"
            );
            assert!(
                BUF.is_multiple_of(MAX_WORD) && BUF <= u16::MAX as usize,
                "use `flash_buffer_size` for the size of the buffer"
            );
            assert!(
                BUF >= SESSION_LEN && BUF >= received_len(RECEIVED),
                "the buffer is too small for the client id or the identifiers received"
            );
        }

        let mut records = Records::new(Blocking(flash), range, &Self::OTHERS)?;
        let mut index = Index::new();

        block_on(async {
            if erase {
                records.erase_all().await?;
            }

            // Before the other records, since they could be different in another version. It also repairs the
            // flash if the power was lost while erasing a page, `load` would fail
            let is_new = match records.read(KEY_VERSION).await? {
                None => true,
                Some(Record::Version(VERSION)) => false,
                Some(Record::Version(version)) => return Err(FlashError::Version(version)),
                Some(_) => return Err(FlashError::Invalid),
            };

            // Biggest identifier that is not in the slots, if the store had more of them
            let mut last_outside = 0;
            records
                .load(|key, record| match (key, record) {
                    // There can't be other records without the version
                    _ if is_new => Err(FlashError::Invalid),
                    // Read later, since the ones replaced are also here
                    (KEY_VERSION, Record::Version(_))
                    | (KEY_SESSION, Record::Session(_))
                    | (KEY_RECEIVED, Record::Received(_)) => Ok(()),
                    ([0, low, high], record) => {
                        let pkid = NonZero::new(u16::from_le_bytes([low, high]))
                            .ok_or(FlashError::Invalid)?;
                        if index.slot(pkid).is_none() {
                            last_outside = last_outside.max(pkid.get());
                        }

                        index.load(pkid, record).ok_or(FlashError::Invalid)
                    }
                    _ => Err(FlashError::Invalid),
                })
                .await?;

            // The slots could be all free
            for pkid in pkids().take(last_outside.into()).skip(SLOTS) {
                if !matches!(
                    records.read(packet_key(pkid)).await?,
                    None | Some(Record::Empty { .. })
                ) {
                    return Err(FlashError::Invalid);
                }
            }

            index.session = match records.read(KEY_SESSION).await? {
                None | Some(Record::Session(None)) => None,
                Some(Record::Session(Some(client_id))) => {
                    Some(String::try_from(client_id).map_err(|_| FlashError::Invalid)?)
                }
                Some(_) => return Err(FlashError::Invalid),
            };
            index.received = match records.read(KEY_RECEIVED).await? {
                None => Vec::new(),
                Some(Record::Received(pkids)) => {
                    Vec::from_slice(pkids).map_err(|_| FlashError::Invalid)?
                }
                Some(_) => return Err(FlashError::Invalid),
            };

            if is_new {
                records.write(KEY_VERSION, Record::Version(VERSION)).await?;
            }

            Ok(())
        })?;

        Ok(Self {
            index,
            records: RefCell::new(records),
        })
    }

    /// Returns the flash, the packets are still stored.
    #[must_use]
    pub fn into_flash(self) -> F {
        let (Blocking(flash), _) = self.records.into_inner().map.destroy();

        flash
    }

    /// Writes a record before the index is updated, so nothing changes on error.
    fn write(&mut self, key: Key, record: Record<'_>, msg: &'static str) -> Result<(), Error> {
        block_on(self.records.get_mut().write(key, record)).map_err(failed(msg))
    }

    /// Removes a packet from the flash, if it's there.
    ///
    /// The record is replaced by an empty one, so it doesn't need a flash that can write a word twice.
    fn erase(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if self.index.slot(pkid).is_some_and(Slot::is_stored) {
            let seq = self.index.next_seq;

            self.write(
                packet_key(pkid),
                Record::Empty { seq },
                "couldn't remove a packet",
            )?;
        }

        Ok(())
    }

    fn write_received(&mut self, received: Vec<[u8; 2], RECEIVED>) -> Result<(), Error> {
        self.write(
            KEY_RECEIVED,
            Record::Received(&received),
            "couldn't write the received identifiers",
        )?;

        self.index.received = received;

        Ok(())
    }
}

// The index is always updated after the flash, so it's not changed on error
impl<F, const SLOTS: usize, const RECEIVED: usize, const BUF: usize> Store
    for FlashStore<F, SLOTS, RECEIVED, BUF>
where
    F: NorFlash,
{
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        let (pkid, _) = pkids()
            .zip(&self.index.slots)
            .find(|(_, slot)| slot.state.is_none())
            .ok_or(Error::new(
                ErrorKind::OutOfRange,
                "no free packet identifier",
            ))?;

        self.index.update(pkid, Some(EntryState::Reserved));

        Ok(pkid)
    }

    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
        Ok(self.index.slot(pkid).and_then(|slot| slot.state))
    }

    fn get<T, R>(&self, pkid: NonZero<u16>, f: T) -> Result<R, Error>
    where
        T: FnOnce(Option<EntryRef<'_>>) -> R,
    {
        let entry = match self.state(pkid)? {
            None => None,
            Some(EntryState::Reserved) => Some(EntryRef::Reserved),
            Some(EntryState::PubAck | EntryState::PubRec) => {
                let mut records = self.records.borrow_mut();
                let record = block_on(records.read(packet_key(pkid)))
                    .map_err(failed("couldn't read a packet"))?;

                let Some(Record::Publish { publish, .. }) = record else {
                    error!("the packet {} is not on the flash anymore", pkid);

                    return Err(Error::new(ErrorKind::Store, "couldn't read a packet"));
                };

                return Ok(f(Some(EntryRef::Publish(publish))));
            }
            Some(EntryState::PubComp) => Some(EntryRef::PubRel),
            Some(EntryState::SubAck) => Some(EntryRef::Subscribe),
            Some(EntryState::UnsubAck) => Some(EntryRef::Unsubscribe),
        };

        Ok(f(entry))
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
        if self.state(pkid)?.is_none() {
            return Err(Error::new(ErrorKind::Invalid, "packet identifier not used"));
        }

        let seq = self.index.next_seq;

        match entry {
            EntryRef::Publish(publish) => {
                if publish.topic.len() + publish.payload.len() > BUF - PUBLISH_OVERHEAD {
                    return Err(Error::new(
                        ErrorKind::PacketTooBig,
                        "for the buffer of the store",
                    ));
                }

                self.write(
                    packet_key(pkid),
                    Record::Publish { seq, publish },
                    "couldn't write a packet",
                )?;
            }
            EntryRef::PubRel => self.write(
                packet_key(pkid),
                Record::PubRel { seq },
                "couldn't write a packet",
            )?,
            // Not needed on another connection
            EntryRef::Reserved | EntryRef::Subscribe | EntryRef::Unsubscribe => self.erase(pkid)?,
        }

        self.index.update(pkid, Some(entry.state()));

        Ok(())
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.erase(pkid)?;
        self.index.update(pkid, None);

        Ok(())
    }

    /// The packets are removed one at a time, so only some of them could be removed on error.
    fn retain<T>(&mut self, mut f: T) -> Result<(), Error>
    where
        T: FnMut(EntryState) -> bool,
    {
        for pkid in pkids().take(SLOTS) {
            if self.state(pkid)?.is_some_and(|state| !f(state)) {
                self.remove(pkid)?;
            }
        }

        Ok(())
    }

    fn unacked<T>(&self, mut f: T) -> Result<(), Error>
    where
        T: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        let mut last = None;

        // The slots are few, so they are not copied to sort them
        while let Some((seq, pkid)) = self.index.next_unacked(last) {
            f(pkid)?;
            last = Some(seq);
        }

        Ok(())
    }

    fn session<T, R>(&self, f: T) -> Result<R, Error>
    where
        T: FnOnce(Option<&str>) -> R,
    {
        Ok(f(self.index.session.as_deref()))
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        if self.index.session.as_deref() == client_id {
            return Ok(());
        }

        let session = client_id
            .map(String::try_from)
            .transpose()
            .map_err(|_| Error::new(ErrorKind::NotEnoughSpace, "client id, for the store"))?;

        self.write(
            KEY_SESSION,
            Record::Session(client_id),
            "couldn't write the session",
        )?;

        self.index.session = session;

        Ok(())
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        Ok(self.index.received.contains(&pkid.get().to_le_bytes()))
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if self.is_received(pkid)? {
            return Ok(());
        }

        let mut received = self.index.received.clone();
        received
            .push(pkid.get().to_le_bytes())
            .map_err(|_| Error::new(ErrorKind::Store, "too many PUBLISH received with QoS 2"))?;

        self.write_received(received)
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if !self.is_received(pkid)? {
            return Ok(());
        }

        let mut received = self.index.received.clone();
        received.retain(|received| *received != pkid.get().to_le_bytes());

        self.write_received(received)
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        if self.index.received.is_empty() {
            return Ok(());
        }

        self.write_received(Vec::new())
    }
}

impl<F, const SLOTS: usize, const RECEIVED: usize, const BUF: usize> BoundedStore
    for FlashStore<F, SLOTS, RECEIVED, BUF>
where
    F: NorFlash,
{
    #[expect(
        clippy::cast_possible_truncation,
        reason = "checked when the store is created"
    )]
    const SLOTS: u16 = SLOTS as u16;

    const MAX_CLIENT_ID: usize = MAX_CLIENT_ID;

    type Queue = Deque<NonZero<u16>, SLOTS>;
}

impl_debug! {
    [F: NorFlash, const SLOTS: usize, const RECEIVED: usize, const BUF: usize]
        "FlashStore" FlashStore<F, SLOTS, RECEIVED, BUF>;
}
