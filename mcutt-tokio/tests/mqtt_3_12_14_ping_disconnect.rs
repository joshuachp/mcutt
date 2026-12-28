//! Section 3.12: PINGREQ, and 3.14: DISCONNECT.

mod common;

use mcutt_tokio::Sender;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use pretty_assertions::assert_eq;

use self::common::*;

/// [MQTT-3.14.4-1] After sending a DISCONNECT the Client MUST close the Network Connection.
#[test]
fn mqtt_3_14_4_1_disconnect_closes_connection() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        client.disconnect().await.unwrap();

        let pkt = peer.expect_packet("DISCONNECT");
        assert_eq!(pkt.header, 0xE0);

        // The connection is still in scope, it must be closed by the disconnect.
        peer.assert_closed();
    });
}

/// [MQTT-3.14.4-2] After sending a DISCONNECT the Client MUST NOT send any more packets.
#[test]
fn mqtt_3_14_4_2_no_packets_after_disconnect() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        client.disconnect().await.unwrap();

        let pkt = peer.expect_packet("DISCONNECT");
        assert_eq!(pkt.header, 0xE0);

        let res = client.publish(PublishBuilder::new("a/b", b"payload")).await;
        let pkt = peer.next_packet(SHORT);

        assert!(res.is_err(), "PUBLISH after DISCONNECT must be rejected");
        assert_eq!(pkt, None, "no packet after DISCONNECT");
    });
}
