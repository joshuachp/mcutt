//! Section 3.12: PINGREQ, and 3.14: DISCONNECT.

#[macro_use]
mod common;

use mcutt::sync::Sender;
use mcutt::v3::packets::publish::builder::PublishBuilder;
use pretty_assertions::assert_eq;

use self::common::*;

server_side! {
    /// [MQTT-3.12.4-1] The Server MUST send a PINGRESP in response to a PINGREQ.
    fn mqtt_3_12_4_1_server_responds_pingresp;
    /// [MQTT-3.14.1-1] The Server MUST validate the DISCONNECT reserved bits.
    fn mqtt_3_14_1_1_server_validates_reserved_bits;
    /// [MQTT-3.14.4-3] On DISCONNECT the Server MUST discard the Will Message.
    fn mqtt_3_14_4_3_server_discards_will;
}

/// [MQTT-3.14.4-1] After sending a DISCONNECT the Client MUST close the Network Connection.
#[test]
fn mqtt_3_14_4_1_disconnect_closes_connection() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client.disconnect().unwrap();

        let pkt = peer.expect_packet("DISCONNECT");
        assert_eq!(pkt.header, 0xE0);

        // The connection is still in scope, it must be closed by the disconnect.
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-3.14.4-2] After sending a DISCONNECT the Client MUST NOT send any more packets.
#[test]
fn mqtt_3_14_4_2_no_packets_after_disconnect() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client.disconnect().unwrap();

        let pkt = peer.expect_packet("DISCONNECT");
        assert_eq!(pkt.header, 0xE0);

        let res = client.publish(&PublishBuilder::new("a/b", b"payload"));
        let pkt = peer.next_packet(SHORT);

        assert!(res.is_err(), "PUBLISH after DISCONNECT must be rejected");
        assert_eq!(pkt, None, "no packet after DISCONNECT");
    });
}
