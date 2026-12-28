//! Section 3.10: UNSUBSCRIBE.

mod common;

use mcutt_tokio::Sender;
use mcutt_tokio::mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use pretty_assertions::assert_eq;

use self::common::*;

/// [MQTT-3.10.1-1] The UNSUBSCRIBE fixed header flags MUST be 0,0,1,0.
#[test]
fn mqtt_3_10_1_1_unsubscribe_reserved_flags() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        client
            .unsubscribe(UnsubscribeBuilder::with_topic("a/b"))
            .await
            .unwrap();

        let pkt = peer.expect_packet("UNSUBSCRIBE");
        assert_eq!(pkt.header, 0xA2);
    });
}

/// [MQTT-3.10.3-1] The Topic Filters MUST be UTF-8 encoded strings, packed contiguously.
#[test]
fn mqtt_3_10_3_1_filters_packed_contiguously() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        client
            .unsubscribe(UnsubscribeBuilder::new(["a/b", "ü/#"]))
            .await
            .unwrap();

        let pkt = peer.expect_packet("UNSUBSCRIBE");
        let mut c = pkt.cursor();
        assert_eq!(c.u16(), 1);
        assert_eq!(c.str(), "a/b");
        assert_eq!(c.str(), "ü/#");
        assert!(c.is_empty(), "no bytes between or after the filters");
    });
}

/// [MQTT-3.10.3-1] A Topic Filter with U+0000 MUST be rejected.
#[test]
fn mqtt_3_10_3_1_filter_null_char_rejected() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let res = client
            .unsubscribe(UnsubscribeBuilder::with_topic("a/\0"))
            .await;

        peer.assert_rejected(res, "must be rejected");
    });
}

/// [MQTT-3.10.3-2] The UNSUBSCRIBE payload MUST contain at least one Topic Filter.
#[test]
fn mqtt_3_10_3_2_empty_unsubscribe_rejected() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let filters: Vec<&str> = Vec::new();
        let res = client.unsubscribe(UnsubscribeBuilder::new(filters)).await;

        peer.assert_rejected(res, "UNSUBSCRIBE without filters is a protocol violation");
    });
}
