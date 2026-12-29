//! Section 6: Using WebSocket as a network transport, and 7: Conformance.

use crate::client::mcutt_packets::v3::packet::Packet;
use crate::client::mcutt_packets::v3::publish::builder::PublishBuilder;
use crate::client::{Receiver, Sender};
use pretty_assertions::assert_eq;

use crate::common::*;

/// [MQTT-7.1.2-1] The Client MUST support an ordered, lossless, stream of bytes (TCP).
#[test]
fn mqtt_7_1_2_1_client_tcp_transport() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        client
            .publish(PublishBuilder::new("a/b", b"ping"))
            .await
            .unwrap();
        let p = peer.expect_packet("PUBLISH").publish();
        assert_eq!(p.payload, b"ping");

        peer.send(&publish_qos0("c/d", b"pong"));
        let pkt = client.recv().await.unwrap();
        let Packet::Publish(p) = pkt else {
            panic!("expected PUBLISH, got {pkt}");
        };
        assert_eq!((p.topic(), p.payload()), ("c/d", b"pong".as_slice()));

        client.disconnect().await.unwrap();
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
    });
}
