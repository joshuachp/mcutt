//! Session state of the Client: stored between the connections, and sent again.

mod common;

use std::num::NonZero;
use std::time::Duration;

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::mcutt_store::{
    EntryRef, EntryState, MemoryStore, PublishRef, SqliteStore, Store, StoredQos,
};
use mcutt_tokio::{Options, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

/// Returns the path of a new database, that is deleted with the directory.
fn database() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcutt.db");

    (dir, path)
}

/// Payload of the packets that are too many for the socket buffers.
const BIG: usize = 4 * 1024 * 1024;
const BIG_COUNT: usize = 8;
/// Timeout to read a packet of [`BIG`] bytes.
const BIG_WAIT: Duration = Duration::from_secs(8);

/// Asserts that a PUBLISH is sent again with the original identifier.
async fn assert_resent(peer: &mut AsyncPeer, pkid: NonZero<u16>, qos: u8, payload: &[u8]) {
    let publish = peer.expect_packet("PUBLISH").await.publish();

    assert_eq!(
        (publish.pkid, publish.qos, publish.dup),
        (Some(pkid.get()), qos, true)
    );
    assert_eq!(publish.payload, payload);
}

/// Returns a store with packets not acknowledged, too big for the socket buffers.
fn big_store() -> (MemoryStore, Vec<NonZero<u16>>) {
    let mut store = MemoryStore::new();
    store.set_session(Some(CLIENT_ID)).unwrap();
    let payload = vec![0x42; BIG];

    let pkids = (0..BIG_COUNT)
        .map(|_| {
            let pkid = store.reserve().unwrap();
            let publish = PublishRef {
                topic: "a/b",
                payload: &payload,
                qos: StoredQos::AtLeastOnce,
                retain: false,
            };
            store.set(pkid, EntryRef::Publish(publish)).unwrap();

            pkid
        })
        .collect();

    (store, pkids)
}

/// Asserts that the packets of [`big_store`] are sent again.
async fn assert_big_resent(peer: &mut AsyncPeer, pkids: &[NonZero<u16>]) {
    for pkid in pkids {
        let publish = peer
            .next_packet(BIG_WAIT)
            .await
            .expect("big PUBLISH")
            .publish();

        assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), true));
        assert_eq!(publish.payload.len(), BIG);
    }
}

/// [MQTT-4.4.0-1] On reconnect with CleanSession 0, unacknowledged PUBLISH and PUBREL MUST be
/// re-sent with their original Packet Identifiers.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_4_0_1_resend_on_reconnect() {
    let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false).await;

    let acked = send_publish(&client, b"acked", qos1).await;
    let first = send_publish(&client, b"first", qos1).await;
    let released = send_publish(&client, b"released", qos2).await;
    let second = send_publish(&client, b"second", qos2).await;

    peer.send(&puback(acked.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
    peer.send(&pubrec(released.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));

    // The connection is lost
    peer.shutdown();
    assert!(client.recv().await.is_err());

    let (_broker, mut client, mut peer) = resume(client.into_store().await, true).await;

    // The packets are sent again while receiving
    assert!(tokio::time::timeout(SHORT, client.recv()).await.is_err());

    // The PUBLISH MUST NOT be sent again after the PUBREL [MQTT-4.3.3-1]
    let rel = peer.expect_packet("PUBREL").await;
    assert_eq!((rel.header, rel.pkid()), (0x62, released.get()));
    assert_resent(&mut peer, first, 1, b"first").await;
    assert_resent(&mut peer, second, 2, b"second").await;
    peer.assert_no_packet(SHORT).await;

    // The flows are completed on the new connection
    peer.send(&pubcomp(released.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));
    peer.send(&puback(first.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
    recv_pubrec(&mut client, &mut peer, second.get()).await;
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), second.get());
    peer.send(&pubcomp(second.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));

    assert_eq!(unacked(&client.into_store().await), []);
}

/// [MQTT-4.6.0-1] Re-sent PUBLISH packets MUST be in the original order.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_6_0_1_resend_in_order() {
    let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false).await;

    let one = send_publish(&client, b"1", qos1).await;
    let two = send_publish(&client, b"2", qos2).await;
    peer.send(&puback(one.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
    recv_ping(&mut client, &mut peer).await;
    let three = send_publish(&client, b"3", qos1).await;
    assert_eq!(three, one, "the identifiers are not in the order sent");

    // It's still the same order after many connections
    let mut store = client.into_store().await;
    for _ in 0..2 {
        let (_broker, client, mut peer) = resume(store, true).await;
        let new = send_publish(&client, b"new", qos1).await;

        assert_resent(&mut peer, two, 2, b"2").await;
        assert_resent(&mut peer, three, 1, b"3").await;

        // A new packet is sent after them
        let publish = peer.expect_packet("new PUBLISH").await.publish();
        assert_eq!((publish.pkid, publish.dup), (Some(new.get()), false));

        store = client.into_store().await;
        store.remove(new).unwrap();
    }
}

/// [MQTT-4.6.0-4] The PUBREL packets MUST be in the order of the PUBREC, also when sent again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_6_0_4_resend_pubrel_in_order() {
    let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false).await;

    let mut pkids = Vec::new();
    for _ in 0..3 {
        pkids.push(send_publish(&client, b"payload", qos2).await);
    }
    for i in [2, 0] {
        peer.send(&pubrec(pkids[i].get())).await;
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
    }

    let (_broker, mut client, mut peer) = resume(client.into_store().await, true).await;
    recv_pubrec(&mut client, &mut peer, pkids[1].get()).await;

    let rels: Vec<_> = peer
        .remaining_packets(SHORT)
        .await
        .iter()
        .filter(|pkt| pkt.header == 0x62)
        .map(|pkt| pkt.pkid())
        .collect();
    assert_eq!(rels, [pkids[2], pkids[0], pkids[1]].map(NonZero::get));
}

/// [MQTT-2.3.1-3] A re-sent Control Packet MUST use the same Packet Identifier, that is not
/// available until the acknowledgement.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_2_3_1_3_resend_uses_same_pkid() {
    let (_broker, client, _peer) = resume(MemoryStore::new(), false).await;
    let pkid = send_publish(&client, b"payload", qos1).await;

    let (_broker, client, mut peer) = resume(client.into_store().await, true).await;
    assert_ne!(client.reserve_pkid().unwrap(), pkid);
    assert_resent(&mut peer, pkid, 1, b"payload").await;
}

/// [MQTT-3.1.2-4] With CleanSession 0 the Client MUST store the Session after disconnecting.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_4_client_stores_session() {
    let (_broker, client, _peer) = resume(MemoryStore::new(), false).await;
    let pkid = send_publish(&client, b"payload", qos1).await;
    client.disconnect().await.unwrap();

    let store = client.into_store().await;
    assert!(store.session(|id| id == Some(CLIENT_ID)).unwrap());
    assert_eq!(unacked(&store), [pkid]);
}

/// [MQTT-3.1.2-6] With CleanSession 1 the Client MUST discard any previous Session, and its state
/// MUST NOT be reused in any subsequent Session.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_6_client_discards_session() {
    let clean = builder().clean_session();

    let (_broker, client, _peer) = resume(MemoryStore::new(), false).await;
    let sent = send_publish(&client, b"persistent", qos1).await;
    let reserved = client.reserve_pkid().unwrap();

    let (_broker, client, mut peer) =
        connect_with_store(client.into_store().await, clean, false).await;
    peer.assert_no_packet(SHORT).await;
    send_publish(&client, b"clean", qos1).await;

    let (_broker, client, mut peer) = resume(client.into_store().await, false).await;
    peer.assert_no_packet(SHORT).await;

    let store = client.into_store().await;
    assert_eq!(store.state(sent).unwrap(), None);
    // It's only used by the application
    assert_eq!(store.state(reserved).unwrap(), Some(EntryState::Reserved));
}

/// [MQTT-3.1.3-2] The ClientId MUST be used to identify the Session state.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_3_2_client_id_identifies_session() {
    let (_broker, client, _peer) = resume(MemoryStore::new(), false).await;
    send_publish(&client, b"payload", qos1).await;

    let err = builder_for("other")
        .store(client.into_store().await)
        .build()
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Invalid);

    // It can be discarded explicitly
    let (_broker, client, _peer) = resume(MemoryStore::new(), false).await;
    let pkid = send_publish(&client, b"payload", qos1).await;
    let store = client.into_store().await;
    assert_eq!(unacked(&store), [pkid]);
    let other = builder_for("other");
    let (_broker, client, _peer) = connect_with_store(store, other.clean_session(), false).await;
    assert_eq!(unacked(&client.into_store().await), []);
}

/// [MQTT-3.2.2-1] With CleanSession 1 the Session Present MUST be 0, otherwise it's a protocol
/// violation.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_2_2_1_client_rejects_session_present_with_clean_session() {
    let (res, mut peer) = connect_answered(builder().clean_session(), connack(true, 0)).await;

    assert!(res.is_err());
    peer.assert_closed().await;
}

/// [MQTT-4.1.0-1] The Client MUST store Session state for the entire Session, so a PUBLISH with QoS 2
/// is not delivered again on a new connection [MQTT-4.3.3-2].
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_1_0_1_client_stores_session_state() {
    let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false).await;
    peer.send(&publish_qos2("a/b", 9, false, b"payload")).await;
    recv_and_ack(&mut client).await;

    let (_broker, mut client, mut peer) = resume(client.into_store().await, true).await;
    peer.send(&publish_qos2("a/b", 9, true, b"payload")).await;
    peer.send(&pubrel(9)).await;

    assert!(matches!(client.recv().await.unwrap(), Packet::PubRel(_)));
    let rec = peer.expect_packet("PUBREC").await;
    assert_eq!((rec.header, rec.pkid()), (0x50, 9));
    assert_eq!(peer.expect_packet("PUBCOMP").await.header, 0x70);

    // Released, so it's a new one
    let (_broker, mut client, mut peer) = resume(client.into_store().await, true).await;
    peer.send(&publish_qos2("a/b", 9, false, b"new")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"new");
}

/// [MQTT-4.3.3-2] A PUBLISH the application didn't acknowledge MUST be delivered again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_3_2_unacked_qos2_is_delivered_again() {
    let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false).await;
    peer.send(&publish_qos2("a/b", 9, false, b"payload")).await;
    recv_publish(&mut client).await;

    let (_broker, mut client, mut peer) = resume(client.into_store().await, true).await;
    peer.send(&publish_qos2("a/b", 9, true, b"payload")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"payload");
}

/// [MQTT-4.3.3-2] If the Server lost the Session, the same identifier is for a new message.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_3_2_qos2_is_new_without_session_present() {
    let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false).await;
    peer.send(&publish_qos2("a/b", 9, false, b"old")).await;
    recv_and_ack(&mut client).await;

    let (_broker, mut client, mut peer) = resume(client.into_store().await, false).await;
    peer.send(&publish_qos2("a/b", 9, false, b"new")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"new");
}

/// [MQTT-4.1.0-2] A Session MUST last at least as long as the Network Connection, also with
/// CleanSession 1.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_1_0_2_session_lasts_for_connection() {
    let (_broker, mut client, mut peer) = default_client().await;

    let sent = send_publish(&client, b"payload", qos2).await;
    peer.expect_packet("PUBLISH").await;
    peer.send(&publish_qos2("a/b", 9, false, b"payload")).await;
    recv_and_ack(&mut client).await;
    assert_eq!(peer.expect_packet("PUBREC").await.pkid(), 9);

    for _ in 0..10 {
        recv_ping(&mut client, &mut peer).await;
    }

    // Both flows continue from the same state
    peer.send(&publish_qos2("a/b", 9, true, b"payload")).await;
    recv_pubrec(&mut client, &mut peer, sent.get()).await;
    assert_eq!(peer.expect_packet("PUBREC").await.pkid(), 9);
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), sent.get());
}

/// Receiving doesn't wait for the packets to be sent again, and continues to send them.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn recv_while_sending_again_many_big_packets() {
    let (store, pkids) = big_store();
    // It doesn't wait for the peer to read them
    let (_broker, mut client, mut peer) = resume(store, true).await;

    peer.send(&publish_qos0("a/b", b"payload")).await;
    assert_eq!(recv_publish(&mut client).await.1, b"payload");
    // Dropped while writing
    assert!(tokio::time::timeout(SHORT, client.recv()).await.is_err());

    let recv = tokio::spawn(async move {
        assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

        client
    });
    assert_big_resent(&mut peer, &pkids).await;
    peer.send(&puback(pkids[0].get())).await;

    let client = recv.await.unwrap();
    client
        .publish(PublishBuilder::new("next", b"payload"))
        .await
        .unwrap();
    assert_eq!(peer.expect_packet("PUBLISH").await.publish().topic, b"next");
}

/// They are all sent only by receiving, also if there are too many for a single call.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn recv_sends_again_many_small_packets() {
    let mut store = MemoryStore::new();
    store.set_session(Some(CLIENT_ID)).unwrap();
    let mut pkids = Vec::new();
    for _ in 0..100 {
        let pkid = store.reserve().unwrap();
        let publish = PublishRef {
            topic: "a/b",
            payload: b"payload",
            qos: StoredQos::AtLeastOnce,
            retain: false,
        };
        store.set(pkid, EntryRef::Publish(publish)).unwrap();
        pkids.push(pkid);
    }
    let (_broker, mut client, mut peer) = resume(store, true).await;

    let recv = tokio::spawn(async move { client.recv().await.map(drop) });
    for pkid in pkids {
        assert_resent(&mut peer, pkid, 1, b"payload").await;
    }
    peer.send(&pingresp()).await;
    recv.await.unwrap().unwrap();
}

/// A new packet waits for the ones sent again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_after_sending_again_many_big_packets() {
    let (store, pkids) = big_store();
    let (_broker, client, mut peer) = resume(store, true).await;

    let publish = tokio::spawn(async move {
        client
            .publish(PublishBuilder::new("next", b"payload"))
            .await
            .unwrap();

        client
    });

    assert_big_resent(&mut peer, &pkids).await;
    assert_eq!(peer.expect_packet("PUBLISH").await.publish().topic, b"next");
    publish.await.unwrap();
}

/// The packets in a database are sent again after the application restarts.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn resend_after_a_restart_with_sqlite() {
    let (_dir, path) = database();

    let store = SqliteStore::open(&path).unwrap();
    let (_broker, mut client, mut peer) = resume(store, false).await;

    let first = send_publish(&client, b"first", qos1).await;
    let released = send_publish(&client, b"released", qos2).await;
    let second = send_publish(&client, b"second", qos2).await;
    recv_pubrec(&mut client, &mut peer, released.get()).await;

    // Without closing the connection or returning the store
    drop(client);

    let store = SqliteStore::open(&path).unwrap();
    let (_broker, mut client, mut peer) = resume(store, true).await;

    // The packets are sent again while receiving
    assert!(tokio::time::timeout(SHORT, client.recv()).await.is_err());

    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), released.get());
    assert_resent(&mut peer, first, 1, b"first").await;
    assert_resent(&mut peer, second, 2, b"second").await;

    peer.send(&puback(first.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

    assert_eq!(unacked(&client.into_store().await), [second, released]);
}

/// Only the packets in flight are in the database, and all of them are sent again before the new ones.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn only_the_packets_in_flight_are_stored() {
    const MAX_SIZE: usize = 100;

    let limits = |max| {
        builder().options(
            Options::new()
                .max_inflight(NonZero::new(max).unwrap())
                .max_send_size(MAX_SIZE),
        )
    };
    let (_dir, path) = database();

    let store = SqliteStore::open(&path).unwrap();
    let (_broker, client, peer) = connect_with_store(store, limits(3), false).await;
    let (mut reader, writer) = client.split();
    // The header is 2 bytes, then the topic and the identifier
    let big = [b'x'; MAX_SIZE - 2 - 5 - 2];
    let payloads: [&[u8]; 3] = [b"first", &big, b"third"];
    let mut sent = Vec::new();
    for payload in payloads {
        sent.push(send_publish(&writer, payload, qos1).await);
    }

    // It waits for an acknowledgement, and then for a connection
    let pkid = writer.reserve_pkid().unwrap();
    let waiting = PublishBuilder::new("a/b", b"waiting").qos(qos1(pkid));
    tokio::time::timeout(SHORT, writer.publish(waiting))
        .await
        .unwrap_err();
    let too_big = [b'x'; MAX_SIZE - 2 - 5 - 2 + 1];
    let too_big = PublishBuilder::new("a/b", &too_big).qos(qos1(pkid));
    let err = writer.publish(too_big).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::PacketTooBig);
    drop(peer);
    reader.recv().await.unwrap_err();
    tokio::time::timeout(SHORT, writer.publish(waiting))
        .await
        .unwrap_err();
    drop((reader, writer));

    let store = SqliteStore::open(&path).unwrap();
    assert_eq!(unacked(&store), sent);

    // Also with a lower limit
    let (_broker, mut client, mut peer) = connect_with_store(store, limits(2), true).await;
    let next = client.reserve_pkid().unwrap();
    let publish = PublishBuilder::new("a/b", b"new").qos(qos1(next));
    let err = client.publish(publish).await.unwrap_err();
    assert_eq!(err.kind(), ErrorKind::MaxInflight);
    assert!(tokio::time::timeout(SHORT, client.recv()).await.is_err());
    for (pkid, payload) in sent.iter().zip(payloads) {
        assert_resent(&mut peer, *pkid, 1, payload).await;
    }

    for pkid in &sent[..2] {
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::MaxInflight);
        peer.send(&puback(pkid.get())).await;
        assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
    }
    client.publish(publish).await.unwrap();
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), next.get());
}

/// If the Server lost the Session nothing is sent again, the application has to do it.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn packets_are_discarded_if_the_session_is_lost() {
    let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false).await;
    let least = send_publish(&client, b"least", qos1).await;
    let released = send_publish(&client, b"released", qos2).await;
    let once = send_publish(&client, b"once", qos2).await;
    let reserved = client.reserve_pkid().unwrap();
    recv_pubrec(&mut client, &mut peer, released.get()).await;

    let (_broker, mut client, mut peer) = resume(client.into_store().await, false).await;
    recv_ping(&mut client, &mut peer).await;
    peer.assert_no_packet(SHORT).await;

    // As a new message, with one of the identifiers that are free
    let again = send_publish(&client, b"least", qos1).await;
    assert!([least, released, once].contains(&again));
    assert_publish(&mut peer, again, false, b"least").await;

    let store = client.into_store().await;
    assert_eq!(unacked(&store), [again]);
    assert_eq!(store.state(reserved).unwrap(), Some(EntryState::Reserved));

    // The new one is of this session
    let (_broker, mut client, mut peer) = resume(store, true).await;
    recv_ping(&mut client, &mut peer).await;
    assert_resent(&mut peer, again, 1, b"least").await;
}

/// Also after a restart, and they are removed from the database.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn packets_are_discarded_after_a_restart_with_sqlite() {
    let (_dir, path) = database();

    let store = SqliteStore::open(&path).unwrap();
    let (_broker, client, _peer) = resume(store, false).await;
    let sent = send_publish(&client, b"payload", qos2).await;
    drop(client);

    let store = SqliteStore::open(&path).unwrap();
    assert_eq!(unacked(&store), [sent]);
    let (_broker, mut client, mut peer) = resume(store, false).await;
    recv_ping(&mut client, &mut peer).await;
    peer.assert_no_packet(SHORT).await;
    drop(client);

    let store = SqliteStore::open(&path).unwrap();
    assert_eq!(unacked(&store), []);
    assert!(store.session(|id| id == Some(CLIENT_ID)).unwrap());
}

/// The application stopped before it could know that the message was delivered.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn pubrec_not_handled_before_a_restart() {
    let (_dir, path) = database();

    let store = SqliteStore::open(&path).unwrap();
    let (_broker, mut client, mut peer) = resume(store, false).await;
    let sent = send_publish(&client, b"payload", qos2).await;
    peer.expect_packet("PUBLISH").await;
    peer.send(&pubrec(sent.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
    peer.assert_no_packet(SHORT).await;
    drop(client);

    let store = SqliteStore::open(&path).unwrap();
    let (_broker, mut client, mut peer) = resume(store, true).await;
    recv_ping(&mut client, &mut peer).await;
    assert_resent(&mut peer, sent, 2, b"payload").await;
    peer.assert_no_packet(SHORT).await;

    // The Server only sends the PUBREC again
    recv_pubrec(&mut client, &mut peer, sent.get()).await;
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), sent.get());
}
