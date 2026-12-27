//! Section 1.5.3: UTF-8 encoded strings.

#[macro_use]
mod common;

use mcutt::sync::Receiver;
use mcutt::v3::packets::packet::Packet;
use mcutt::v3::packets::publish::builder::PublishBuilder;

use self::common::*;

/// [MQTT-1.5.3-1] Ill-formed UTF-8 (a surrogate code point) MUST close the network connection.
#[test]
fn mqtt_1_5_3_1_ill_formed_utf8_closes_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        // U+D800 encoded as UTF-8
        peer.send(&publish_raw(0, b"a/\xED\xA0\x80", None, b"payload"));

        assert!(client.recv().is_err(), "ill-formed UTF-8 must be rejected");
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-1.5.3-1] Ill-formed UTF-8 (invalid continuation byte) MUST close the network connection.
#[test]
fn mqtt_1_5_3_1_invalid_utf8_sequence_closes_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_raw(0, b"a/\xC3\x28", None, b"payload"));

        assert!(client.recv().is_err(), "invalid UTF-8 must be rejected");
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-1.5.3-2] A received string with U+0000 MUST close the network connection.
#[test]
fn mqtt_1_5_3_2_received_null_char_closes_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_raw(0, b"a\0b", None, b"payload"));

        assert!(client.recv().is_err(), "U+0000 must be rejected");
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-1.5.3-2] A string sent by the client MUST NOT include U+0000.
#[test]
fn mqtt_1_5_3_2_sent_null_char_is_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let res = client.publish(&PublishBuilder::new("a\0b", b"payload"));

        assert!(res.is_err(), "U+0000 in a topic must be rejected");
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-1.5.3-3] The sequence 0xEF 0xBB 0xBF MUST NOT be skipped or stripped by the receiver.
#[test]
fn mqtt_1_5_3_3_bom_is_not_stripped() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_raw(
            0,
            b"\xEF\xBB\xBFa/\xEF\xBB\xBFb",
            None,
            b"payload",
        ));

        let pkt = client.recv().expect("valid PUBLISH");
        let Packet::Publish(publish) = pkt else {
            panic!("expected PUBLISH, got {pkt}");
        };

        assert_eq!(publish.topic(), "\u{FEFF}a/\u{FEFF}b");
    });
}
