//! Builder of the client, and the URL to connect.

mod common;

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::Qos;
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::{BrokerUrl, MemoryStore, Receiver, Sender};
use pretty_assertions::assert_eq;

use self::common::*;

#[test]
fn build_does_not_connect() {
    timed(move || async move {
        let broker = MockBroker::new();
        let mut client = builder().store(MemoryStore::new()).build().unwrap();

        // Nothing can be sent or received
        let err = client
            .publish(PublishBuilder::new("a/b", b"payload"))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);
        let err = client.recv().await.map(drop).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);
        let err = client.disconnect().await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);
        broker.assert_no_client();

        // It can still connect after the errors
        let accept = broker.accept_later(connack(false, 0));
        client.connect(&url(&broker)).await.unwrap();
        let (mut peer, _) = accept.join().unwrap();
        recv_ping(&mut client, &mut peer).await;
    });
}

/// All the settings are used, also when connecting again.
#[test]
fn settings_are_used_for_every_connection() {
    timed(move || async move {
        let broker = MockBroker::new();
        // The required choices can be made in any order
        let store_first = Client::builder(CLIENT_ID)
            .clean_session()
            .store(MemoryStore::new())
            .keep_alive(KeepAlive::from(5))
            .will("will/topic", b"bye", Qos::ExactlyOnce, true)
            .without_tls()
            .username_password("user", b"secret")
            .build()
            .unwrap();
        let tls_first = Client::builder(CLIENT_ID)
            .username_password("user", b"secret")
            .without_tls()
            .will("will/topic", b"bye", Qos::ExactlyOnce, true)
            .keep_alive(KeepAlive::from(5))
            .store(MemoryStore::new())
            .clean_session()
            .build()
            .unwrap();

        // Each client connects twice
        for client in &mut [store_first, tls_first] {
            for _ in 0..2 {
                let accept = broker.accept_later(connack(false, 0));
                client.connect(&url(&broker)).await.unwrap();
                let (peer, connect) = accept.join().unwrap();

                let mut c = connect.cursor();
                c.take(7);
                // All the flags, except for the reserved one and with QoS 2
                assert_eq!(c.u8(), 0b1111_0110);
                assert_eq!(c.u16(), 5);
                assert_eq!(c.str(), CLIENT_ID);
                assert_eq!(c.str(), "will/topic");
                assert_eq!(c.bytes_u16(), b"bye");
                assert_eq!(c.str(), "user");
                assert_eq!(c.bytes_u16(), b"secret");
                assert!(c.is_empty());

                peer.shutdown();
                assert!(client.recv().await.is_err());
            }
        }
    });
}

/// Only the ones of the builder are sent.
#[test]
fn credentials_of_the_url_are_not_sent() {
    timed(move || async move {
        let broker = MockBroker::new();
        let url: BrokerUrl = format!("mqtt://user:secret@{}", broker.addr())
            .parse()
            .unwrap();

        let accept = broker.accept_later(connack(false, 0));
        let mut client = builder().store(MemoryStore::new()).build().unwrap();
        client.connect(&url).await.unwrap();
        let connect = accept.join().unwrap().1.connect();
        assert_eq!(
            connect.flags & (ConnectInfo::USERNAME | ConnectInfo::PASSWORD),
            0
        );

        // Explicitly
        let accept = broker.accept_later(connack(false, 0));
        let mut client = builder()
            .username_password(url.username().unwrap(), url.password().unwrap())
            .store(MemoryStore::new())
            .build()
            .unwrap();
        client.connect(&url).await.unwrap();
        let connect = accept.join().unwrap().1.connect();
        assert_eq!(
            connect.flags & (ConnectInfo::USERNAME | ConnectInfo::PASSWORD),
            ConnectInfo::USERNAME | ConnectInfo::PASSWORD
        );
    });
}

/// The host is resolved.
#[test]
fn connects_to_a_host_name() {
    timed(move || async move {
        let broker = MockBroker::new();
        let accept = broker.accept_later(connack(false, 0));
        let url: BrokerUrl = format!("mqtt://localhost:{}", broker.addr().port())
            .parse()
            .unwrap();

        let mut client = builder().store(MemoryStore::new()).build().unwrap();
        client.connect(&url).await.unwrap();
        accept.join().unwrap();
    });
}

#[cfg(not(feature = "rustls"))]
#[test]
fn mqtts_needs_the_feature() {
    timed(move || async move {
        let broker = MockBroker::new();
        let url: BrokerUrl = format!("mqtts://{}", broker.addr()).parse().unwrap();

        let mut client = builder().store(MemoryStore::new()).build().unwrap();
        let err = client.connect(&url).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Invalid);
        broker.assert_no_client();
    });
}
