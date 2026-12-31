//! Store with a fixed size, that never allocates.

use core::num::NonZero;

use heapless::{String, Vec};
use mcutt_core::bytes::{Error, ErrorKind};

use crate::asynchronous::{NoRecords, local};
use crate::pkid::index_from_pkid;
use crate::table::{MAX_CLIENT_ID, SlotTable, Table};
use crate::{EntryRef, EntryState, PublishRef, Store, StoredQos};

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
    table: SlotTable<SLOTS, RECEIVED>,
    /// Message of each slot, used only by a PUBLISH. It's not cleared by the other states.
    messages: [Message<TOPIC, PAYLOAD>; SLOTS],
}

impl<const SLOTS: usize, const TOPIC: usize, const PAYLOAD: usize, const RECEIVED: usize>
    HeaplessStore<SLOTS, TOPIC, PAYLOAD, RECEIVED>
{
    /// Longest client id that can be stored, in bytes.
    pub const MAX_CLIENT_ID: usize = MAX_CLIENT_ID;

    /// Creates an empty store.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            table: SlotTable::new(),
            messages: [const { Message::new() }; SLOTS],
        }
    }
}

impl<const SLOTS: usize, const TOPIC: usize, const PAYLOAD: usize, const RECEIVED: usize> Default
    for HeaplessStore<SLOTS, TOPIC, PAYLOAD, RECEIVED>
{
    fn default() -> Self {
        Self::new()
    }
}

impl<const SLOTS: usize, const TOPIC: usize, const PAYLOAD: usize, const RECEIVED: usize> Store
    for HeaplessStore<SLOTS, TOPIC, PAYLOAD, RECEIVED>
{
    fn reserve(&mut self) -> Result<NonZero<u16>, Error> {
        self.table.reserve()
    }

    fn state(&self, pkid: NonZero<u16>) -> Result<Option<EntryState>, Error> {
        Ok(self.table.state(pkid))
    }

    fn get<F, R>(&self, pkid: NonZero<u16>, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<EntryRef<'_>>) -> R,
    {
        let entry = self.table.state(pkid).and_then(|state| {
            EntryRef::without_message(state).or_else(|| {
                let message = self.messages.get(usize::from(index_from_pkid(pkid)))?;

                Some(EntryRef::Publish(message.get()))
            })
        });

        Ok(f(entry))
    }

    fn set(&mut self, pkid: NonZero<u16>, entry: EntryRef<'_>) -> Result<(), Error> {
        self.table.ensure_used(pkid)?;

        if let EntryRef::Publish(publish) = &entry
            && let Some(message) = self.messages.get_mut(usize::from(index_from_pkid(pkid)))
        {
            message.set(publish)?;
        }

        self.table
            .update(pkid, Some(entry.state()), entry.message_len());

        Ok(())
    }

    fn remove(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.table.update(pkid, None, 0);

        Ok(())
    }

    fn retain<F>(&mut self, mut f: F) -> Result<(), Error>
    where
        F: FnMut(EntryState) -> bool,
    {
        self.table.retain(|_, state| f(state));

        Ok(())
    }

    fn unacked<F>(&self, f: F) -> Result<(), Error>
    where
        F: FnMut(NonZero<u16>) -> Result<(), Error>,
    {
        self.table.unacked(f)
    }

    fn session<F, R>(&self, f: F) -> Result<R, Error>
    where
        F: FnOnce(Option<&str>) -> R,
    {
        Ok(f(self.table.session()))
    }

    fn set_session(&mut self, client_id: Option<&str>) -> Result<(), Error> {
        self.table.set_session(client_id)
    }

    fn is_received(&self, pkid: NonZero<u16>) -> Result<bool, Error> {
        Ok(self.table.is_received(pkid))
    }

    fn insert_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.table.insert_received(pkid)
    }

    fn remove_received(&mut self, pkid: NonZero<u16>) -> Result<(), Error> {
        self.table.remove_received(pkid);

        Ok(())
    }

    fn clear_received(&mut self) -> Result<(), Error> {
        self.table.clear_received();

        Ok(())
    }
}

/// It never waits.
impl<const SLOTS: usize, const TOPIC: usize, const PAYLOAD: usize, const RECEIVED: usize>
    local::AsyncStore for HeaplessStore<SLOTS, TOPIC, PAYLOAD, RECEIVED>
{
    type Index = Self;

    type Records<'a>
        = NoRecords
    where
        Self: 'a;

    fn parts(&mut self) -> (&mut Self, NoRecords) {
        (self, NoRecords)
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    type TestStore = HeaplessStore<8, 3, 7, 2>;

    crate::store_tests!(TestStore::new, 8);

    /// With the mutable reference, like for a store in a `static`.
    mod by_ref {
        use super::TestStore;

        crate::store_tests!(|| std::boxed::Box::leak(TestStore::new().into()), 8);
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
            let err = store.set(pkid, EntryRef::Publish(publish)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PacketTooBig);
            assert_eq!(store.state(pkid).unwrap(), Some(EntryState::Reserved));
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
