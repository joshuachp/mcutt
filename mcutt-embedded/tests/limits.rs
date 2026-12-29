//! Limits for the packets in flight, and for the fixed sizes of the buffers.

mod common;

use std::time::Duration;

use mcutt_embedded::mcutt_core::bytes::ErrorKind;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_embedded::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_embedded::mcutt_store::{EntryState, Store};
use mcutt_embedded::{HeaplessStore, Receiver, Sender};
use pretty_assertions::assert_eq;

use self::common::*;

/// All the slots can be used, and then no other identifier can be reserved.
#[test]
fn full_store() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        let mut pkids = Vec::new();
        for _ in 0..SLOTS {
            pkids.push(send_publish(&client, b"payload", qos1).await);
            assert_eq!(
                peer.expect_packet("PUBLISH").pkid(),
                pkids.last().unwrap().get()
            );
        }

        let err = client.reserve_pkid().unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::OutOfRange));
        let filters = [SubscribeFilter {
            topic: "a/b",
            qos: RequestedQos::AtLeastOnce,
        }];
        let err = client.subscribe(&filters).await.unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::OutOfRange));

        // Not limited, and the connection is still open
        client
            .publish(PublishBuilder::new("qos0", b"payload"))
            .await
            .unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").publish().topic, b"qos0");

        peer.send(&puback(pkids[10].get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));
        // The application could still be using it
        assert!(client.reserve_pkid().is_err());
        recv_ping(&mut client, &mut peer).await;
        assert_eq!(client.reserve_pkid().unwrap(), pkids[10]);
    });
}

/// The connection doesn't wait, since it can't receive the acknowledgement.
#[test]
fn connection_does_not_wait_for_a_slot() {
    timed(|| async {
        let (_broker, mut client, mut peer) = client_with(1).await;
        let first = send_publish(&client, b"payload", qos2).await;
        let next = client.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"next").qos(qos2(next));

        // It's in flight until the PUBCOMP
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::MaxInflight));
        peer.send(&pubrec(first.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
        let err = client.publish(publish).await.unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::MaxInflight));

        peer.send(&pubcomp(first.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));
        client.publish(publish).await.unwrap();
    });
}

/// A slot is taken only by a packet that is sent, also after an error.
#[test]
fn slots_are_not_lost() {
    timed(|| async {
        let (_broker, client, _peer) = client_with(1).await;
        let (_reader, writer) = split(client);
        let pkid = writer.reserve_pkid().unwrap();

        for _ in 0..3 {
            let invalid = PublishBuilder::new("a/#", b"payload").qos(qos1(pkid));
            let err = writer.publish(invalid).await.unwrap_err();
            assert_eq!(err.mqtt_kind(), Some(ErrorKind::Invalid));

            // Bigger than a slot of the store
            let payload = [0x42; PAYLOAD + 1];
            let big = PublishBuilder::new("a/b", &payload).qos(qos1(pkid));
            let err = writer.publish(big).await.unwrap_err();
            assert_eq!(err.mqtt_kind(), Some(ErrorKind::PacketTooBig));
        }

        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
        writer.publish(publish).await.unwrap();
    });
}

/// The writer waits for the acknowledgements.
#[test]
fn writer_waits_for_a_slot() {
    timed(|| async {
        let (_broker, client, mut peer) = client_with(1).await;
        let first = send_publish(&client, b"payload", qos1).await;
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), first.get());
        let (mut reader, writer) = split(client);

        // More than the futures woken up without polling the other ones
        let mut waiting = tokio::task::JoinSet::new();
        for _ in 0..20 {
            waiting.spawn(async move { send_publish(&writer, b"payload", qos1).await });
        }
        peer.assert_no_packet(SHORT);

        let mut sent = first.get();
        for _ in 0..20 {
            peer.send(&puback(sent));
            assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
            sent = peer.expect_packet("PUBLISH").pkid();
            peer.assert_no_packet(Duration::from_millis(5));
        }

        assert_eq!(waiting.join_all().await.len(), 20);
    });
}

/// A dropped future that was waiting doesn't take the slot.
#[test]
fn dropped_publish_does_not_take_a_slot() {
    timed(|| async {
        let (_broker, client, mut peer) = client_with(1).await;
        let first = send_publish(&client, b"payload", qos1).await;
        let (mut reader, writer) = split(client);
        let pkid = writer.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));

        for _ in 0..3 {
            let res = tokio::time::timeout(SHORT, writer.publish(publish)).await;
            assert!(res.is_err());
        }

        peer.send(&puback(first.get()));
        assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
        writer.publish(publish).await.unwrap();
    });
}

/// The connection is lost if the store has no space for another QoS 2 identifier.
#[test]
fn full_received_set() {
    timed(|| async {
        let broker = MockBroker::new();
        let mut client = build(builder().store(TestStore::new()));
        let mut connector = connector(&broker);
        let (mut connection, mut peer, _) =
            connect(&mut client, &mut connector, &broker, false).await;

        let ids = 1..=u16::try_from(RECEIVED).unwrap();
        for id in ids.clone() {
            peer.send(&publish_qos2("a/b", id, false, b"payload"));
            recv_and_ack(&mut connection).await;
            assert_eq!(peer.expect_packet("PUBREC").pkid(), id);
        }

        peer.send(&publish_qos2("a/b", 1000, false, b"payload"));
        let (_, _, ack) = recv_publish(&mut connection).await;
        let err = connection.ack(ack.unwrap()).await.unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::Store));
        let err = connection.recv().await.map(drop).unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));
        drop(connection);
        peer.assert_closed();

        // The Server releases them, and sends the last one again
        let (mut connection, mut peer, _) =
            connect(&mut client, &mut connector, &broker, true).await;
        for id in ids {
            peer.send(&pubrel(id));
            assert!(matches!(
                connection.recv().await.unwrap(),
                Packet::PubRel(_)
            ));
            assert_eq!(peer.expect_packet("PUBCOMP").pkid(), id);
        }
        peer.send(&publish_qos2("a/b", 1000, true, b"payload"));
        recv_and_ack(&mut connection).await;
        assert_eq!(peer.expect_packet("PUBREC").pkid(), 1000);
    });
}

/// A PUBLISH too big to be received is acknowledged and skipped.
#[test]
fn big_publish_is_skipped() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        peer.send(&publish_qos1("a/b", 9, false, &[0x42; 2 * RX]));
        peer.send(&publish_qos0("a/b", b"next"));

        let (_, payload) = recv_and_ack(&mut client).await;
        assert_eq!(payload, b"next");
        assert_eq!(peer.expect_packet("PUBACK").pkid(), 9);
    });
}

/// The packets that can't be sent are refused when the client is created.
#[test]
fn small_send_buffer() {
    type SmallStore = HeaplessStore<2, 16, 128, 1>;

    timed(|| async {
        // The CONNECT
        let err = builder()
            .username("a long username")
            .store(SmallStore::new())
            .build::<TestMutex, 32, 32>()
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);

        // A packet of the store
        let client = builder()
            .store(SmallStore::new())
            .build::<TestMutex, 32, 256>()
            .unwrap();
        let pkid = client.reserve_pkid().unwrap();
        let publish = PublishBuilder::new("a/b", &[0x42; 100]).qos(qos1(pkid));
        client.queue(&publish).unwrap();
        let store = client.into_store();
        assert_eq!(store.state(pkid).unwrap(), Some(EntryState::Queued));
        let err = builder()
            .store(store)
            .build::<TestMutex, 32, 64>()
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PacketTooBig);

        // The buffer can't store a fixed header
        let err = builder()
            .store(SmallStore::new())
            .build::<TestMutex, 4, 64>()
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);
    });
}

/// More messages than the slots of the store, as in the example of the crate.
#[test]
fn burst_waits_for_a_free_pkid() {
    const COUNT: usize = SLOTS + 10;

    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;
        let (mut reader, writer) = split(client);

        let send = tokio::spawn(async move {
            for _ in 0..COUNT {
                let pkid = writer.wait_pkid().await?;
                let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));
                writer.publish(publish).await?;
            }

            Ok::<_, mcutt_embedded::Error>(())
        });
        let recv = tokio::spawn(async move {
            for _ in 0..COUNT {
                assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
            }
        });

        // Slower than the client
        let pkids: Vec<_> = (0..SLOTS)
            .map(|_| peer.expect_packet("PUBLISH").pkid())
            .collect();
        tokio::time::sleep(SHORT).await;
        assert!(!send.is_finished(), "{:?}", send.await);
        for pkid in pkids {
            peer.send(&puback(pkid));
        }
        for _ in SLOTS..COUNT {
            let pkid = peer.expect_packet("PUBLISH").pkid();
            peer.send(&puback(pkid));
        }

        send.await.unwrap().unwrap();
        recv.await.unwrap();
    });
}

/// It would fail only after the Server accepted the connection.
#[test]
fn client_id_too_long_for_the_store() {
    let id = "a".repeat(65).leak();
    let build = |builder: Builder| {
        builder
            .store(HeaplessStore::<1, 8, 8, 1>::new())
            .build::<TestMutex, 128, 128>()
            .map(drop)
            .map_err(|err| err.kind())
    };

    assert_eq!(build(builder_for(id)), Err(ErrorKind::NotEnoughSpace));

    assert_eq!(build(builder_for(&id[..64])), Ok(()));
    // It's not stored
    assert_eq!(build(builder_for(id).clean_session()), Ok(()));
}

/// It's the same as no timeout.
#[test]
fn longest_timeout() {
    timed(|| async {
        let builder = builder().timeout(embassy_time::Duration::MAX);
        let (_broker, mut client, mut peer, _) = connected(builder).await;

        recv_ping(&mut client, &mut peer).await;
    });
}

#[test]
fn waiting_for_a_pkid_ends() {
    timed(|| async {
        let (_broker, client, peer) = default_client().await;
        let pkids: Vec<_> = (0..SLOTS).map(|_| client.reserve_pkid().unwrap()).collect();

        // It can't receive while waiting
        let err = client.wait_pkid().await.unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::OutOfRange));

        // In another task, so it's polled only if it's woken up
        let (mut reader, writer) = split(client);
        let wait = tokio::spawn(async move { writer.wait_pkid().await });
        tokio::time::sleep(SHORT).await;
        assert!(!wait.is_finished());
        writer.release_pkid(pkids[3]).unwrap();
        assert_eq!(wait.await.unwrap().unwrap(), pkids[3]);

        // The connection is lost
        let wait = tokio::spawn(async move { writer.wait_pkid().await });
        tokio::time::sleep(SHORT).await;
        assert!(!wait.is_finished());
        drop(peer);
        assert!(reader.recv().await.is_err());
        assert!(wait.await.unwrap().is_err());
    });
}
