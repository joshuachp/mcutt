//! Lost connections, and the packets sent again on the next one.

mod common;

use std::net::TcpListener;

use embassy_time::Duration;
use mcutt_embedded::mcutt_core::bytes::ErrorKind;
use mcutt_embedded::mcutt_packets::v3::connect::ack::ReturnCode;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_embedded::{ConnectError, Error, Receiver, Sender};
use pretty_assertions::assert_eq;
use tokio::time::timeout;

use self::common::*;

#[test]
fn packets_not_acknowledged_are_sent_again() {
    timed(|| async {
        let broker = MockBroker::new();
        let mut client = build(builder().store(TestStore::new()));
        let mut connector = connector(&broker);

        // Never sent, before the first connection
        let queued = client.reserve_pkid().unwrap();
        client
            .queue(&PublishBuilder::new("a/b", b"queued").qos(qos1(queued)))
            .unwrap();

        let (mut connection, mut peer, _) =
            connect(&mut client, &mut connector, &broker, false).await;
        let sent = send_publish(&connection, b"sent", qos1).await;
        let released = send_publish(&connection, b"released", qos2).await;
        let acked = send_publish(&connection, b"acked", qos1).await;

        let first = peer.expect_packet("PUBLISH").publish();
        assert_eq!((first.pkid, first.dup), (Some(queued.get()), false));
        for pkid in [sent, released, acked] {
            assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid.get());
        }
        for (ack, id) in [
            (puback(queued.get()), queued),
            (pubrec(released.get()), released),
            (puback(acked.get()), acked),
        ] {
            peer.send(&ack);
            connection.recv().await.unwrap();
            assert_ne!(id, sent);
        }
        assert_eq!(peer.expect_packet("PUBREL").pkid(), released.get());

        peer.shutdown();
        let err = connection.recv().await.map(drop).unwrap_err();
        assert!(matches!(err, Error::Eof), "{err}");

        // Stored for the next connection, the other packets can't be sent
        let lost = send_publish(&connection, b"lost", qos1).await;
        let publish = PublishBuilder::new("qos0", b"payload");
        let err = connection.publish(publish).await.unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));
        drop(connection);

        let (mut connection, mut peer, _) =
            connect(&mut client, &mut connector, &broker, true).await;
        assert!(connection.connack().session_present());
        // They are written while receiving
        assert!(timeout(SHORT, connection.recv()).await.is_err());

        assert_eq!(peer.expect_packet("PUBREL").pkid(), released.get());
        let again = peer.expect_packet("PUBLISH").publish();
        assert_eq!((again.pkid, again.dup), (Some(sent.get()), true));
        assert_eq!(again.payload, b"sent");
        let last = peer.expect_packet("PUBLISH").publish();
        assert_eq!((last.pkid, last.dup), (Some(lost.get()), false));
        peer.assert_no_packet(SHORT);
    });
}

/// The packets not sent are discarded with a clean session, except the ones that were never sent.
#[test]
fn clean_session_discards_the_packets_sent() {
    timed(|| async {
        let broker = MockBroker::new();
        let max = pkid(1);
        let builder = builder().clean_session().max_inflight(max);
        let mut client = build(builder.store(TestStore::new()));
        let mut connector = connector(&broker);

        let (connection, _peer, _) = connect(&mut client, &mut connector, &broker, false).await;
        send_publish(&connection, b"payload", qos1).await;
        drop(connection);

        // The slot is free again
        let (connection, mut peer, _) = connect(&mut client, &mut connector, &broker, false).await;
        send_publish(&connection, b"next", qos1).await;
        assert_eq!(peer.expect_packet("PUBLISH").publish().payload, b"next");
    });
}

#[test]
fn queue_without_a_connection() {
    timed(|| async {
        let max = pkid(1);
        let client = build(builder().max_inflight(max).store(TestStore::new()));
        let [first, second] = [(); 2].map(|()| client.reserve_pkid().unwrap());

        let qos0 = PublishBuilder::new("a/b", b"payload");
        let err = client.queue(&qos0).unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));
        let invalid = PublishBuilder::new("a/#", b"payload").qos(qos1(first));
        let err = client.queue(&invalid).unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::Invalid));

        client.queue(&qos0.qos(qos1(first))).unwrap();
        // Already used
        assert!(client.queue(&qos0.qos(qos1(first))).is_err());
        assert!(client.release_pkid(first).is_err());
        let err = client.queue(&qos0.qos(qos1(second))).unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::MaxInflight));
        client.release_pkid(second).unwrap();

        assert_eq!(unacked(&client.into_store()), [first]);
    });
}

/// The session continues with a new client that has the same store.
#[test]
fn store_of_a_previous_client() {
    timed(|| async {
        let broker = MockBroker::new();
        let mut connector = connector(&broker);
        let mut client = build(builder().store(TestStore::new()));
        let (connection, _peer, _) = connect(&mut client, &mut connector, &broker, false).await;
        let sent = send_publish(&connection, b"payload", qos1).await;
        drop(connection);
        let store = client.into_store();
        assert_eq!(unacked(&store), [sent]);

        let mut client = build(builder().store(store));
        let (mut connection, mut peer, _) =
            connect(&mut client, &mut connector, &broker, true).await;
        assert!(timeout(SHORT, connection.recv()).await.is_err());
        let publish = peer.expect_packet("PUBLISH").publish();
        assert_eq!((publish.pkid, publish.dup), (Some(sent.get()), true));
        drop(connection);

        // The Server has another session for it
        let err = builder_for("other")
            .store(client.into_store())
            .build::<TestMutex, RX, TX>()
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);
    });
}

#[test]
fn connect_errors_can_be_retried() {
    timed(|| async {
        let broker = MockBroker::new();
        // Windows tries again for about 2 seconds when the connection is refused
        let max = if cfg!(windows) {
            Duration::from_secs(3)
        } else {
            Duration::from_millis(200)
        };
        let mut client = build(builder().timeout(max).store(TestStore::new()));
        let mut ok = connector(&broker);

        // Nothing is listening on the port
        let unused = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut closed = TokioConnector(unused.local_addr().unwrap());
        drop(unused);
        let err = client.connect(&mut closed).await.unwrap_err();
        assert!(matches!(err, ConnectError::Connector(_)), "{err}");

        let accept = broker.accept_later(connack(false, 5));
        let err = client.connect(&mut ok).await.unwrap_err();
        assert!(
            matches!(err, ConnectError::Refused(ReturnCode::NotAuthorized)),
            "{err}"
        );
        accept.join().unwrap().0.assert_closed();

        // No CONNACK
        let accept = broker.accept_later(vec![]);
        let err = client.connect(&mut ok).await.unwrap_err();
        assert!(
            matches!(err, ConnectError::Connection(Error::TimedOut)),
            "{err}"
        );
        accept.join().unwrap().0.assert_closed();

        // The future is dropped
        let accept = broker.accept_later(vec![]);
        assert!(timeout(SHORT, client.connect(&mut ok)).await.is_err());
        accept.join().unwrap().0.assert_closed();

        let (mut connection, mut peer, _) = connect(&mut client, &mut ok, &broker, false).await;
        recv_ping(&mut connection, &mut peer).await;
    });
}

/// A connection that was never dropped can't be used anymore, and the slots are counted again.
#[test]
fn forgotten_connection() {
    timed(|| async {
        let broker = MockBroker::new();
        let builder = builder().max_inflight(pkid(1));
        let mut client = build(builder.store(TestStore::new()));
        let mut connector = connector(&broker);

        let (connection, _peer, _) = connect(&mut client, &mut connector, &broker, false).await;
        std::mem::forget(connection);

        let (connection, mut peer, _) = connect(&mut client, &mut connector, &broker, false).await;
        let pkid = send_publish(&connection, b"payload", qos1).await;
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), pkid.get());
    });
}

/// It's final, the client can't connect again.
#[test]
fn disconnect_is_final() {
    timed(|| async {
        let broker = MockBroker::new();
        let mut client = build(builder().store(TestStore::new()));
        let mut connector = connector(&broker);

        let (mut connection, mut peer, _) =
            connect(&mut client, &mut connector, &broker, false).await;
        connection.disconnect().await.unwrap();
        assert!(connection.recv().await.is_err());
        let err = connection.disconnect().await.unwrap_err();
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));
        drop(connection);
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
        peer.assert_closed();

        let err = client.connect(&mut connector).await.map(drop).unwrap_err();
        let ConnectError::Connection(err) = err else {
            panic!("unexpected error {err}");
        };
        assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));
    });
}

/// The error of the socket is returned only by one of the halves, the other one is woken up.
#[test]
fn lost_connection_wakes_the_other_half() {
    timed(|| async {
        let (_broker, client, mut peer) = client_with(1).await;
        send_publish(&client, b"payload", qos1).await;
        let (mut reader, writer) = split(client);

        let waiting = tokio::spawn(async move {
            let pkid = writer.reserve_pkid().unwrap();
            let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));

            writer.publish(publish).await.unwrap_err().mqtt_kind()
        });
        peer.expect_packet("PUBLISH");
        peer.assert_no_packet(SHORT);

        // Protocol violation
        peer.send(&connack(false, 0));
        assert!(!matches!(reader.recv().await, Ok(Packet::ConnAck(_))));
        assert_eq!(waiting.await.unwrap(), Some(ErrorKind::MaxInflight));
    });
}
