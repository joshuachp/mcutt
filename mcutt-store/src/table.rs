//! State of the packet identifiers in RAM, shared by the stores.
//!
//! An async store uses one of the tables for its [`Index`](crate::asynchronous::Index): `HeapTable`, or `SlotTable`
//! that never allocates. The clients update the [`Slots`] while they do the operations.

#[cfg(feature = "alloc")]
use alloc::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "alloc")]
use alloc::string::String;
#[cfg(feature = "alloc")]
use alloc::vec::Vec;
use core::num::NonZero;

use mcutt_core::bytes::{Error, ErrorKind};

use crate::EntryState;
#[cfg(feature = "heapless")]
use crate::pkid::{index_from_pkid, pkid_from_index};
#[cfg(feature = "alloc")]
use crate::pkid_set::PkidSet;

/// Slots of the packet identifiers.
pub trait Slots {
    /// Returns the slot of a packet identifier, it's the default one if it was never used.
    fn slot(&self, pkid: NonZero<u16>) -> Slot;

    /// Replaces the slot of a packet identifier.
    fn set_slot(&mut self, pkid: NonZero<u16>, slot: Slot);

    /// Updates what is stored for a packet identifier.
    fn set_stored(&mut self, pkid: NonZero<u16>, stored: Stored) {
        let slot = self.slot(pkid);

        self.set_slot(pkid, Slot { stored, ..slot });
    }

    /// Returns a free identifier that still has a packet in the store, to remove it.
    fn next_stale(&self) -> Option<NonZero<u16>>;

    /// There are no more packets in the store.
    fn clear_stored(&mut self);

    /// Returns a new position in the order, after all the other ones.
    fn take_seq(&mut self) -> u64;
}

/// State of the packet identifiers, without the messages.
///
/// It's always in RAM, so its operations never wait. A store that keeps the packets somewhere else updates it
/// after they are written, so it's not changed on error.
pub trait Table: Slots {
    /// Reserves an unused packet identifier, as [`EntryState::Reserved`].
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::OutOfRange`] if all the identifiers are in use.
    fn reserve(&mut self) -> Result<NonZero<u16>, Error>;

    /// Returns the state of a packet identifier, or [`None`] if it's not in use.
    fn state(&self, pkid: NonZero<u16>) -> Option<EntryState> {
        self.slot(pkid).state
    }

    /// Checks that a packet identifier is in use.
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::Invalid`] if it's not.
    fn ensure_used(&self, pkid: NonZero<u16>) -> Result<(), Error> {
        match self.state(pkid) {
            Some(_) => Ok(()),
            None => Err(Error::new(ErrorKind::Invalid, "packet identifier not used")),
        }
    }

    /// Changes the state of a packet identifier after the store did it, moving it last in the order.
    ///
    /// With [`None`] it can be reserved again.
    fn update(&mut self, pkid: NonZero<u16>, state: Option<EntryState>, message_len: usize) {
        let seq = self.take_seq();

        self.set_slot(pkid, Slot::synced(state, seq, message_len));
    }

    /// Replaces the slot of each identifier in use, in any order.
    fn update_all<F>(&mut self, f: F)
    where
        F: FnMut(NonZero<u16>, Slot) -> Slot;

    /// Frees all the identifiers for which the closure returns `false`, their packets must already be removed.
    ///
    /// It's called exactly once for each identifier in use, in any order.
    fn retain<F>(&mut self, mut f: F)
    where
        F: FnMut(NonZero<u16>, EntryState) -> bool,
    {
        self.update_all(|pkid, slot| {
            if slot.state.is_some_and(|state| !f(pkid, state)) {
                Slot::default()
            } else {
                slot
            }
        });
    }

    /// Calls the closure with the identifiers of the packets [not acknowledged](EntryState::is_unacked), in the
    /// order they were sent.
    ///
    /// # Errors
    ///
    /// If the closure failed, it stops at the first error.
    fn unacked<F>(&self, f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>;

    /// Returns the client id of the Session the packets belong to.
    fn session(&self) -> Option<&str>;

    /// Changes the value returned by [`Table::session`].
    ///
    /// # Errors
    ///
    /// If the client id is too long, then it's not changed.
    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error>;

    /// Returns `true` if a PUBLISH with QoS 2 was received, and it was not released by a PUBREL.
    fn is_received(&self, pkid: NonZero<u16>) -> bool;

    /// Adds the identifier of a PUBLISH with QoS 2 received.
    ///
    /// # Errors
    ///
    /// If there is no space for it.
    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error>;

    /// Removes the identifier of a PUBLISH released by a PUBREL.
    fn remove_received(&mut self, pkid: NonZero<u16>);

    /// Removes the identifiers of all the PUBLISH received.
    fn clear_received(&mut self);
}

/// What a store has for a packet identifier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Stored {
    /// Nothing.
    #[default]
    Nothing,
    /// The PUBREL.
    PubRel,
    /// The PUBLISH, or any of them if writing it failed or was cancelled.
    Other,
}

impl Stored {
    /// Returns what the store must have for a state.
    fn expected(state: Option<EntryState>) -> Self {
        match state {
            Some(EntryState::PubAck | EntryState::PubRec) => Stored::Other,
            Some(EntryState::PubComp) => Stored::PubRel,
            // Not needed on another connection
            Some(EntryState::Reserved | EntryState::SubAck | EntryState::UnsubAck) | None => {
                Stored::Nothing
            }
        }
    }
}

/// State of a packet identifier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Slot {
    /// It's [`None`] if the identifier is not in use.
    pub state: Option<EntryState>,
    /// What is in the store, an async one is updated after the state.
    pub stored: Stored,
    /// Bytes of the topic and of the payload of a PUBLISH.
    pub message_len: u32,
    /// Position in the order the packets were sent.
    pub seq: u64,
}

impl Slot {
    /// The value of [`Default`].
    #[cfg(feature = "heapless")]
    const EMPTY: Self = Self {
        state: None,
        stored: Stored::Nothing,
        message_len: 0,
        seq: 0,
    };

    /// Returns a slot with the same state of the store.
    #[must_use]
    pub fn synced(state: Option<EntryState>, seq: u64, message_len: usize) -> Self {
        Self {
            state,
            stored: Stored::expected(state),
            // A packet can't be bigger
            message_len: u32::try_from(message_len).unwrap_or(u32::MAX),
            seq,
        }
    }

    #[cfg(any(feature = "alloc", feature = "heapless"))]
    fn is_unacked(self) -> bool {
        self.state.is_some_and(EntryState::is_unacked)
    }

    #[cfg(any(feature = "alloc", feature = "heapless"))]
    fn is_stale(self) -> bool {
        self.state.is_none() && self.stored != Stored::Nothing
    }
}

#[cfg(any(feature = "alloc", feature = "heapless"))]
fn all_in_use() -> Error {
    Error::new(ErrorKind::OutOfRange, "no free packet identifier")
}

/// Identifiers of the PUBLISH received with QoS 2 in a [`SlotTable`], at most `N`.
#[cfg(feature = "heapless")]
#[derive(Debug, Clone, Default)]
pub struct ReceivedSet<const N: usize> {
    /// In little endian, so they can be stored as they are.
    pkids: heapless::Vec<[u8; 2], N>,
}

#[cfg(feature = "heapless")]
impl<const N: usize> ReceivedSet<N> {
    /// Creates an empty set.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pkids: heapless::Vec::new(),
        }
    }

    /// Creates a set from the bytes of [`ReceivedSet::as_bytes`], or returns [`None`] if they are too many.
    #[must_use]
    pub fn from_bytes(pkids: &[[u8; 2]]) -> Option<Self> {
        let pkids = heapless::Vec::from_slice(pkids).ok()?;

        Some(Self { pkids })
    }

    /// Returns the identifiers in little endian.
    #[must_use]
    pub fn as_bytes(&self) -> &[[u8; 2]] {
        &self.pkids
    }

    /// Returns `true` if there are no identifiers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pkids.is_empty()
    }

    /// Returns `true` if the identifier is in the set.
    #[must_use]
    pub fn contains(&self, pkid: NonZero<u16>) -> bool {
        self.pkids.contains(&pkid.get().to_le_bytes())
    }

    /// Adds an identifier, returning `false` if it was already there.
    ///
    /// # Errors
    ///
    /// If the set is full.
    pub fn insert(&mut self, pkid: NonZero<u16>) -> Result<bool, Error> {
        if self.contains(pkid) {
            return Ok(false);
        }

        self.pkids
            .push(pkid.get().to_le_bytes())
            .map_err(|_| Error::new(ErrorKind::Store, "too many PUBLISH received with QoS 2"))?;

        Ok(true)
    }

    /// Removes an identifier, returning `false` if it was not there.
    pub fn remove(&mut self, pkid: NonZero<u16>) -> bool {
        let len = self.pkids.len();
        let pkid = pkid.get().to_le_bytes();
        self.pkids.retain(|received| *received != pkid);

        self.pkids.len() != len
    }
}

/// Longest client id in a [`SlotTable`], in bytes.
#[cfg(feature = "heapless")]
pub const MAX_CLIENT_ID: usize = 64;

/// [`Table`] with a fixed size, that never allocates.
///
/// `SLOTS` identifiers can be in use at the same time, and `RECEIVED` PUBLISH with QoS 2 can be received and not
/// released yet. The client id can be at most [`MAX_CLIENT_ID`] bytes.
#[cfg(feature = "heapless")]
#[derive(Debug)]
pub struct SlotTable<const SLOTS: usize, const RECEIVED: usize> {
    /// The packet identifier is the index + 1.
    slots: [Slot; SLOTS],
    next_seq: u64,
    session: Option<heapless::String<MAX_CLIENT_ID>>,
    received: ReceivedSet<RECEIVED>,
}

#[cfg(feature = "heapless")]
impl<const SLOTS: usize, const RECEIVED: usize> SlotTable<SLOTS, RECEIVED> {
    /// Creates an empty table.
    #[must_use]
    pub const fn new() -> Self {
        const {
            assert!(
                SLOTS > 0 && SLOTS <= u16::MAX as usize,
                "the slots must be between 1 and 65535"
            );
        }

        Self {
            slots: [Slot::EMPTY; SLOTS],
            next_seq: 0,
            session: None,
            received: ReceivedSet::new(),
        }
    }

    /// Returns all the packet identifiers, in the order of the slots.
    pub fn pkids() -> impl Iterator<Item = NonZero<u16>> {
        (0..u16::MAX).take(SLOTS).map(pkid_from_index)
    }

    /// Returns `true` if the packet identifier has a slot.
    #[must_use]
    pub fn contains(&self, pkid: NonZero<u16>) -> bool {
        usize::from(index_from_pkid(pkid)) < SLOTS
    }

    /// Sets a packet that is already stored, an identifier without a slot is ignored.
    ///
    /// Returns [`None`] if the position is not valid.
    pub fn load(&mut self, pkid: NonZero<u16>, slot: Slot) -> Option<()> {
        self.next_seq = self.next_seq.max(slot.seq.checked_add(1)?);
        self.set_slot(pkid, slot);

        Some(())
    }

    /// Replaces the identifiers of the PUBLISH received.
    pub fn set_received(&mut self, received: ReceivedSet<RECEIVED>) {
        self.received = received;
    }

    fn next_unacked(&self, last: Option<u64>) -> Option<(u64, NonZero<u16>)> {
        Self::pkids()
            .zip(&self.slots)
            .filter(|(_, slot)| slot.is_unacked() && last.is_none_or(|last| slot.seq > last))
            .map(|(pkid, slot)| (slot.seq, pkid))
            .min()
    }
}

#[cfg(feature = "heapless")]
impl<const SLOTS: usize, const RECEIVED: usize> Default for SlotTable<SLOTS, RECEIVED> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "heapless")]
impl<const SLOTS: usize, const RECEIVED: usize> Slots for SlotTable<SLOTS, RECEIVED> {
    fn slot(&self, pkid: NonZero<u16>) -> Slot {
        self.slots
            .get(usize::from(index_from_pkid(pkid)))
            .copied()
            .unwrap_or_default()
    }

    fn set_slot(&mut self, pkid: NonZero<u16>, slot: Slot) {
        if let Some(current) = self.slots.get_mut(usize::from(index_from_pkid(pkid))) {
            *current = slot;
        }
    }

    fn next_stale(&self) -> Option<NonZero<u16>> {
        Self::pkids()
            .zip(&self.slots)
            .find_map(|(pkid, slot)| slot.is_stale().then_some(pkid))
    }

    fn clear_stored(&mut self) {
        for slot in &mut self.slots {
            slot.stored = Stored::Nothing;
        }
    }

    fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;

        seq
    }
}

#[cfg(feature = "heapless")]
impl<const SLOTS: usize, const RECEIVED: usize> Table for SlotTable<SLOTS, RECEIVED> {
    /// The smallest identifier is reserved.
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        let (pkid, _) = Self::pkids()
            .zip(&self.slots)
            .find(|(_, slot)| slot.state.is_none())
            .ok_or_else(all_in_use)?;

        // A packet that is still in the store is replaced by the next one, or removed with the identifier
        let slot = Slot {
            state: Some(EntryState::Reserved),
            ..self.slot(pkid)
        };
        self.set_slot(pkid, slot);

        Ok(pkid)
    }

    fn unacked<F>(&self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        let mut last = None;

        // The slots are few, so they are not copied to sort them
        while let Some((seq, pkid)) = self.next_unacked(last) {
            f(pkid)?;
            last = Some(seq);
        }

        Ok(())
    }

    fn update_all<F>(&mut self, mut f: F)
    where
        F: FnMut(NonZero<u16>, Slot) -> Slot,
    {
        for (pkid, slot) in Self::pkids().zip(&mut self.slots) {
            if slot.state.is_some() {
                *slot = f(pkid, *slot);
            }
        }
    }

    fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        self.session = client_id
            .map(heapless::String::try_from)
            .transpose()
            .map_err(|_| Error::new(ErrorKind::NotEnoughSpace, "client id, for the store"))?;

        Ok(())
    }

    fn is_received(&self, pkid: NonZero<u16>) -> bool {
        self.received.contains(pkid)
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.received.insert(pkid).map(|_| ())
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) {
        self.received.remove(pkid);
    }

    fn clear_received(&mut self) {
        self.received = ReceivedSet::new();
    }
}

/// [`Table`] for all the packet identifiers, that allocates only for the ones in use.
#[cfg(feature = "alloc")]
#[derive(Debug)]
pub struct HeapTable {
    /// Only the identifiers in use, and the stale ones.
    slots: BTreeMap<NonZero<u16>, Slot>,
    /// Free identifiers that still have a packet in the store.
    stale: BTreeSet<NonZero<u16>>,
    next_seq: u64,
    /// The first identifier to try, the ones in use after it are skipped.
    next_pkid: NonZero<u16>,
    /// An identifier is reserved again as soon as it's free, otherwise only after all the other ones.
    reuse: bool,
    session: Option<String>,
    received: PkidSet,
}

#[cfg(feature = "alloc")]
impl HeapTable {
    /// Creates an empty table, that always reserves the smallest identifier.
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            stale: BTreeSet::new(),
            next_seq: 0,
            next_pkid: NonZero::<u16>::MIN,
            reuse: true,
            session: None,
            received: PkidSet::new(),
        }
    }

    /// Returns the slots in use, and the stale ones.
    #[cfg(feature = "sqlite")]
    pub(crate) fn slots(&self) -> impl Iterator<Item = (NonZero<u16>, Slot)> {
        self.slots.iter().map(|(pkid, slot)| (*pkid, *slot))
    }

    /// Creates a table with the packets not acknowledged, in the order they were sent.
    ///
    /// Each slot is [synced](Slot::synced), with its position in the order. It continues from the identifier of the
    /// last one, so the ones used before are not reserved again soon.
    pub fn with_packets(packets: impl IntoIterator<Item = (NonZero<u16>, Slot)>) -> Self {
        let mut table = Self {
            reuse: false,
            ..Self::new()
        };

        for (pkid, slot) in packets {
            table.set_slot(pkid, slot);
            table.next_seq = slot.seq.saturating_add(1);
            table.next_pkid = following(pkid);
        }

        table
    }
}

#[cfg(feature = "alloc")]
impl Default for HeapTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Returns the identifier after this one, the first is after the last.
#[cfg(feature = "alloc")]
fn following(pkid: NonZero<u16>) -> NonZero<u16> {
    pkid.checked_add(1).unwrap_or(NonZero::<u16>::MIN)
}

#[cfg(feature = "alloc")]
impl Slots for HeapTable {
    fn slot(&self, pkid: NonZero<u16>) -> Slot {
        self.slots.get(&pkid).copied().unwrap_or_default()
    }

    fn set_slot(&mut self, pkid: NonZero<u16>, slot: Slot) {
        if slot.is_stale() {
            self.stale.insert(pkid);
        } else {
            self.stale.remove(&pkid);
        }

        if slot.state.is_none() && self.reuse {
            self.next_pkid = self.next_pkid.min(pkid);
        }

        if slot.state.is_some() || slot.is_stale() {
            self.slots.insert(pkid, slot);
        } else {
            self.slots.remove(&pkid);
        }
    }

    fn next_stale(&self) -> Option<NonZero<u16>> {
        self.stale.first().copied()
    }

    fn clear_stored(&mut self) {
        self.stale.clear();
        self.slots.retain(|_, slot| {
            slot.stored = Stored::Nothing;

            slot.state.is_some()
        });
    }

    fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;

        seq
    }
}

#[cfg(feature = "alloc")]
impl Table for HeapTable {
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        // The stale ones are not in use
        if self.slots.len() - self.stale.len() == usize::from(u16::MAX) {
            return Err(all_in_use());
        }

        let mut pkid = self.next_pkid;
        // At least one is free
        for (used, slot) in self.slots.range(pkid..).chain(&self.slots) {
            if *used != pkid || slot.state.is_none() {
                break;
            }
            pkid = following(pkid);
        }

        self.next_pkid = following(pkid);
        // A packet that is still in the store is replaced by the next one, or removed with the identifier
        let slot = Slot {
            state: Some(EntryState::Reserved),
            ..self.slot(pkid)
        };
        self.set_slot(pkid, slot);

        Ok(pkid)
    }

    fn unacked<F>(&self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        let mut unacked: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.is_unacked())
            .map(|(pkid, slot)| (slot.seq, *pkid))
            .collect();

        unacked.sort_unstable();

        for (_, pkid) in unacked {
            f(pkid)?;
        }

        Ok(())
    }

    fn update_all<F>(&mut self, mut f: F)
    where
        F: FnMut(NonZero<u16>, Slot) -> Slot,
    {
        let changed: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.state.is_some())
            .map(|(pkid, slot)| (*pkid, *slot, f(*pkid, *slot)))
            .filter(|(_, old, new)| old != new)
            .collect();

        for (pkid, _, slot) in changed {
            self.set_slot(pkid, slot);
        }
    }

    fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        self.session = client_id.map(String::from);

        Ok(())
    }

    fn is_received(&self, pkid: NonZero<u16>) -> bool {
        self.received.contains(pkid)
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.received.insert(pkid);

        Ok(())
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) {
        self.received.remove(pkid);
    }

    fn clear_received(&mut self) {
        self.received = PkidSet::new();
    }
}

#[cfg(all(test, feature = "alloc"))]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    fn reserve(table: &mut HeapTable) -> u16 {
        table.reserve().unwrap().get()
    }

    fn free(table: &mut HeapTable, pkid: u16) {
        table.update(NonZero::new(pkid).unwrap(), None, 0);
    }

    #[test]
    fn reuses_the_smallest_free_identifier() {
        let mut table = HeapTable::new();
        assert_eq!([(); 4].map(|()| reserve(&mut table)), [1, 2, 3, 4]);

        free(&mut table, 3);
        free(&mut table, 1);
        assert_eq!([(); 3].map(|()| reserve(&mut table)), [1, 3, 5]);

        table.retain(|pkid, _| pkid.get() != 2);
        assert_eq!(reserve(&mut table), 2);
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn continues_after_the_packets_loaded() {
        let pkid = |pkid| NonZero::new(pkid).unwrap();
        let mut table = HeapTable::with_packets([
            (pkid(1), Slot::synced(Some(EntryState::PubAck), 3, 0)),
            (
                pkid(u16::MAX - 1),
                Slot::synced(Some(EntryState::PubComp), 7, 0),
            ),
        ]);

        assert_eq!(table.take_seq(), 8);
        assert_eq!(reserve(&mut table), u16::MAX);
        // Not used again immediately
        free(&mut table, u16::MAX);
        assert_eq!(reserve(&mut table), 2);
    }

    #[test]
    fn stale_until_it_is_removed() {
        let mut table = HeapTable::new();
        let pkid = table.reserve().unwrap();
        let sent = Slot::synced(Some(EntryState::PubAck), 0, 3);
        table.set_slot(pkid, sent);
        assert_eq!(table.next_stale(), None);

        // Free before the packet is removed, so it can be reserved again
        let stale = Slot {
            state: None,
            ..sent
        };
        table.set_slot(pkid, stale);
        assert_eq!(table.next_stale(), Some(pkid));
        assert_eq!(table.reserve().unwrap(), pkid);
        assert_eq!(table.next_stale(), None);
        assert_eq!(table.slot(pkid).stored, Stored::Other);

        table.set_slot(pkid, stale);
        table.clear_stored();
        assert_eq!(table.next_stale(), None);
        assert_eq!(table.slot(pkid), Slot::default());
    }
}
