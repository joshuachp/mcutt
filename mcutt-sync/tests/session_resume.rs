//! Session state of the Client: stored between the connections, and sent again.

mod common;

use std::num::NonZero;
use std::time::Duration;

use mcutt_sync::mcutt_core::bytes::ErrorKind;
use mcutt_sync::mcutt_packets::v3::packet::Packet;
use mcutt_sync::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_sync::mcutt_store::{
    Entry, EntryState, MemoryStore, SqliteStore, Store, StoredPublish, StoredQos,
};
use mcutt_sync::{Options, Receiver, Sender};
use pretty_assertions::assert_eq;

use self::common::*;

/// Payload of the packets that are too many for the socket buffers.
const BIG: usize = 4 * 1024 * 1024;
const BIG_COUNT: usize = 8;
/// Timeout to read a packet of [`BIG`] bytes.
const BIG_WAIT: Duration = Duration::from_secs(8);

/// Asserts that a PUBLISH is sent again with the original identifier.
#[track_caller]
fn assert_resent(peer: &mut MockPeer, pkid: NonZero<u16>, qos: u8, payload: &[u8]) {
    let publish = peer.expect_packet("PUBLISH").publish();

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

    let pkids = (0..BIG_COUNT)
        .map(|_| {
            let pkid = store.reserve().unwrap();
            let publish = StoredPublish {
                topic: "a/b".to_string(),
                payload: vec![0x42; BIG],
                qos: StoredQos::AtLeastOnce,
                retain: false,
            };
            store.set(pkid, Entry::Publish(publish)).unwrap();

            pkid
        })
        .collect();

    (store, pkids)
}

/// Asserts that the packets of [`big_store`] are sent again.
fn assert_big_resent(peer: &mut MockPeer, pkids: &[NonZero<u16>]) {
    for pkid in pkids {
        let publish = peer.next_packet(BIG_WAIT).expect("big PUBLISH").publish();

        assert_eq!((publish.pkid, publish.dup), (Some(pkid.get()), true));
        assert_eq!(publish.payload.len(), BIG);
    }
}

/// [MQTT-4.4.0-1] On reconnect with CleanSession 0, unacknowledged PUBLISH and PUBREL MUST be
/// re-sent with their original Packet Identifiers.
#[test]
fn mqtt_4_4_0_1_resend_on_reconnect() {
    timed(|| {
        let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false);

        let acked = send_publish(&client, b"acked", qos1);
        let first = send_publish(&client, b"first", qos1);
        let released = send_publish(&client, b"released", qos2);
        let second = send_publish(&client, b"second", qos2);

        peer.send(&puback(acked.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubAck(_)));
        peer.send(&pubrec(released.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));

        // The connection is lost
        peer.shutdown();
        assert!(client.recv().is_err());

        let (_broker, mut client, mut peer) = resume(client.into_store(), true);

        // The PUBLISH MUST NOT be sent again after the PUBREL [MQTT-4.3.3-1]
        let rel = peer.expect_packet("PUBREL");
        assert_eq!((rel.header, rel.pkid()), (0x62, released.get()));
        assert_resent(&mut peer, first, 1, b"first");
        assert_resent(&mut peer, second, 2, b"second");
        peer.assert_no_packet(SHORT);

        // The flows are completed on the new connection
        peer.send(&pubcomp(released.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubComp(_)));
        peer.send(&puback(first.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubAck(_)));
        peer.send(&pubrec(second.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));
        assert_eq!(peer.expect_packet("PUBREL").pkid(), second.get());
        peer.send(&pubcomp(second.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubComp(_)));

        assert_eq!(client.into_store().unacked().unwrap(), []);
    });
}

/// [MQTT-4.6.0-1] Re-sent PUBLISH packets MUST be in the original order.
#[test]
fn mqtt_4_6_0_1_resend_in_order() {
    timed(|| {
        let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false);

        let one = send_publish(&client, b"1", qos1);
        let two = send_publish(&client, b"2", qos2);
        peer.send(&puback(one.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubAck(_)));
        recv_ping(&mut client, &mut peer);
        let three = send_publish(&client, b"3", qos1);
        assert_eq!(three, one, "the identifiers are not in the order sent");

        // It's still the same order after many connections
        let mut store = client.into_store();
        for _ in 0..2 {
            let (_broker, client, mut peer) = resume(store, true);
            let new = send_publish(&client, b"new", qos1);

            assert_resent(&mut peer, two, 2, b"2");
            assert_resent(&mut peer, three, 1, b"3");

            // A new packet is sent after them
            let publish = peer.expect_packet("new PUBLISH").publish();
            assert_eq!((publish.pkid, publish.dup), (Some(new.get()), false));

            store = client.into_store();
            store.remove(new).unwrap();
        }
    });
}

/// [MQTT-4.6.0-4] The PUBREL packets MUST be in the order of the PUBREC, also when sent again.
#[test]
fn mqtt_4_6_0_4_resend_pubrel_in_order() {
    timed(|| {
        let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false);

        let mut pkids = Vec::new();
        for _ in 0..3 {
            pkids.push(send_publish(&client, b"payload", qos2));
        }
        for i in [2, 0] {
            peer.send(&pubrec(pkids[i].get()));
            assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));
        }

        let (_broker, mut client, mut peer) = resume(client.into_store(), true);
        peer.send(&pubrec(pkids[1].get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));

        let rels: Vec<_> = std::iter::from_fn(|| peer.next_packet(SHORT))
            .filter(|pkt| pkt.header == 0x62)
            .map(|pkt| pkt.pkid())
            .collect();
        assert_eq!(rels, [pkids[2], pkids[0], pkids[1]].map(NonZero::get));
    });
}

/// [MQTT-2.3.1-3] A re-sent Control Packet MUST use the same Packet Identifier, that is not
/// available until the acknowledgement.
#[test]
fn mqtt_2_3_1_3_resend_uses_same_pkid() {
    timed(|| {
        let (_broker, client, _peer) = resume(MemoryStore::new(), false);
        let pkid = send_publish(&client, b"payload", qos1);

        let (_broker, client, mut peer) = resume(client.into_store(), true);
        assert_ne!(client.reserve_pkid().unwrap(), pkid);
        assert_resent(&mut peer, pkid, 1, b"payload");
    });
}

/// [MQTT-3.1.2-4] With CleanSession 0 the Client MUST store the Session after disconnecting.
#[test]
fn mqtt_3_1_2_4_client_stores_session() {
    timed(|| {
        let (_broker, client, _peer) = resume(MemoryStore::new(), false);
        let pkid = send_publish(&client, b"payload", qos1);
        client.disconnect().unwrap();

        let store = client.into_store();
        assert_eq!(store.session().unwrap().as_deref(), Some(CLIENT_ID));
        assert_eq!(store.unacked().unwrap(), [pkid]);
    });
}

/// [MQTT-3.1.2-6] With CleanSession 1 the Client MUST discard any previous Session, and its state
/// MUST NOT be reused in any subsequent Session.
#[test]
fn mqtt_3_1_2_6_client_discards_session() {
    timed(|| {
        let clean = builder().clean_session();

        let (_broker, client, _peer) = resume(MemoryStore::new(), false);
        let sent = send_publish(&client, b"persistent", qos1);
        let reserved = client.reserve_pkid().unwrap();

        let (_broker, client, mut peer) = connect_with_store(client.into_store(), clean, false);
        peer.assert_no_packet(SHORT);
        send_publish(&client, b"clean", qos1);

        let (_broker, client, mut peer) = resume(client.into_store(), false);
        peer.assert_no_packet(SHORT);

        let store = client.into_store();
        assert_eq!(store.state(sent).unwrap(), None);
        // It's only used by the application
        assert_eq!(store.state(reserved).unwrap(), Some(EntryState::Reserved));
    });
}

/// [MQTT-3.1.3-2] The ClientId MUST be used to identify the Session state.
#[test]
fn mqtt_3_1_3_2_client_id_identifies_session() {
    timed(|| {
        let (_broker, client, _peer) = resume(MemoryStore::new(), false);
        send_publish(&client, b"payload", qos1);

        let err = builder_for("other")
            .store(client.into_store())
            .build()
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);

        // It can be discarded explicitly
        let (_broker, client, _peer) = resume(MemoryStore::new(), false);
        let pkid = send_publish(&client, b"payload", qos1);
        let store = client.into_store();
        assert_eq!(store.unacked().unwrap(), [pkid]);
        let other = builder_for("other");
        let (_broker, client, _peer) = connect_with_store(store, other.clean_session(), false);
        assert_eq!(client.into_store().unacked().unwrap(), []);
    });
}

/// [MQTT-3.2.2-1] With CleanSession 1 the Session Present MUST be 0, otherwise it's a protocol
/// violation.
#[test]
fn mqtt_3_2_2_1_client_rejects_session_present_with_clean_session() {
    timed(|| {
        let (res, mut peer) = connect_answered(builder().clean_session(), connack(true, 0));

        assert!(res.is_err());
        peer.assert_closed();
    });
}

/// [MQTT-4.1.0-1] The Client MUST store Session state for the entire Session, so a PUBLISH with QoS 2
/// is not delivered again on a new connection [MQTT-4.3.3-2].
#[test]
fn mqtt_4_1_0_1_client_stores_session_state() {
    timed(|| {
        let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false);
        peer.send(&publish_qos2("a/b", 9, false, b"payload"));
        recv_and_ack(&mut client);

        let (_broker, mut client, mut peer) = resume(client.into_store(), true);
        peer.send(&publish_qos2("a/b", 9, true, b"payload"));
        peer.send(&pubrel(9));

        assert!(matches!(client.recv().unwrap(), Packet::PubRel(_)));
        let rec = peer.expect_packet("PUBREC");
        assert_eq!((rec.header, rec.pkid()), (0x50, 9));
        assert_eq!(peer.expect_packet("PUBCOMP").header, 0x70);

        // Released, so it's a new one
        let (_broker, mut client, mut peer) = resume(client.into_store(), true);
        peer.send(&publish_qos2("a/b", 9, false, b"new"));
        assert_eq!(recv_and_ack(&mut client).1, b"new");
    });
}

/// [MQTT-4.3.3-2] A PUBLISH the application didn't acknowledge MUST be delivered again.
#[test]
fn mqtt_4_3_3_2_unacked_qos2_is_delivered_again() {
    timed(|| {
        let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false);
        peer.send(&publish_qos2("a/b", 9, false, b"payload"));
        recv_publish(&mut client);

        let (_broker, mut client, mut peer) = resume(client.into_store(), true);
        peer.send(&publish_qos2("a/b", 9, true, b"payload"));
        assert_eq!(recv_and_ack(&mut client).1, b"payload");
    });
}

/// [MQTT-4.3.3-2] If the Server lost the Session, the same identifier is for a new message.
#[test]
fn mqtt_4_3_3_2_qos2_is_new_without_session_present() {
    timed(|| {
        let (_broker, mut client, mut peer) = resume(MemoryStore::new(), false);
        peer.send(&publish_qos2("a/b", 9, false, b"old"));
        recv_and_ack(&mut client);

        let (_broker, mut client, mut peer) = resume(client.into_store(), false);
        peer.send(&publish_qos2("a/b", 9, false, b"new"));
        assert_eq!(recv_and_ack(&mut client).1, b"new");
    });
}

/// [MQTT-4.1.0-2] A Session MUST last at least as long as the Network Connection, also with
/// CleanSession 1.
#[test]
fn mqtt_4_1_0_2_session_lasts_for_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        let sent = send_publish(&client, b"payload", qos2);
        peer.expect_packet("PUBLISH");
        peer.send(&publish_qos2("a/b", 9, false, b"payload"));
        recv_and_ack(&mut client);
        assert_eq!(peer.expect_packet("PUBREC").pkid(), 9);

        for _ in 0..10 {
            recv_ping(&mut client, &mut peer);
        }

        // Both flows continue from the same state
        peer.send(&publish_qos2("a/b", 9, true, b"payload"));
        peer.send(&pubrec(sent.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));
        assert_eq!(peer.expect_packet("PUBREC").pkid(), 9);
        assert_eq!(peer.expect_packet("PUBREL").pkid(), sent.get());
    });
}

/// Reads from the peer in another thread, after the socket buffers are full.
fn read_later<T, F>(mut peer: MockPeer, read: F) -> std::thread::JoinHandle<T>
where
    F: FnOnce(&mut MockPeer) -> T + Send + 'static,
    T: Send + 'static,
{
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));

        read(&mut peer)
    })
}

/// Sending waits for the peer to read, the connection is not closed.
#[test]
fn sends_again_many_big_packets() {
    timed(|| {
        let (store, pkids) = big_store();

        let broker = MockBroker::new();
        let accept = broker.accept_later(connack(true, 0));

        let reader = std::thread::spawn(move || {
            let (mut peer, _) = accept.join().unwrap();
            // After the socket buffers are full
            std::thread::sleep(Duration::from_millis(200));

            assert_big_resent(&mut peer, &pkids);
            assert_eq!(peer.expect_packet("PUBLISH").publish().topic, b"next");
        });

        let mut client = builder().store(store).build().unwrap();
        client.connect(&url(&broker)).unwrap();
        client
            .publish(PublishBuilder::new("next", b"payload"))
            .unwrap();

        reader.join().unwrap();
    });
}

/// The packets of many threads are not interleaved, even if the socket is not writable.
#[test]
fn many_threads_do_not_interleave() {
    const THREADS: u8 = 4;

    timed(|| {
        let (_broker, client, peer) = client_with(Options::new().max_send_size(BIG));

        let reader = read_later(peer, |peer| {
            for _ in 0..usize::from(THREADS) * BIG_COUNT {
                let publish = peer.next_packet(BIG_WAIT).expect("PUBLISH").publish();

                assert_eq!(publish.payload.len(), BIG / 4);
                let first = publish.payload[0];
                assert!(publish.payload.iter().all(|byte| *byte == first));
            }
        });

        std::thread::scope(|scope| {
            for i in 0..THREADS {
                let client = &client;

                scope.spawn(move || {
                    let payload = vec![i; BIG / 4];

                    for _ in 0..BIG_COUNT {
                        client
                            .publish(PublishBuilder::new("a/b", &payload))
                            .unwrap();
                    }
                });
            }
        });

        reader.join().unwrap();
    });
}

/// The connection is closed if the peer never reads.
#[test]
fn send_times_out_if_the_peer_does_not_read() {
    timed(|| {
        let builder = builder()
            .timeout(Duration::from_millis(200))
            .options(Options::new().max_send_size(2 * BIG * BIG_COUNT));
        // The peer never reads
        let (_broker, client, _peer, _) = connected(builder);

        let payload = vec![0x42; BIG * BIG_COUNT];
        let res = client.publish(PublishBuilder::new("a/b", &payload));
        assert!(res.unwrap_err().is_io());

        // Closed, since the packet was partially written
        let res = client.publish(PublishBuilder::new("a/b", b""));
        assert!(!res.unwrap_err().is_io());
    });
}

/// The packets in a database are sent again after the application restarts.
#[test]
fn resend_after_a_restart_with_sqlite() {
    timed(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcutt.db");

        let store = SqliteStore::open(&path).unwrap();
        let (_broker, mut client, mut peer) = resume(store, false);

        let first = send_publish(&client, b"first", qos1);
        let released = send_publish(&client, b"released", qos2);
        let second = send_publish(&client, b"second", qos2);
        peer.send(&pubrec(released.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));

        // Without closing the connection or returning the store
        drop(client);

        let store = SqliteStore::open(&path).unwrap();
        let (_broker, mut client, mut peer) = resume(store, true);

        assert_eq!(peer.expect_packet("PUBREL").pkid(), released.get());
        assert_resent(&mut peer, first, 1, b"first");
        assert_resent(&mut peer, second, 2, b"second");

        peer.send(&puback(first.get()));
        assert!(matches!(client.recv().unwrap(), Packet::PubAck(_)));

        assert_eq!(client.into_store().unacked().unwrap(), [second, released]);
    });
}
