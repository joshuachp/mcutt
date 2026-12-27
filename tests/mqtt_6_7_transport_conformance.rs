//! Section 6: Using WebSocket as a network transport, and 7: Conformance.

#[macro_use]
mod common;

use mcutt::sync::{Receiver, Sender};
use mcutt::v3::packets::packet::Packet;
use mcutt::v3::packets::publish::builder::PublishBuilder;
use pretty_assertions::assert_eq;

use self::common::*;

unsupported! {
    "unsupported: no WebSocket transport",
    /// [MQTT-6.0.0-1] MQTT Control Packets MUST be sent in WebSocket binary data frames.
    fn mqtt_6_0_0_1_websocket_binary_frames;
    /// [MQTT-6.0.0-2] The receiver MUST NOT assume packets are aligned on frame boundaries.
    fn mqtt_6_0_0_2_websocket_frame_alignment;
    /// [MQTT-6.0.0-3] The client MUST include "mqtt" in the WebSocket Sub Protocols.
    fn mqtt_6_0_0_3_websocket_subprotocol_offered;
    /// [MQTT-6.0.0-4] The WebSocket Sub Protocol selected by the server MUST be "mqtt".
    fn mqtt_6_0_0_4_websocket_subprotocol_selected;
}

unsupported! {
    "unsupported: interoperability with other implementations is not testable here",
    /// [MQTT-7.0.0-2] Implementations MUST NOT require extensions to interoperate.
    fn mqtt_7_0_0_2_no_extensions_required;
}

server_side! {
    /// [MQTT-7.0.0-1] A Server that also connects to other Servers MUST conform as a Client.
    fn mqtt_7_0_0_1_server_bridge_conformance;
    /// [MQTT-7.1.1-1] A Server MUST support an ordered, lossless, byte stream transport.
    fn mqtt_7_1_1_1_server_transport;
}

/// [MQTT-7.1.2-1] The Client MUST support an ordered, lossless, stream of bytes (TCP).
#[test]
fn mqtt_7_1_2_1_client_tcp_transport() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"ping"))
            .unwrap();
        let p = peer.expect_packet("PUBLISH").publish();
        assert_eq!(p.payload, b"ping");

        peer.send(&publish_qos0("c/d", b"pong"));
        let pkt = client.recv().unwrap();
        let Packet::Publish(p) = pkt else {
            panic!("expected PUBLISH, got {pkt}");
        };
        assert_eq!((p.topic(), p.payload()), ("c/d", b"pong".as_slice()));

        client.disconnect().unwrap();
        assert_eq!(peer.expect_packet("DISCONNECT").header, 0xE0);
    });
}
