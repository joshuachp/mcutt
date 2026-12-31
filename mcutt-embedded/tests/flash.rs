//! Store on a flash, alone and with the client after a restart.

mod common;

use std::num::NonZero;
use std::ops::Range;

use mcutt_embedded::embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use mcutt_embedded::mcutt_core::bytes::ErrorKind;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::mcutt_store::conformance::{session, unacked};
use mcutt_embedded::mcutt_store::{EntryRef, EntryState, PublishRef, Store, StoredQos};
use mcutt_embedded::{FlashError, FlashStore, HeaplessStore, Receiver, Sender, flash_buffer_size};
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
type TestStore<F = Flash> = FlashStore<F, SLOTS, RECEIVED, BUF>;

fn range(flash_pages: Range<usize>) -> Range<u32> {
    u32::try_from(flash_pages.start * PAGE).unwrap()..u32::try_from(flash_pages.end * PAGE).unwrap()
}

fn open(flash: &Flash) -> TestStore {
    TestStore::open(flash.clone(), range(0..PAGES)).unwrap()
}

fn new_store() -> TestStore {
    open(&Flash::new(PAGES))
}

mod conformance {
    mcutt_embedded::mcutt_store::store_tests!(super::new_store, 8);
}

/// With the mutable reference, like for a store in a `static`.
mod by_ref {
    mcutt_embedded::mcutt_store::store_tests!(|| Box::leak(super::new_store().into()), 8);
}

fn pkid(pkid: u16) -> NonZero<u16> {
    NonZero::new(pkid).unwrap()
}

fn publish(payload: &[u8]) -> PublishRef<'_> {
    PublishRef {
        topic: "a/è",
        payload,
        qos: StoredQos::ExactlyOnce,
        retain: true,
    }
}

/// Everything that is kept after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    /// In order, with the debug format of the entry.
    packets: Vec<(NonZero<u16>, String)>,
    session: Option<String>,
    received: Vec<u16>,
}

fn snapshot(store: &impl Store) -> Snapshot {
    Snapshot {
        packets: unacked(store)
            .into_iter()
            .map(|pkid| (pkid, store.get(pkid, |entry| format!("{entry:?}")).unwrap()))
            .collect(),
        session: session(store),
        received: (1..100)
            .filter(|id| store.is_received(pkid(*id)).unwrap())
            .collect(),
    }
}

#[test]
fn keeps_the_packets_after_reopening() {
    let flash = Flash::new(PAGES);
    let mut store = open(&flash);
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
    store.set_session(Some("id")).unwrap();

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
    let flash = store.into_flash();
    let store = TestStore::format(flash, range(0..PAGES)).unwrap();
    assert_eq!(snapshot(&store).packets, []);
    assert_eq!(session(&store), None);
}

#[test]
fn only_what_changes_is_written() {
    let flash = Flash::new(PAGES);
    let mut store = open(&flash);
    store.insert_received(pkid(1)).unwrap();
    store.set_session(Some("id")).unwrap();

    let words = flash.words();
    let reads = flash.reads();
    let reserved = store.reserve().unwrap();
    store.set(reserved, EntryRef::Subscribe).unwrap();
    store.set(reserved, EntryRef::Reserved).unwrap();
    store.remove(reserved).unwrap();
    store.insert_received(pkid(1)).unwrap();
    store.remove_received(pkid(2)).unwrap();
    store.set_session(Some("id")).unwrap();
    assert_eq!((flash.words(), flash.reads()), (words, reads));

    drop(open(&flash));
    assert_eq!(flash.words(), words);
}

/// Changes something in the store, both stores are always changed in the same way.
fn random_operation(
    rand: &mut impl FnMut(u32) -> u32,
    store: &mut impl Store,
    model: &mut impl Store,
) {
    fn both<T: PartialEq + std::fmt::Debug, A: Store, B: Store>(
        store: &mut A,
        model: &mut B,
        first: impl FnOnce(&mut A) -> Result<T, mcutt_embedded::mcutt_core::bytes::Error>,
        second: impl FnOnce(&mut B) -> Result<T, mcutt_embedded::mcutt_core::bytes::Error>,
    ) {
        let res = first(store).map_err(|err| err.kind());
        // Never for the space on the flash
        assert_eq!(res, second(model).map_err(|err| err.kind()));
    }

    let id = pkid(u16::try_from(rand(SLOTS as u32) + 1).unwrap());
    let payload = vec![0x42; rand((SIZE - 6 - "a/è".len() + 1) as u32) as usize];
    let entry = match rand(4) {
        0 => EntryRef::PubRel,
        1 => EntryRef::Subscribe,
        _ => EntryRef::Publish(publish(&payload)),
    };

    match rand(12) {
        0..=2 => both(store, model, |s| s.reserve(), |s| s.reserve()),
        3..=6 => both(store, model, |s| s.set(id, entry), |s| s.set(id, entry)),
        7..=8 => both(store, model, |s| s.remove(id), |s| s.remove(id)),
        9 => both(
            store,
            model,
            |s| s.insert_received(id),
            |s| s.insert_received(id),
        ),
        10 => both(
            store,
            model,
            |s| s.remove_received(id),
            |s| s.remove_received(id),
        ),
        _ => {
            let id = "i".repeat(rand(65) as usize);
            both(
                store,
                model,
                |s| s.set_session(Some(&id)),
                |s| s.set_session(Some(&id)),
            );
        }
    }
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

            match TestStore::open(flash.clone(), range) {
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
            store =
                TestStore::open(flash.clone(), 0..u32::try_from(pages * PAGE).unwrap()).unwrap();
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

        TestStore::open(flash.clone(), range)
    };
    let mut failures = 0;

    for words in 0.. {
        let flash = Flash::new(6);
        let mut store = open(&flash).unwrap();
        let mut model = HeaplessStore::<SLOTS, SIZE, SIZE, RECEIVED>::new();
        let mut rand = random(7);
        flash.lose_power_after(words);

        let mut before = snapshot(&model);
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

            let kind = rand(8);
            let res = match kind {
                0..=4 => store.set(id, EntryRef::Publish(publish(&payload))),
                5 => store.set(id, EntryRef::PubRel),
                6 => store.remove(id),
                _ if model.is_received(id).unwrap() => store.remove_received(id),
                _ => store.insert_received(id),
            };
            match kind {
                0..=4 => model.set(id, EntryRef::Publish(publish(&payload))),
                5 => model.set(id, EntryRef::PubRel),
                6 => model.remove(id),
                _ if model.is_received(id).unwrap() => model.remove_received(id),
                _ => match model.insert_received(id) {
                    // Also in the other one
                    Err(_) if res.is_err() => continue,
                    res => res,
                },
            }
            .unwrap();
            let after = snapshot(&model);

            if let Err(err) = res {
                assert_eq!(err.kind(), ErrorKind::Store);
                assert!(flash.power_on());
                lost = true;

                let mut store = open(&flash).unwrap_or_else(|err| panic!("{words}: {err}"));
                let found = snapshot(&store);
                assert!(
                    found == before || found == after,
                    "{words}: {found:?}\n{before:?}\n{after:?}"
                );

                // It still works, also with new pages
                for payload in 0..40_u8 {
                    store.set_session(Some(&payload.to_string())).unwrap();
                    if let Some(pkid) = unacked(&store).first() {
                        store
                            .set(*pkid, EntryRef::Publish(publish(&[payload; 200])))
                            .unwrap();
                    }
                }
                let expected = snapshot(&store);
                assert_eq!(snapshot(&open(&flash).unwrap()), expected);

                break;
            }

            before = after;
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
        let res = TestStore::format(flash.clone(), range(0..PAGES));
        if !flash.power_on() {
            res.unwrap();
            assert!(words > 0);
            return;
        }

        let store = TestStore::open(flash.clone(), range(0..PAGES)).unwrap();
        assert_eq!(snapshot(&store).packets, []);
    }

    panic!("the power is always lost");
}

#[test]
fn failed_writes_change_nothing() {
    let flash = Flash::new(PAGES);
    let mut store = open(&flash);
    let first = store.reserve().unwrap();
    let reserved = store.reserve().unwrap();
    let message = EntryRef::Publish(publish(b"payload"));
    store.set(first, message).unwrap();
    store.insert_received(first).unwrap();
    store.set_session(Some("id")).unwrap();
    let expected = snapshot(&store);

    flash.lose_power_after(0);
    for res in [
        store.set(first, EntryRef::PubRel),
        store.set(first, EntryRef::Reserved),
        store.set(reserved, message),
        store.remove(first),
        store.retain(|_| false),
        store.insert_received(reserved),
        store.remove_received(first),
        store.clear_received(),
        store.set_session(None),
        store.get(first, |_| ()),
    ] {
        assert_eq!(res.unwrap_err().kind(), ErrorKind::Store);
    }
    flash.power_on();

    assert_eq!(snapshot(&store), expected);
    assert_eq!(store.state(first).unwrap(), Some(EntryState::PubRec));
}

#[test]
fn invalid_ranges_and_content() {
    let flash = Flash::new(PAGES);
    let error = |range| TestStore::open(flash.clone(), range).unwrap_err();

    assert_eq!(error(range(0..PAGES + 1)), FlashError::Range);
    assert_eq!(error(0..100), FlashError::Range);
    assert_eq!(error(range(0..1)), FlashError::Range);
    assert_eq!(
        FlashStore::<_, 100, RECEIVED, BUF>::open(flash.clone(), range(0..2)).unwrap_err(),
        FlashError::TooSmall
    );
    flash.lose_power_after(0);
    assert_eq!(error(range(0..PAGES)), FlashError::Flash(NoPower));
    flash.power_on();
    assert_eq!(flash.words(), 0);

    // The other pages are not used
    let mut store = TestStore::open(flash.clone(), range(1..PAGES)).unwrap();
    for payload in 0..200 {
        store.set_session(Some(&payload.to_string())).unwrap();
    }
    assert!(flash.is_erased(0) && !flash.is_erased(1));

    // With fewer slots
    for _ in 0..SLOTS {
        store.reserve().unwrap();
    }
    store.set(pkid(8), EntryRef::PubRel).unwrap();
    let smaller = || FlashStore::<_, 2, RECEIVED, BUF>::open(flash.clone(), range(1..PAGES));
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

    store.retain(|_| false).unwrap();
    assert_eq!(store.state(pkid).unwrap(), None);
    assert_eq!(unacked(&open(&flash)), []);
}

#[test]
fn unsupported_version() {
    let flash = Flash::new(PAGES);
    drop(open(&flash));

    // The key and the content
    let record = |version| [1, 0, 0, 0, version];
    let crc = |version| crc32(&record(version)).to_le_bytes();
    assert_eq!(flash.replace(&record(1), &record(2)), 1);
    assert_eq!(flash.replace(&crc(1), &crc(2)), 1);

    let err = TestStore::open(flash.clone(), range(0..PAGES)).unwrap_err();
    assert_eq!(err, FlashError::Version(2));
    TestStore::format(flash.clone(), range(0..PAGES)).unwrap();
    drop(open(&flash));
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

type FlashClient = mcutt_embedded::Client<'static, CriticalSectionRawMutex, TestStore, SIZE, SIZE>;

/// Builds a client with the packets on the flash, as after a restart.
fn restart(flash: &Flash, max_inflight: u16) -> &'static mut FlashClient {
    let client = builder()
        .max_inflight(NonZero::new(max_inflight).unwrap())
        .store(open(flash))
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
