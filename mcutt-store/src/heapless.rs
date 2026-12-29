//! Store with a fixed size, that never allocates.

use core::num::NonZero;

use heapless::{String, Vec};
use mcutt_core::bytes::{Error, ErrorKind};

use crate::pkid::{index_from_pkid, pkid_from_index};
use crate::{EntryRef, EntryState, PublishRef, Store, StoredQos};

/// Longest client id that can be stored, in bytes.
const MAX_CLIENT_ID: usize = 64;

/// Message of a packet that has one.
#[derive(Debug)]
struct Message<const TOPIC: usize, const PAYLOAD: usize> {
    topic: String<TOPIC>,
    payload: Vec<u8, PAYLOAD>,
    qos: StoredQos,
    retain: bool,
}

impl<const TOPIC: usize, const PAYLOAD: usize> Message<TOPIC, PAYLOAD> {
    const fn new() -> Self {
        Self {
            topic: String::new(),
            payload: Vec::new(),
            qos: StoredQos::AtLeastOnce,
            retain: false,
        }
    }

    /// Copies the message, nothing is changed if it's too big.
    fn set(&mut self, publish: &PublishRef<'_>) -> Result<(), Error> {
        let too_big = |msg| Error::new(ErrorKind::PacketTooBig, msg);

        if publish.topic.len() > TOPIC {
            return Err(too_big("for the topics of the store"));
        }
        if publish.payload.len() > PAYLOAD {
            return Err(too_big("for the payloads of the store"));
        }

        // Copied in place, so the message is never on the stack
        self.topic.clear();
        self.topic
            .push_str(publish.topic)
            .map_err(|_| too_big("for the topics of the store"))?;
        self.payload.clear();
        self.payload
            .extend_from_slice(publish.payload)
            .map_err(|_| too_big("for the payloads of the store"))?;
        self.qos = publish.qos;
        self.retain = publish.retain;

        Ok(())
    }

    fn get(&self) -> PublishRef<'_> {
        PublishRef {
            topic: &self.topic,
            payload: &self.payload,
            qos: self.qos,
            retain: self.retain,
        }
    }
}

/// Space for a packet identifier, that is the index + 1.
#[derive(Debug)]
struct Slot<const TOPIC: usize, const PAYLOAD: usize> {
    /// It's [`None`] if the identifier is not in use.
    state: Option<EntryState>,
    /// Position in the order the packets were sent.
    seq: u64,
    /// Used only by a PUBLISH, it's not cleared by the other states.
    message: Message<TOPIC, PAYLOAD>,
}

/// Stores the packets without allocating, they are lost when it's dropped.
///
/// The space for all the packets is part of the type:
///
/// - `SLOTS`: Packet identifiers that can be in use at the same time. It includes the ones only reserved,
///   and the ones of the SUBSCRIBE and UNSUBSCRIBE packets.
/// - `TOPIC`: Longest topic of a PUBLISH with QoS 1 or 2, in bytes.
/// - `PAYLOAD`: Longest payload of a PUBLISH with QoS 1 or 2, in bytes.
/// - `RECEIVED`: PUBLISH with QoS 2 that can be received and not released yet by the Server. When it's
///   full another one can't be acknowledged.
///
/// Each slot always has the space for the longest topic and payload, so it's about
/// `SLOTS * (TOPIC + PAYLOAD)` bytes. The client id can be at most 64 bytes, without a clean session.
///
/// It can be created in a `static` and used by its mutable reference, to not use the stack.
///
/// ```
/// use mcutt_store::HeaplessStore;
///
/// let store = HeaplessStore::<8, 64, 512, 8>::new();
/// ```
#[derive(Debug)]
pub struct HeaplessStore<
    const SLOTS: usize,
    const TOPIC: usize,
    const PAYLOAD: usize,
    const RECEIVED: usize,
> {
    slots: [Slot<TOPIC, PAYLOAD>; SLOTS],
    next_seq: u64,
    session: Option<String<MAX_CLIENT_ID>>,
    received: Vec<NonZero<u16>, RECEIVED>,
}

impl<const SLOTS: usize, const TOPIC: usize, const PAYLOAD: usize, const RECEIVED: usize>
    HeaplessStore<SLOTS, TOPIC, PAYLOAD, RECEIVED>
{
    /// Longest client id that can be stored, in bytes.
    pub const MAX_CLIENT_ID: usize = MAX_CLIENT_ID;

    /// Creates an empty store.
    #[must_use]
    pub const fn new() -> Self {
        const {
            assert!(
                SLOTS > 0 && SLOTS <= u16::MAX as usize,
                "the slots must be between 1 and 65535"
            );
        }

        Self {
            slots: [const {
                Slot {
                    state: None,
                    seq: 0,
                    message: Message::new(),
                }
            }; SLOTS],
            next_seq: 0,
            session: None,
            received: Vec::new(),
        }
    }

    /// Returns the next position in the order.
    fn next_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;

        seq
    }

    fn slot(&self, pkid: NonZero<u16>) -> Option<&Slot<TOPIC, PAYLOAD>> {
        self.slots.get(usize::from(index_from_pkid(pkid)))
    }

    fn slot_mut(&mut self, pkid: NonZero<u16>) -> Option<&mut Slot<TOPIC, PAYLOAD>> {
        self.slots.get_mut(usize::from(index_from_pkid(pkid)))
    }
}

impl<const SLOTS: usize, const TOPIC: usize, const PAYLOAD: usize, const RECEIVED: usize> Default
    for HeaplessStore<SLOTS, TOPIC, PAYLOAD, RECEIVED>
{
    fn default() -> Self {
        Self::new()
    }
}

/// Returns all the packet identifiers, in the order of the slots.
fn pkids() -> impl Iterator<Item = NonZero<u16>> {
    (0..u16::MAX).map(pkid_from_index)
}

impl<const SLOTS: usize, const TOPIC: usize, const PAYLOAD: usize, const RECEIVED: usize> Store
    for HeaplessStore<SLOTS, TOPIC, PAYLOAD, RECEIVED>
{
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        let seq = self.next_seq();

        let (pkid, slot) = pkids()
            .zip(&mut self.slots)
            .find(|(_, slot)| slot.state.is_none())
            .ok_or(Error::new(
                ErrorKind::OutOfRange,
                "no free packet identifier",
            ))?;

        slot.state = Some(EntryState::Reserved);
        slot.seq = seq;

        Ok(pkid)
    }

    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
        Ok(self.slot(pkid).and_then(|slot| slot.state))
    }

    fn get<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<EntryRef<'_>>) -> R,
    {
        let entry = self.slot(pkid).and_then(|slot| {
            Some(match slot.state? {
                EntryState::Reserved => EntryRef::Reserved,
                EntryState::Queued => EntryRef::Queued(slot.message.get()),
                EntryState::PubAck | EntryState::PubRec => EntryRef::Publish(slot.message.get()),
                EntryState::PubComp => EntryRef::PubRel,
                EntryState::SubAck => EntryRef::Subscribe,
                EntryState::UnsubAck => EntryRef::Unsubscribe,
            })
        });

        Ok(f(entry))
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
        let seq = self.next_seq();

        let slot = self
            .slot_mut(pkid)
            .filter(|slot| slot.state.is_some())
            .ok_or(Error::new(ErrorKind::Invalid, "packet identifier not used"))?;

        if let EntryRef::Queued(publish) | EntryRef::Publish(publish) = &entry {
            slot.message.set(publish)?;
        }

        slot.state = Some(entry.state());
        slot.seq = seq;

        Ok(())
    }

    fn mark_sent(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        let seq = self.next_seq();

        let slot = self
            .slot_mut(pkid)
            .filter(|slot| slot.state == Some(EntryState::Queued))
            .ok_or(Error::new(ErrorKind::Invalid, "PUBLISH not queued"))?;

        slot.state = Some(slot.message.qos.sent());
        slot.seq = seq;

        Ok(())
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if let Some(slot) = self.slot_mut(pkid) {
            slot.state = None;
        }

        Ok(())
    }

    fn retain<F>(&mut self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool,
    {
        for slot in &mut self.slots {
            slot.state = slot.state.filter(|state| f(*state));
        }

        Ok(())
    }

    fn unacked<F>(&self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        let mut last = None;

        // The slots are few, so they are not copied to sort them
        while let Some((seq, pkid)) = pkids()
            .zip(&self.slots)
            .filter(|(_, slot)| slot.state.is_some_and(EntryState::is_unacked))
            .map(|(pkid, slot)| (slot.seq, pkid))
            .filter(|(seq, _)| last.is_none_or(|last| *seq > last))
            .min()
        {
            f(pkid)?;
            last = Some(seq);
        }

        Ok(())
    }

    fn session<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&str>) -> R,
    {
        Ok(f(self.session.as_deref()))
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        self.session = client_id
            .map(String::try_from)
            .transpose()
            .map_err(|_| Error::new(ErrorKind::NotEnoughSpace, "client id, for the store"))?;

        Ok(())
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        Ok(self.received.contains(&pkid))
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        if self.received.contains(&pkid) {
            return Ok(());
        }

        self.received
            .push(pkid)
            .map_err(|_| Error::new(ErrorKind::Store, "too many PUBLISH received with QoS 2"))
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.received.retain(|received| *received != pkid);

        Ok(())
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        self.received.clear();

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    type TestStore = HeaplessStore<8, 3, 7, 2>;

    crate::conformance::store_tests!(TestStore::new, 8);

    /// With the mutable reference, like for a store in a `static`.
    mod by_ref {
        use super::TestStore;

        crate::conformance::store_tests!(|| std::boxed::Box::leak(TestStore::new().into()), 8);
    }

    fn publish<'a>(topic: &'a str, payload: &'a [u8]) -> PublishRef<'a> {
        PublishRef {
            topic,
            payload,
            qos: StoredQos::AtLeastOnce,
            retain: true,
        }
    }

    #[test]
    fn too_big_message_changes_nothing() {
        let mut store = TestStore::new();
        let pkid = store.reserve().unwrap();

        for publish in [publish("long", b""), publish("a", b"too long")] {
            for entry in [EntryRef::Queued(publish), EntryRef::Publish(publish)] {
                let err = store.set(pkid, entry).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::PacketTooBig);
                assert_eq!(store.state(pkid).unwrap(), Some(EntryState::Reserved));
            }
        }

        // The longest ones
        let entry = EntryRef::Publish(publish("a/b", b"1234567"));
        store.set(pkid, entry).unwrap();
        store.get(pkid, |set| assert_eq!(set, Some(entry))).unwrap();
    }

    #[test]
    fn too_many_received() {
        let mut store = TestStore::new();
        let [one, two, three] = [1, 2, 3].map(|pkid| NonZero::new(pkid).unwrap());

        // The same one doesn't use more space
        for pkid in [one, two, two] {
            store.insert_received(pkid).unwrap();
        }
        let err = store.insert_received(three).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Store);

        store.remove_received(one).unwrap();
        store.insert_received(three).unwrap();
        assert!(store.is_received(two).unwrap());
        assert!(!store.is_received(one).unwrap());
    }

    #[test]
    fn too_long_client_id() {
        let mut store = TestStore::new();
        store.set_session(Some(&"a".repeat(64))).unwrap();
        let err = store.set_session(Some(&"a".repeat(65))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotEnoughSpace);
    }
}
