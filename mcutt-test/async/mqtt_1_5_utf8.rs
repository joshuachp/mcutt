//! Section 1.5.3: UTF-8 encoded strings.

use rstest::rstest;

use crate::client::Receiver;
use crate::client::Sender;
use crate::client::mcutt_packets::v3::packet::Packet;
use crate::client::mcutt_packets::v3::publish::builder::PublishBuilder;

use crate::common::*;

/// [MQTT-1.5.3-1] Ill-formed UTF-8 (a surrogate code point) MUST close the network connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_1_5_3_1_ill_formed_utf8_closes_connection() {
    // U+D800 encoded as UTF-8
    assert_rejected_and_closed(publish_raw(0, b"a/\xED\xA0\x80", None, b"payload")).await;
}

/// [MQTT-1.5.3-1] Ill-formed UTF-8 (invalid continuation byte) MUST close the network connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_1_5_3_1_invalid_utf8_sequence_closes_connection() {
    assert_rejected_and_closed(publish_raw(0, b"a/\xC3\x28", None, b"payload")).await;
}

/// [MQTT-1.5.3-2] A received string with U+0000 MUST close the network connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_1_5_3_2_received_null_char_closes_connection() {
    assert_rejected_and_closed(publish_raw(0, b"a\0b", None, b"payload")).await;
}

/// [MQTT-1.5.3-2] A string sent by the client MUST NOT include U+0000.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_1_5_3_2_sent_null_char_is_rejected() {
    let (_broker, client, mut peer) = default_client().await;

    let res = client
        .publish(PublishBuilder::new("a\0b", b"payload"))
        .await;

    peer.assert_rejected(res, "U+0000 in a topic must be rejected")
        .await;
}

/// [MQTT-1.5.3-3] The sequence 0xEF 0xBB 0xBF MUST NOT be skipped or stripped by the receiver.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_1_5_3_3_bom_is_not_stripped() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_raw(
        0,
        b"\xEF\xBB\xBFa/\xEF\xBB\xBFb",
        None,
        b"payload",
    ))
    .await;

    let pkt = client.recv().await.expect("valid PUBLISH");
    let Packet::Publish(publish) = pkt else {
        panic!("expected PUBLISH, got {pkt}");
    };

    assert_eq!(publish.topic(), "\u{FEFF}a/\u{FEFF}b");
}
