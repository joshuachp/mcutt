//! Lost connections, and the packets sent again on the next one.

mod common;

use std::net::TcpListener;
use std::num::NonZero;

use embassy_time::Duration;
use mcutt_embedded::mcutt_core::bytes::ErrorKind;
use mcutt_embedded::mcutt_packets::v3::connect::ack::ReturnCode;
use mcutt_embedded::mcutt_packets::v3::packet::Packet;
use mcutt_embedded::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_embedded::{ConnectError, Error, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;
use tokio::time::timeout;

use self::common::*;

/// Returns the halves of a client that is not connected, they are never dropped.
fn halves(
    broker: &AsyncBroker,
    builder: Builder,
) -> (ReaderHalf<'static, 'static>, WriterHalf<'static, 'static>) {
    let client = Box::leak(build(builder));
    let connector = Box::leak(Box::new(connector(broker)));

    split(client.duplex(connector).unwrap())
}

/// Connects the reader, returning the other end of the connection.
async fn accept(
    reader: &mut ReaderHalf<'static, 'static>,
    broker: &AsyncBroker,
    session_present: bool,
) -> AsyncPeer {
    let accept = broker.accept_later(connack(session_present, 0));
    let connack = reader.connect().await.unwrap();
    assert_eq!(connack.session_present(), session_present);

    accept.await.unwrap().0
}

/// Publishes from another task, so it's polled only if it's woken up.
fn publish_later(
    writer: WriterHalf<'static, 'static>,
    payload: &'static [u8],
    qos: fn(NonZero<u16>) -> PublishQos,
) -> tokio::task::JoinHandle<NonZero<u16>> {
    tokio::spawn(async move { send_publish(&writer, payload, qos).await })
}

/// Returns `true` if the task completes without anything else.
async fn completes<T>(task: &tokio::task::JoinHandle<T>) -> bool {
    tokio::time::sleep(SHORT).await;

    task.is_finished()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn packets_not_acknowledged_are_sent_again() {
    let broker = AsyncBroker::new();
    let (mut reader, writer) = halves(&broker, builder());

    // Before the first connection
    let first = publish_later(writer, b"first", qos1);
    assert!(!completes(&first).await);

    let mut peer = accept(&mut reader, &broker, false).await;
    let first = first.await.unwrap();
    let sent = send_publish(&writer, b"sent", qos1).await;
    let released = send_publish(&writer, b"released", qos2).await;
    let acked = send_publish(&writer, b"acked", qos1).await;

    let publish = peer.expect_packet("PUBLISH").await.publish();
    assert_eq!((publish.pkid, publish.dup), (Some(first.get()), false));
    for pkid in [sent, released, acked] {
        assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), pkid.get());
    }
    for ack in [
        puback(first.get()).to_vec(),
        pubrec(released.get()).to_vec(),
        puback(acked.get()).to_vec(),
    ] {
        peer.send(&ack).await;
        reader.recv().await.unwrap();
    }
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), released.get());

    peer.shutdown();
    let err = reader.recv().await.map(drop).unwrap_err();
    assert!(matches!(err, Error::Eof), "{err}");

    // It waits for the next connection, the other packets can't be sent
    let lost = publish_later(writer, b"lost", qos1);
    assert!(!completes(&lost).await);
    let publish = PublishBuilder::new("qos0", b"payload");
    let err = writer.publish(publish).await.unwrap_err();
    assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));

    // Sent without calling `recv`
    let mut peer = accept(&mut reader, &broker, true).await;
    let lost = lost.await.unwrap();
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), released.get());
    assert_publish(&mut peer, sent, true, b"sent").await;
    assert_publish(&mut peer, lost, false, b"lost").await;
    peer.assert_no_packet(SHORT).await;
}

/// They are written also if nothing else is sent.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn packets_are_sent_again_by_recv() {
    let broker = AsyncBroker::new();
    let (mut reader, writer) = halves(&broker, builder());
    let peer = accept(&mut reader, &broker, false).await;
    let sent = send_publish(&writer, b"payload", qos1).await;
    drop(peer);
    assert!(reader.recv().await.is_err());

    let mut peer = accept(&mut reader, &broker, true).await;
    assert!(timeout(SHORT, reader.recv()).await.is_err());
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), sent.get());
}

/// The packets not sent are discarded with a clean session, except the ones that were never sent.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn clean_session_discards_the_packets_sent() {
    let broker = AsyncBroker::new();
    let max = pkid(1);
    let builder = builder().clean_session().max_inflight(max);
    let mut client = build(builder);
    let mut connector = connector(&broker);

    let (connection, _peer, _) = connect(&mut client, &mut connector, &broker, false).await;
    send_publish(&connection, b"payload", qos1).await;
    drop(connection);

    // The slot is free again
    let (connection, mut peer, _) = connect(&mut client, &mut connector, &broker, false).await;
    send_publish(&connection, b"next", qos1).await;
    assert_eq!(
        peer.expect_packet("PUBLISH").await.publish().payload,
        b"next"
    );
}

/// Nothing is stored while waiting for a connection, and it ends if there will never be one.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_waiting_for_a_connection() {
    let broker = AsyncBroker::new();
    let mut client = build(builder());
    let mut connector = connector(&broker);
    let mut duplex = client.duplex(&mut connector).unwrap();
    let pkid = duplex.reserve_pkid().unwrap();
    let qos0 = PublishBuilder::new("a/b", b"payload");
    let publish = qos0.qos(qos1(pkid));

    // It can't connect while waiting
    assert!(duplex.publish(publish).await.is_err());

    let (reader, writer) = duplex.split();
    assert!(writer.publish(qos0).await.is_err());
    let invalid = PublishBuilder::new("a/#", b"payload").qos(qos1(pkid));
    let err = writer.publish(invalid).await.unwrap_err();
    assert_eq!(err.mqtt_kind(), Some(ErrorKind::Invalid));
    assert!(timeout(SHORT, writer.publish(publish)).await.is_err());

    // Without a reader
    let (res, ()) = tokio::join!(writer.publish(publish), async {
        tokio::time::sleep(SHORT).await;
        drop(reader);
    });
    assert_eq!(res.unwrap_err().mqtt_kind(), Some(ErrorKind::Closed));

    writer.release_pkid(pkid).unwrap();
    drop(duplex);

    assert_eq!(with_big_stack(|| unacked(&client.into_store())), []);
}

/// The client can't connect again after a disconnect, so it doesn't wait anymore.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disconnect_ends_a_publish_waiting_for_a_connection() {
    let broker = AsyncBroker::new();
    let (mut reader, writer) = halves(&broker, builder());
    drop(accept(&mut reader, &broker, false).await);
    assert!(reader.recv().await.is_err());

    let pkid = writer.reserve_pkid().unwrap();
    // In another task, so it's polled only if it's woken up
    let waiting = tokio::spawn(async move {
        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid));

        writer.publish(publish).await.unwrap_err().mqtt_kind()
    });
    assert!(!completes(&waiting).await);

    writer.disconnect().await.unwrap();
    assert_eq!(waiting.await.unwrap(), Some(ErrorKind::Closed));
    // Nothing was stored
    writer.release_pkid(pkid).unwrap();
    assert!(reader.connect().await.is_err());
}

/// The session continues with a new client that has the same store.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn store_of_a_previous_client() {
    let broker = AsyncBroker::new();
    let mut connector = connector(&broker);
    let mut client = build(builder());
    let (connection, _peer, _) = connect(&mut client, &mut connector, &broker, false).await;
    let sent = send_publish(&connection, b"payload", qos1).await;
    drop(connection);
    let store = with_big_stack(|| Box::new(client.into_store()));
    assert_eq!(unacked(&*store), [sent]);

    let mut client: Box<Client> =
        with_big_stack(|| Box::new(builder().store(*store).build().unwrap()));
    let (mut connection, mut peer, _) = connect(&mut client, &mut connector, &broker, true).await;
    assert!(timeout(SHORT, connection.recv()).await.is_err());
    let publish = peer.expect_packet("PUBLISH").await.publish();
    assert_eq!((publish.pkid, publish.dup), (Some(sent.get()), true));
    drop(connection);

    // The Server has another session for it
    let err = with_big_stack(|| {
        builder_for("other")
            .store(client.into_store())
            .build::<TestMutex, RX, TX>()
            .map(drop)
            .unwrap_err()
    });
    assert_eq!(err.kind(), ErrorKind::Invalid);
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn connect_errors_can_be_retried() {
    let broker = AsyncBroker::new();
    // Windows tries again for about 2 seconds when the connection is refused
    let max = if cfg!(windows) {
        Duration::from_secs(3)
    } else {
        Duration::from_millis(200)
    };
    let mut client = build(builder().timeout(max));
    let mut ok = connector(&broker);

    // Nothing is listening on the port
    let unused = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut closed = TokioConnector::new(unused.local_addr().unwrap());
    drop(unused);
    let mut duplex = client.duplex(&mut closed).unwrap();
    let err = duplex.connect().await.unwrap_err();
    assert!(matches!(err, ConnectError::Connector(_)), "{err}");
    drop(duplex);

    let mut duplex = client.duplex(&mut ok).unwrap();

    let accept = broker.accept_later(connack(false, 5));
    let err = duplex.connect().await.unwrap_err();
    assert!(
        matches!(err, ConnectError::Refused(ReturnCode::NotAuthorized)),
        "{err}"
    );
    accept.await.unwrap().0.assert_closed().await;

    // No CONNACK
    let accept = broker.accept_later(vec![]);
    let err = duplex.connect().await.unwrap_err();
    assert!(
        matches!(err, ConnectError::Connection(Error::TimedOut)),
        "{err}"
    );
    accept.await.unwrap().0.assert_closed().await;

    // The future is dropped
    let accept = broker.accept_later(vec![]);
    assert!(timeout(SHORT, duplex.connect()).await.is_err());
    accept.await.unwrap().0.assert_closed().await;

    let accept = broker.accept_later(connack(false, 0));
    duplex.connect().await.unwrap();
    let mut peer = accept.await.unwrap().0;
    recv_ping(&mut duplex, &mut peer).await;

    // Already connected
    assert!(duplex.connect().await.is_err());
    recv_ping(&mut duplex, &mut peer).await;
}

/// A connection that was never dropped can't be used anymore, and the slots are counted again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn forgotten_connection() {
    let broker = AsyncBroker::new();
    let builder = builder().max_inflight(pkid(1));
    let mut client = build(builder);
    let mut connector = connector(&broker);

    let (connection, _peer, _) = connect(&mut client, &mut connector, &broker, false).await;
    std::mem::forget(connection);

    let (connection, mut peer, _) = connect(&mut client, &mut connector, &broker, false).await;
    let pkid = send_publish(&connection, b"payload", qos1).await;
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), pkid.get());
}

/// It's final, the client can't connect again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn disconnect_is_final() {
    let broker = AsyncBroker::new();
    let mut client = build(builder());
    let mut connector = connector(&broker);

    let (mut connection, mut peer, _) = connect(&mut client, &mut connector, &broker, false).await;
    connection.disconnect().await.unwrap();
    assert!(connection.recv().await.is_err());
    let err = connection.disconnect().await.unwrap_err();
    assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));
    drop(connection);
    assert_eq!(peer.expect_packet("DISCONNECT").await.header, 0xE0);
    peer.assert_closed().await;

    let mut duplex = client.duplex(&mut connector).unwrap();
    let err = duplex.connect().await.unwrap_err();
    let ConnectError::Connection(err) = err else {
        panic!("unexpected error {err}");
    };
    assert_eq!(err.mqtt_kind(), Some(ErrorKind::Closed));
}

/// A writer that waits for an acknowledgement continues after the reconnection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn waiting_writer_continues_on_the_next_connection() {
    let broker = AsyncBroker::new();
    let (mut reader, writer) = halves(&broker, builder().max_inflight(pkid(1)));
    let mut peer = accept(&mut reader, &broker, false).await;
    let first = send_publish(&writer, b"first", qos1).await;
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), first.get());
    let waiting = publish_later(writer, b"waiting", qos1);
    peer.assert_no_packet(SHORT).await;

    // Protocol violation
    peer.send(&connack(false, 0)).await;
    assert!(!matches!(reader.recv().await, Ok(Packet::ConnAck(_))));
    // Before the client is dropped
    peer.assert_closed().await;
    assert!(!completes(&waiting).await);

    let mut peer = accept(&mut reader, &broker, true).await;
    assert!(timeout(SHORT, reader.recv()).await.is_err());
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), first.get());
    peer.assert_no_packet(SHORT).await;
    peer.send(&puback(first.get())).await;
    assert!(matches!(reader.recv().await.unwrap(), Packet::PubAck(_)));
    let waiting = waiting.await.unwrap();
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), waiting.get());
}

/// The bytes left by the previous connection are not written to the next one.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn reconnects_while_a_packet_is_being_written() {
    let broker = AsyncBroker::new();
    let (mut reader, writer) = halves(&broker, builder());

    for _ in 0..3 {
        let mut peer = accept(&mut reader, &broker, true).await;
        let big = tokio::spawn(async move {
            let payload = vec![0x42; TX / 2];

            writer.publish(PublishBuilder::new("big", &payload)).await
        });
        tokio::time::sleep(SHORT).await;
        assert!(!big.is_finished());
        // With the socket still open, the lock is not released by its error
        peer.send(&connack(false, 0)).await;
        assert!(reader.recv().await.is_err());

        let mut next = accept(&mut reader, &broker, true).await;
        assert!(big.await.unwrap().is_err());
        writer
            .publish(PublishBuilder::new("next", b"payload"))
            .await
            .unwrap();
        assert_eq!(next.expect_packet("PUBLISH").await.publish().topic, b"next");
        drop(next);
        assert!(reader.recv().await.is_err());
    }
}

/// Many tasks publish while the connection is lost over and over.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_lost_with_many_reconnections() {
    const TASKS: u8 = 6;
    const MESSAGES: u8 = 40;

    let broker = AsyncBroker::new();
    let (mut reader, writer) = halves(&broker, builder().max_inflight(pkid(4)));

    for task in 0..TASKS {
        tokio::spawn(async move {
            for message in 0..MESSAGES {
                send_publish(&writer, &[task, message], qos1).await;
            }
        });
    }
    let server = tokio::spawn(async move {
        let mut last = [None; TASKS as usize];
        let mut answer = connack(false, 0);

        while last != [Some(MESSAGES - 1); TASKS as usize] {
            let mut peer = broker.accept().await;
            peer.next_packet(WAIT).await.expect("CONNECT");
            peer.send(&answer).await;
            answer = connack(true, 0);

            // The last ones are never acknowledged
            for count in 0..23 {
                let Some(packet) = peer.next_packet(SHORT).await else {
                    break;
                };
                let publish = packet.publish();
                let [task, message] = publish.payload[..] else {
                    panic!("unexpected payload");
                };
                let last = &mut last[usize::from(task)];
                let next = last.map_or(0, |last: u8| last + 1);
                assert!(message == next || publish.dup, "{message} after {last:?}");
                *last = Some(message.max(last.unwrap_or(0)));
                if count < 20 {
                    peer.send(&puback(packet.pkid())).await;
                }
            }
        }
    });

    while !server.is_finished() {
        // The server is gone after the last message
        if timeout(WAIT, reader.connect())
            .await
            .is_ok_and(|res| res.is_ok())
        {
            while let Ok(Ok(_)) = timeout(WAIT, reader.recv()).await {}
        }
    }
    server.await.unwrap();
}

/// If the Server lost the Session, all the slots are free before receiving anything else.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn packets_are_discarded_if_the_session_is_lost() {
    let broker = AsyncBroker::new();
    let mut client = build(builder());
    let mut connector = connector(&broker);

    let (mut connection, mut peer, _) = connect(&mut client, &mut connector, &broker, false).await;
    let released = send_publish(&connection, b"released", qos2).await;
    recv_pubrec(&mut connection, &mut peer, released.get()).await;
    for _ in 1..SLOTS {
        send_publish(&connection, b"payload", qos1).await;
    }
    assert!(connection.reserve_pkid().is_err());
    drop(connection);

    let (mut connection, mut peer, _) = connect(&mut client, &mut connector, &broker, false).await;
    peer.assert_no_packet(SHORT).await;
    for _ in 0..SLOTS {
        let pkid = send_publish(&connection, b"again", qos1).await;
        assert_publish(&mut peer, pkid, false, b"again").await;
    }
    recv_ping(&mut connection, &mut peer).await;
}
