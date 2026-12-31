//! Store on a flash, alone and with the client after a restart.

mod common;

use std::num::NonZero;
use std::ops::Range;

use mcutt_embedded::embassy_futures::block_on;
use mcutt_embedded::embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use mcutt_embedded::embedded_storage_async::nor_flash::NorFlash;
use mcutt_embedded::mcutt_core::bytes::ErrorKind;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::mcutt_store::asynchronous::Index;
use mcutt_embedded::mcutt_store::asynchronous::local::{AsyncStore, Records};
use mcutt_embedded::mcutt_store::conformance::{LocalDriven, reset, session, snapshot};
use mcutt_embedded::mcutt_store::table::SlotTable;
use mcutt_embedded::mcutt_store::{EntryRef, EntryState, PublishRef, Store, StoredQos};
use mcutt_embedded::{
    BlockingFlash, FlashError, FlashRecords, FlashStore, HeaplessStore, Receiver, Sender,
    flash_buffer_size,
};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::flash::{MockFlash, NoPower};
use self::common::*;

const PAGE: usize = 4096;
const PAGES: usize = 4;
const SLOTS: usize = 8;
const RECEIVED: usize = 4;
/// Size of the biggest packet.
const SIZE: usize = 256;
const BUF: usize = flash_buffer_size(SIZE);

type Flash = MockFlash<4, PAGE>;
type AsyncFlashStore<F = Flash> = FlashStore<F, SLOTS, RECEIVED, BUF>;
/// The I/O is done immediately, to use it as the other stores.
type TestStore<F = Flash> = LocalDriven<
    &'static mut Index<SlotTable<SLOTS, RECEIVED>>,
    &'static mut FlashRecords<F, SLOTS, RECEIVED, BUF>,
>;

fn range(flash_pages: Range<usize>) -> Range<u32> {
    u32::try_from(flash_pages.start * PAGE).unwrap()..u32::try_from(flash_pages.end * PAGE).unwrap()
}

fn driven<F: NorFlash>(store: AsyncFlashStore<F>) -> TestStore<F> {
    LocalDriven::new(Box::leak(Box::new(store)).parts())
}

fn try_open<F: NorFlash>(
    flash: F,
    range: Range<u32>,
) -> Result<TestStore<F>, FlashError<F::Error>> {
    block_on(AsyncFlashStore::open(flash, range)).map(driven)
}

fn open_async(flash: &Flash) -> AsyncFlashStore {
    block_on(AsyncFlashStore::open(flash.clone(), range(0..PAGES))).unwrap()
}

fn open(flash: &Flash) -> TestStore {
    driven(open_async(flash))
}

fn new_store() -> TestStore {
    open(&Flash::new(PAGES))
}

mod conformance {
    mcutt_embedded::mcutt_store::store_tests!(super::new_store, 8);
}

/// With a driver that is not async.
mod blocking {
    use super::*;

    fn new_store() -> TestStore<BlockingFlash<Flash>> {
        try_open(BlockingFlash(Flash::new(PAGES)), range(0..PAGES)).unwrap()
    }

    mcutt_embedded::mcutt_store::store_tests!(new_store, 8);
}

fn publish(payload: &[u8]) -> PublishRef<'_> {
    PublishRef {
        topic: "a/è",
        payload,
        qos: StoredQos::ExactlyOnce,
        retain: true,
    }
}

#[test]
fn keeps_the_packets_after_reopening() {
    let flash = Flash::new(PAGES);
    let mut store = open(&flash);
    store.reset(Some("id"));
    let pkids: [_; 6] = std::array::from_fn(|_| store.reserve().unwrap());

    let qos1 = PublishRef {
        topic: "",
        payload: b"\0\xff",
        qos: StoredQos::AtLeastOnce,
        retain: false,
    };
    // Not in the order of the identifiers
    store.set(pkids[3], EntryRef::Publish(qos1)).unwrap();
    store
        .set(pkids[0], EntryRef::Publish(publish(b"")))
        .unwrap();
    store
        .set(pkids[1], EntryRef::Publish(publish(b"removed")))
        .unwrap();
    store.set(pkids[3], EntryRef::Publish(qos1)).unwrap();
    store.set(pkids[2], EntryRef::PubRel).unwrap();
    store.remove(pkids[1]).unwrap();
    store.set(pkids[4], EntryRef::Subscribe).unwrap();
    for received in [9, 7, 8] {
        store.insert_received(pkid(received)).unwrap();
    }
    store.remove_received(pkid(7)).unwrap();

    let expected = snapshot(&store);
    assert_eq!(unacked(&store), [pkids[0], pkids[3], pkids[2]]);

    // Without closing it
    let mut store = open(&flash);
    assert_eq!(snapshot(&store), expected);
    assert_eq!(expected.received, [8, 9]);
    assert_eq!(expected.session.as_deref(), Some("id"));
    for pkid in [pkids[1], pkids[4], pkids[5]] {
        assert_eq!(store.state(pkid).unwrap(), None);
    }

    // The new packets are after the ones stored
    let new = store.reserve().unwrap();
    assert_eq!(new, pkids[1]);
    store.set(new, EntryRef::PubRel).unwrap();
    assert_eq!(unacked(&store).last(), Some(&new));

    // Closed, then erased
    let mut store = open_async(&flash);
    let mut found = Vec::new();
    store
        .unacked(|pkid| {
            found.push(pkid);
            Ok(())
        })
        .unwrap();
    assert_eq!(found, [pkids[0], pkids[3], pkids[2], new]);
    let message = |entry: Option<EntryRef<'_>>| match entry {
        Some(EntryRef::Publish(publish)) => Some(publish.payload.to_vec()),
        _ => None,
    };
    assert_eq!(
        block_on(store.get(pkids[3], message)).unwrap().unwrap(),
        b"\0\xff"
    );
    assert_eq!(block_on(store.get(new, message)).unwrap(), None);
    let store = block_on(AsyncFlashStore::format(store.into_flash(), range(0..PAGES)))
        .map(driven)
        .unwrap();
    assert_eq!(snapshot(&store).packets, []);
    assert_eq!(session(&store), None);
}

#[test]
fn only_what_changes_is_written() {
    let flash = Flash::new(PAGES);
    let mut store = open(&flash);
    store.reset(Some("id"));
    store.insert_received(pkid(1)).unwrap();

    let words = flash.words();
    let reads = flash.reads();
    let reserved = store.reserve().unwrap();
    store.set(reserved, EntryRef::Subscribe).unwrap();
    store.set(reserved, EntryRef::Reserved).unwrap();
    store.remove(reserved).unwrap();
    store.insert_received(pkid(1)).unwrap();
    store.remove_received(pkid(2)).unwrap();
    assert_eq!((flash.words(), flash.reads()), (words, reads));

    open(&flash);
    assert_eq!(flash.words(), words);
}

/// Change of a store, to do the same on another one.
#[derive(Debug, Clone, Copy)]
enum Operation<'a> {
    Reserve,
    Set(NonZero<u16>, EntryRef<'a>),
    Remove(NonZero<u16>),
    InsertReceived(NonZero<u16>),
    RemoveReceived(NonZero<u16>),
}

impl Operation<'_> {
    /// Returns the identifier only if it was reserved.
    fn apply(self, store: &mut impl Store) -> Result<Option<NonZero<u16>>, ErrorKind> {
        match self {
            Operation::Reserve => return store.reserve().map(Some).map_err(|err| err.kind()),
            Operation::Set(id, entry) => store.set(id, entry),
            Operation::Remove(id) => store.remove(id),
            Operation::InsertReceived(id) => store.insert_received(id),
            Operation::RemoveReceived(id) => store.remove_received(id),
        }
        .map(|()| None)
        .map_err(|err| err.kind())
    }
}

/// Changes something in the store, both stores are always changed in the same way.
fn random_operation(
    rand: &mut impl FnMut(u32) -> u32,
    store: &mut TestStore<impl NorFlash + 'static>,
    model: &mut impl Store,
) {
    let id = pkid(u16::try_from(rand(SLOTS as u32) + 1).unwrap());
    let payload = vec![0x42; rand((SIZE - 6 - "a/è".len() + 1) as u32) as usize];
    let entry = match rand(4) {
        0 => EntryRef::PubRel,
        1 => EntryRef::Subscribe,
        _ => EntryRef::Publish(publish(&payload)),
    };

    let operation = match rand(60) {
        0 => {
            let client_id = "i".repeat(rand(65) as usize);
            store.reset(Some(&client_id));
            reset(model, Some(&client_id));

            return;
        }
        rand => rand % 11,
    };
    let operation = match operation {
        0..=2 => Operation::Reserve,
        3..=6 => Operation::Set(id, entry),
        7..=8 => Operation::Remove(id),
        9 => Operation::InsertReceived(id),
        _ => Operation::RemoveReceived(id),
    };

    // Never an error for the space on the flash
    assert_eq!(operation.apply(store), operation.apply(model));
}

/// Pseudo random numbers, always the same.
fn random(mut seed: u64) -> impl FnMut(u32) -> u32 {
    move |max| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);

        u32::try_from(seed >> 33).unwrap() % max
    }
}

/// The smallest number of pages is always enough, whatever is stored.
fn never_full<const WORD: usize, const PAGE: usize>() {
    let (pages, flash, mut store) = (2..100)
        .find_map(|pages| {
            let flash = MockFlash::<WORD, PAGE>::new(pages);
            let range = 0..u32::try_from(pages * PAGE).unwrap();

            match try_open(flash.clone(), range) {
                Ok(store) => Some((pages, flash, store)),
                Err(FlashError::TooSmall) => None,
                Err(err) => panic!("unexpected {err}"),
            }
        })
        .unwrap();
    let mut model = HeaplessStore::<SLOTS, SIZE, SIZE, RECEIVED>::new();
    let mut rand = random(WORD as u64);

    // The worst case, all the packets have the biggest message
    let big = [0; SIZE - 6 - "a/è".len()];
    for _ in 0..SLOTS {
        let pkid = store.reserve().unwrap();
        assert_eq!(model.reserve().unwrap(), pkid);
    }
    for idx in 0..20 * SLOTS {
        let pkid = pkid(u16::try_from(idx % SLOTS + 1).unwrap());
        store.set(pkid, EntryRef::Publish(publish(&big))).unwrap();
        model.set(pkid, EntryRef::Publish(publish(&big))).unwrap();
    }

    for idx in 0..5000 {
        random_operation(&mut rand, &mut store, &mut model);

        if idx % 50 == 0 {
            assert_eq!(snapshot(&store), snapshot(&model));
            // The ones not stored are lost
            store = try_open(flash.clone(), 0..u32::try_from(pages * PAGE).unwrap()).unwrap();
            model.retain(EntryState::is_unacked).unwrap();
            assert_eq!(snapshot(&store), snapshot(&model));
        }
    }

    assert!(flash.erases() > 5 * pages, "{} erases", flash.erases());
}

#[test]
fn never_full_with_small_words() {
    never_full::<1, 4096>();
}

#[test]
fn never_full_with_small_pages() {
    never_full::<4, 1024>();
}

#[test]
fn never_full_with_big_words() {
    never_full::<32, 8192>();
}

/// After each word written, whatever the store is doing.
#[test]
fn power_failure() {
    // Enough to use all the pages
    const OPERATIONS: usize = 60;
    const PAGE: usize = 1024;
    type Flash = MockFlash<16, PAGE>;

    let open = |flash: &Flash| {
        let range = 0..u32::try_from(6 * PAGE).unwrap();

        try_open(flash.clone(), range)
    };
    let mut failures = 0;

    for words in 0.. {
        let flash = Flash::new(6);
        let mut store = open(&flash).unwrap();
        let mut model = HeaplessStore::<SLOTS, SIZE, SIZE, RECEIVED>::new();
        let mut rand = random(7);
        flash.lose_power_after(words);

        let mut lost = false;
        for operation in 0..OPERATIONS {
            let payload = vec![operation as u8; rand(240) as usize];
            let id = match model.reserve() {
                Ok(id) => {
                    assert_eq!(store.reserve().unwrap(), id);
                    id
                }
                Err(_) => pkid(u16::try_from(rand(SLOTS as u32) + 1).unwrap()),
            };

            let operation = match rand(8) {
                0..=4 => Operation::Set(id, EntryRef::Publish(publish(&payload))),
                5 => Operation::Set(id, EntryRef::PubRel),
                6 => Operation::Remove(id),
                _ if model.is_received(id).unwrap() => Operation::RemoveReceived(id),
                _ => Operation::InsertReceived(id),
            };
            let res = operation.apply(&mut store);
            let before = res.is_err().then(|| snapshot(&model));
            if let Err(err) = operation.apply(&mut model) {
                // Too many received, also for the other one
                assert_eq!(res, Err(err));
                continue;
            }

            if let Err(err) = res {
                let after = snapshot(&model);
                assert_eq!(err, ErrorKind::Store);
                assert!(flash.power_on());
                lost = true;

                let mut store = open(&flash).unwrap_or_else(|err| panic!("{words}: {err}"));
                let found = snapshot(&store);
                assert!(
                    before.as_ref() == Some(&found) || found == after,
                    "{words}: {found:?}\n{before:?}\n{after:?}"
                );

                // It still works, also with new pages
                let pkid = unacked(&store).first().copied();
                let pkid = pkid.unwrap_or_else(|| store.reserve().unwrap());
                for payload in 0..40_u8 {
                    store
                        .set(pkid, EntryRef::Publish(publish(&[payload; 200])))
                        .unwrap();
                }
                let expected = snapshot(&store);
                assert_eq!(snapshot(&open(&flash).unwrap()), expected);

                break;
            }
        }

        if !lost {
            assert!(flash.erases() > 0);
            break;
        }
        failures += 1;
    }

    assert!(failures > 200, "{failures} failures");
}

/// The first time that it's opened, or while it's erased.
#[test]
fn power_failure_while_opening() {
    for words in 0..40 {
        let flash = Flash::new(PAGES);
        flash.lose_power_after(words);
        let res = block_on(AsyncFlashStore::format(flash.clone(), range(0..PAGES)));
        if !flash.power_on() {
            res.unwrap();
            assert!(words > 0);
            return;
        }

        let store = open(&flash);
        assert_eq!(snapshot(&store).packets, []);
    }

    panic!("the power is always lost");
}

/// The operations can be done again, the content doesn't change in the meantime.
#[test]
fn failed_operations_are_repeated() {
    let flash = Flash::new(PAGES);
    let mut store = open_async(&flash);
    let (_, records) = store.parts();
    let (first, second) = (pkid(1), pkid(2));
    block_on(records.reset(Some("id"))).unwrap();
    block_on(records.write(first, 1, publish(b"payload"))).unwrap();
    block_on(records.insert_received(first)).unwrap();
    let expected = snapshot(&open(&flash));

    for is_on in [false, true] {
        let left = if is_on { usize::MAX } else { 0 };
        flash.lose_power_after(left);
        for res in [
            block_on(records.read(first, |_| ())),
            block_on(records.write(second, 2, publish(b"other"))),
            block_on(records.write_pubrel(first, 3)),
            block_on(records.remove(first)),
            block_on(records.insert_received(second)),
            block_on(records.remove_received(first)),
        ] {
            assert_eq!(
                res.map_err(|err| err.kind()),
                if is_on { Ok(()) } else { Err(ErrorKind::Store) }
            );
        }
        let res = block_on(records.reset(None));
        assert_eq!(res.is_ok(), is_on);
        flash.power_on();

        let found = snapshot(&open(&flash));
        if is_on {
            assert_eq!(
                (found.packets, found.session, found.received),
                (vec![], None, vec![])
            );
        } else {
            assert_eq!(found, expected);
        }
    }
}

/// Polls a future at most some times, then it's dropped.
fn poll_at_most<F: Future>(polls: &mut usize, future: F) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());

    while let Some(left) = polls.checked_sub(1) {
        *polls = left;
        if let std::task::Poll::Ready(res) = future.as_mut().poll(&mut cx) {
            return Some(res);
        }
    }

    None
}

/// The future is dropped at every possible point, then the same store is used again.
#[test]
fn cancelled_operations() {
    // Enough to use all the pages
    const OPERATIONS: usize = 40;
    const PAGES: usize = 6;
    const PAGE: usize = 1024;
    type Flash = MockFlash<16, PAGE>;

    async fn apply<R: Records>(records: &mut R, seq: u64, operation: Operation<'_>) {
        match operation {
            Operation::Set(id, EntryRef::Publish(publish)) => records.write(id, seq, publish).await,
            Operation::Set(id, _) => records.write_pubrel(id, seq).await,
            Operation::Remove(id) => records.remove(id).await,
            Operation::InsertReceived(id) => records.insert_received(id).await,
            Operation::RemoveReceived(id) => records.remove_received(id).await,
            Operation::Reserve => Ok(()),
        }
        .unwrap();
    }

    let range = 0..u32::try_from(PAGES * PAGE).unwrap();
    let mut cancelled = 0;

    // Not all of them, it's slow
    for max_polls in (1..).step_by(3) {
        let flash = Flash::new(PAGES);
        let mut store = block_on(AsyncFlashStore::open(flash.clone(), range.clone())).unwrap();
        let (_, records) = store.parts();
        let mut model = HeaplessStore::<SLOTS, SIZE, SIZE, RECEIVED>::new();
        while model.reserve().is_ok() {}
        let mut rand = random(7);
        let mut polls = max_polls;
        let mut was_cancelled = false;
        flash.set_pending(1);

        for idx in 0..OPERATIONS {
            let payload = vec![idx as u8; rand(240) as usize];
            let id = pkid(u16::try_from(rand(SLOTS as u32) + 1).unwrap());
            let operation = match rand(8) {
                0..=4 => Operation::Set(id, EntryRef::Publish(publish(&payload))),
                5 => Operation::Set(id, EntryRef::PubRel),
                6 => Operation::Remove(id),
                _ if model.is_received(id).unwrap() => Operation::RemoveReceived(id),
                _ => Operation::InsertReceived(id),
            };
            let before = snapshot(&model);
            if let Operation::Remove(id) = operation {
                // It's never free, to use it again
                model.set(id, EntryRef::Reserved).unwrap();
            } else if operation.apply(&mut model).is_err() {
                // Too many received
                continue;
            }

            let seq = idx as u64 + 1;
            if was_cancelled {
                flash.set_pending(0);
                block_on(apply(records, seq, operation));
            } else if poll_at_most(&mut polls, apply(records, seq, operation)).is_none() {
                was_cancelled = true;
                flash.set_pending(0);

                // Also if the power is lost now. It's a copy, since opening it repairs the flash
                let copy = snapshot(&try_open(flash.copy(), range.clone()).unwrap());
                assert!(
                    copy == before || copy == snapshot(&model),
                    "{max_polls}: {copy:?}\n{before:?}"
                );

                // Done again by the client
                block_on(apply(records, seq, operation));
            }
        }

        let found = snapshot(&try_open(flash.clone(), range.clone()).unwrap());
        assert_eq!(found, snapshot(&model), "{max_polls}");

        if !was_cancelled {
            assert!(flash.erases() > 0);
            break;
        }
        cancelled += 1;
    }

    assert!(cancelled > 200, "{cancelled} cancelled");
}

#[test]
fn invalid_ranges_and_content() {
    let flash = Flash::new(PAGES);
    let error = |range| try_open(flash.clone(), range).unwrap_err();

    assert_eq!(error(range(0..PAGES + 1)), FlashError::Range);
    assert_eq!(error(0..100), FlashError::Range);
    assert_eq!(error(range(0..1)), FlashError::Range);
    assert_eq!(
        block_on(FlashStore::<_, 100, RECEIVED, BUF>::open(
            flash.clone(),
            range(0..2)
        ))
        .unwrap_err(),
        FlashError::TooSmall
    );
    flash.lose_power_after(0);
    assert_eq!(error(range(0..PAGES)), FlashError::Flash(NoPower));
    flash.power_on();
    assert_eq!(flash.words(), 0);

    // The other pages are not used
    let mut store = try_open(flash.clone(), range(1..PAGES)).unwrap();
    for payload in 0..200 {
        store.reset(Some(&payload.to_string()));
    }
    assert!(flash.is_erased(0) && !flash.is_erased(1));

    // With fewer slots
    for _ in 0..SLOTS {
        store.reserve().unwrap();
    }
    store.set(pkid(8), EntryRef::PubRel).unwrap();
    let smaller = || {
        block_on(FlashStore::<_, 2, RECEIVED, BUF>::open(
            flash.clone(),
            range(1..PAGES),
        ))
    };
    assert_eq!(smaller().unwrap_err(), FlashError::Invalid);
    store.remove(pkid(8)).unwrap();
    smaller().unwrap();
}

/// A message damaged after the store was opened is an error, and a clean session can discard it.
#[test]
fn damaged_message() {
    let flash = Flash::new(PAGES);
    let mut store = open(&flash);
    let pkid = store.reserve().unwrap();
    store
        .set(pkid, EntryRef::Publish(publish(b"a message")))
        .unwrap();

    assert_eq!(flash.replace(b"message", b"massage"), 1);
    let err = store.get(pkid, |_| ()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Store);

    store.reset(None);
    assert_eq!(store.state(pkid).unwrap(), None);
    assert_eq!(unacked(&open(&flash)), []);
}

#[test]
fn unsupported_version() {
    let flash = Flash::new(PAGES);
    open(&flash);

    // The key and the content
    let record = |version| [1, 0, 0, 0, version];
    let crc = |version| crc32(&record(version)).to_le_bytes();
    assert_eq!(flash.replace(&record(1), &record(2)), 1);
    assert_eq!(flash.replace(&crc(1), &crc(2)), 1);

    let err = try_open(flash.clone(), range(0..PAGES)).unwrap_err();
    assert_eq!(err, FlashError::Version(2));
    block_on(AsyncFlashStore::format(flash.clone(), range(0..PAGES))).unwrap();
    open(&flash);
}

/// The CRC of `sequential-storage`, for the records where it doesn't need to be adapted.
fn crc32(data: &[u8]) -> u32 {
    let crc = data.iter().fold(0xEEEE_EEEE, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc: u32, _| {
            (crc >> 1) ^ (0x82F6_3B78 * (crc & 1))
        })
    });

    !crc
}

#[test]
fn too_big_for_the_buffer() {
    let flash = Flash::new(PAGES);
    let mut store = open(&flash);
    let pkid = store.reserve().unwrap();
    let words = flash.words();

    let err = store
        .set(pkid, EntryRef::Publish(publish(&[0; BUF])))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PacketTooBig);
    let err = store.set_session(Some(&"a".repeat(65))).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotEnoughSpace);
    for id in 1..=4 {
        store.insert_received(self::pkid(id)).unwrap();
    }
    let received = flash.words();
    let err = store.insert_received(self::pkid(5)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Store);

    assert_eq!(flash.words(), received);
    assert!(received > words);
    assert_eq!(store.state(pkid).unwrap(), Some(EntryState::Reserved));
}

type FlashClient =
    mcutt_embedded::Client<'static, CriticalSectionRawMutex, AsyncFlashStore, SIZE, SIZE>;

/// Builds a client with the packets on the flash, as after a restart.
fn restart(flash: &Flash, max_inflight: u16) -> &'static mut FlashClient {
    let client = builder()
        .max_inflight(NonZero::new(max_inflight).unwrap())
        .store(open_async(flash))
        .build()
        .unwrap();

    Box::leak(Box::new(client))
}

/// Connects a client that is never dropped.
macro_rules! connect {
    ($client:expr, $broker:expr, $session_present:expr) => {{
        let duplex = $client
            .duplex(Box::leak(Box::new(connector(&$broker))))
            .unwrap();
        let (mut reader, writer) = Box::leak(Box::new(duplex)).split();
        let accept = $broker.accept_later(connack($session_present, 0));
        reader.connect().await.unwrap();

        (reader, writer, accept.await.unwrap().0)
    }};
}

/// Only the packets in flight are stored, and all of them are sent again before the new ones.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn sends_again_the_packets_after_a_restart() {
    let flash = Flash::new(PAGES);
    let broker = AsyncBroker::new();
    let (reader, writer, mut peer) = connect!(restart(&flash, 3), broker, false);

    // The biggest packet
    let big = [b'x'; SIZE - 3 - 2 - 3 - 2];
    let payloads: [&[u8]; 3] = [b"first", &big, b"third"];
    for payload in payloads {
        send_publish(&writer, payload, qos1).await;
    }
    let sent = peer.expect_pkids("PUBLISH", 3).await;
    let reads = flash.reads();

    // They wait for an acknowledgement, and then for a connection
    let words = flash.words();
    let pkid = writer.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"waiting").qos(qos1(pkid));
    tokio::time::timeout(SHORT, writer.publish(publish))
        .await
        .unwrap_err();
    // Too big to be sent, so it's never stored
    let too_big = [b'x'; SIZE - 3 - 2 - 3 - 2 + 1];
    let err = writer
        .publish(PublishBuilder::new("a/b", &too_big).qos(qos1(pkid)))
        .await
        .unwrap_err();
    assert_eq!(err.mqtt_kind(), Some(ErrorKind::PacketTooBig));
    let mut reader = reader;
    drop(peer);
    reader.recv().await.unwrap_err();
    tokio::time::timeout(SHORT, writer.publish(publish))
        .await
        .unwrap_err();
    assert_eq!((flash.words(), flash.reads()), (words, reads));
    assert_eq!(unacked(&open(&flash)).len(), 3);

    // Also with a lower limit
    let (mut reader, writer, mut peer) = connect!(restart(&flash, 2), broker, true);
    let next = writer.reserve_pkid().unwrap();
    let send = async {
        let publish = PublishBuilder::new("a/b", b"new").qos(qos1(next));
        writer.publish(publish).await.unwrap();
    };
    let recv = async {
        for acked in &sent[..2] {
            let packet = reader.recv().await.unwrap();
            assert!(matches!(packet, Packet::PubAck(_)), "{packet} for {acked}");
        }
        // The PUBLISH is written by the other future
        std::future::pending::<()>().await;
    };
    let server = async {
        for (pkid, payload) in sent.iter().zip(payloads) {
            let packet = peer.expect_packet("PUBLISH").await;
            assert_eq!(packet.pkid(), *pkid);
            let publish = packet.publish();
            assert!(publish.dup, "without DUP: {publish:?}");
            assert_eq!(publish.payload, payload);
        }
        for pkid in &sent[..2] {
            peer.assert_no_packet(SHORT).await;
            peer.send(&puback(*pkid)).await;
        }
        let packet = peer.expect_packet("PUBLISH").await;
        assert_eq!(packet.pkid(), next.get());
        assert_eq!(packet.publish().payload, b"new");
    };
    tokio::select! {
        () = recv => {}
        ((), ()) = async { tokio::join!(send, server) } => {}
    }
}

/// If the Server lost the Session the packets are discarded, also from the flash.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn packets_are_discarded_if_the_session_is_lost() {
    let flash = Flash::new(PAGES);
    let broker = AsyncBroker::new();
    let (_reader, writer, _peer) = connect!(restart(&flash, 3), broker, false);
    for qos in [qos1, qos2] {
        send_publish(&writer, b"payload", qos).await;
    }
    assert_eq!(unacked(&open(&flash)).len(), 2);

    let (mut reader, _writer, mut peer) = connect!(restart(&flash, 3), broker, false);
    recv_ping(&mut reader, &mut peer).await;
    peer.assert_no_packet(SHORT).await;
    let store = open(&flash);
    assert_eq!(unacked(&store), []);
    assert_eq!(session(&store).as_deref(), Some(CLIENT_ID));
}

/// The message is on the flash until the application handled the PUBREC.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn pubrec_before_a_restart() {
    for handled in [false, true] {
        let flash = Flash::new(PAGES);
        let broker = AsyncBroker::new();
        let (mut reader, writer, mut peer) = connect!(restart(&flash, 3), broker, false);
        let sent = send_publish(&writer, b"payload", qos2).await;
        peer.expect_packet("PUBLISH").await;
        peer.send(&pubrec(sent.get())).await;
        assert!(matches!(reader.recv().await.unwrap(), Packet::PubRec(_)));
        if handled {
            recv_ping(&mut reader, &mut peer).await;
            assert_eq!(peer.expect_packet("PUBREL").await.pkid(), sent.get());
        }

        let (mut reader, _writer, mut peer) = connect!(restart(&flash, 3), broker, true);
        recv_ping(&mut reader, &mut peer).await;
        if handled {
            assert_eq!(peer.expect_packet("PUBREL").await.pkid(), sent.get());
        } else {
            assert_publish(&mut peer, sent, true, b"payload").await;
        }
        peer.assert_no_packet(SHORT).await;
    }
}

/// The connection is lost if a message can't be read, a clean session discards it.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn clean_session_discards_a_damaged_message() {
    let flash = Flash::new(PAGES);
    let broker = AsyncBroker::new();
    let (_reader, writer, _peer) = connect!(restart(&flash, 3), broker, false);
    send_publish(&writer, b"a message", qos1).await;

    // It's read when it's opened, before the damage
    let client = restart(&flash, 3);
    let store = open_async(&flash);
    assert_eq!(flash.replace(b"message", b"massage"), 1);
    let (mut reader, _writer, mut peer) = connect!(client, broker, true);
    let err = reader.recv().await.unwrap_err();
    assert_eq!(err.mqtt_kind(), Some(ErrorKind::Store));
    peer.assert_closed().await;

    let client: FlashClient = builder().clean_session().store(store).build().unwrap();
    let (mut reader, writer, mut peer) = connect!(Box::leak(Box::new(client)), broker, false);
    recv_ping(&mut reader, &mut peer).await;
    send_publish(&writer, b"new", qos1).await;
    assert_eq!(
        peer.expect_packet("PUBLISH").await.publish().payload,
        b"new"
    );
}

/// The state is not locked while the flash is slow, and the other tasks run.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn other_futures_run_while_writing() {
    let flash = Flash::new(PAGES);
    let broker = AsyncBroker::new();
    let (mut reader, writer, mut peer) = connect!(restart(&flash, 3), broker, false);
    let pkid = writer.reserve_pkid().unwrap();
    flash.set_pending(20);

    let words = flash.words();
    let (mut turns, mut received) = (0, 0);
    let publish = writer.publish(PublishBuilder::new("a/b", b"slow").qos(qos1(pkid)));
    let others = async {
        loop {
            let reserved = writer.reserve_pkid().unwrap();
            writer.release_pkid(reserved).unwrap();
            turns += 1;
            tokio::task::yield_now().await;
        }
    };
    let recv = async {
        loop {
            reader.recv().await.unwrap();
            received += 1;
        }
    };
    peer.send(&pingresp()).await;
    tokio::select! {
        res = publish => res.unwrap(),
        () = others => {}
        () = recv => {}
    }

    let written = flash.words() - words;
    assert!(turns >= 20 * written, "{turns} turns, {written} words");
    assert_eq!(received, 1);
    assert_publish(&mut peer, pkid, false, b"slow").await;
}

/// The other events of the connection don't cancel an operation, or the flash would wear for nothing.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn received_packets_dont_cancel_a_write() {
    let mut words = Vec::new();

    for pings in [0, 50] {
        let flash = Flash::new(PAGES);
        let broker = AsyncBroker::new();
        let (mut reader, writer, mut peer) = connect!(restart(&flash, 3), broker, false);
        let sent = send_publish(&writer, b"payload", qos2).await;
        peer.expect_packet("PUBLISH").await;
        peer.send(&pubrec(sent.get())).await;
        reader.recv().await.unwrap();

        let before = flash.words();
        flash.set_pending(50);
        let server = async {
            for _ in 0..pings {
                peer.send(&pingresp()).await;
                tokio::task::yield_now().await;
            }
            peer.expect_packet("PUBREL").await
        };
        let recv = async {
            loop {
                reader.recv().await.unwrap();
            }
        };
        tokio::select! {
            pubrel = server => assert_eq!(pubrel.pkid(), sent.get()),
            () = recv => {}
        }
        words.push(flash.words() - before);
    }

    assert!(words[0] > 0);
    assert_eq!(words[0], words[1]);
}

/// Nothing is sent if the future is dropped while writing, and the identifier can be used again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_dropped_while_writing() {
    let flash = Flash::new(PAGES);
    let broker = AsyncBroker::new();
    let (mut reader, writer, mut peer) = connect!(restart(&flash, 3), broker, false);
    let pkid = writer.reserve_pkid().unwrap();
    flash.set_pending(1);

    // Polled one more time each time, until it's sent
    let mut polls = 0;
    loop {
        let publish = writer.publish(PublishBuilder::new("a/b", b"message").qos(qos1(pkid)));
        polls += 1;
        let mut left = polls;
        if let Some(res) = poll_at_most(&mut left, publish) {
            res.unwrap();
            break;
        }
    }
    assert!(polls > 5, "{polls}");
    assert_publish(&mut peer, pkid, false, b"message").await;
    peer.assert_no_packet(SHORT).await;

    // What was already written is removed with its identifier
    for polls in 1..8 {
        let other = writer.reserve_pkid().unwrap();
        let publish = writer.publish(PublishBuilder::new("a/b", b"dropped").qos(qos1(other)));
        let mut left = polls;
        assert!(poll_at_most(&mut left, publish).is_none());
        writer.release_pkid(other).unwrap();
    }
    for _ in 0..2 {
        recv_ping(&mut reader, &mut peer).await;
    }
    assert_eq!(unacked(&open(&flash)), [pkid]);
}
