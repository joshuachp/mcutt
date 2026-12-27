//! Section 3.10: UNSUBSCRIBE.

#[macro_use]
mod common;

use mcutt::sync::Sender;
use mcutt::v3::packets::unsubscribe::builder::UnsubscribeBuilder;
use pretty_assertions::assert_eq;

use self::common::*;

/// [MQTT-3.10.1-1] The UNSUBSCRIBE fixed header flags MUST be 0,0,1,0.
#[test]
fn mqtt_3_10_1_1_unsubscribe_reserved_flags() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .unsubscribe(&UnsubscribeBuilder::with_topic(pkid(1), "a/b"))
            .unwrap();

        let pkt = peer.expect_packet("UNSUBSCRIBE");
        assert_eq!(pkt.header, 0xA2);
    });
}

/// [MQTT-3.10.3-1] The Topic Filters MUST be UTF-8 encoded strings, packed contiguously.
#[test]
fn mqtt_3_10_3_1_filters_packed_contiguously() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .unsubscribe(&UnsubscribeBuilder::new(pkid(1), ["a/b", "ü/#"]))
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
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let res = client.unsubscribe(&UnsubscribeBuilder::with_topic(pkid(1), "a/\0"));

        assert!(res.is_err());
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-3.10.3-2] The UNSUBSCRIBE payload MUST contain at least one Topic Filter.
#[test]
fn mqtt_3_10_3_2_empty_unsubscribe_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let filters: Vec<&str> = Vec::new();
        let res = client.unsubscribe(&UnsubscribeBuilder::new(pkid(1), filters));

        assert!(
            res.is_err(),
            "UNSUBSCRIBE without filters is a protocol violation"
        );
        peer.assert_no_packet(SHORT);
    });
}

server_side! {
    /// [MQTT-3.10.4-1] The filters MUST be compared character-by-character.
    fn mqtt_3_10_4_1_server_compares_filters;
    /// [MQTT-3.10.4-2] After deleting a Subscription the Server MUST stop adding messages.
    fn mqtt_3_10_4_2_server_stops_new_messages;
    /// [MQTT-3.10.4-3] The Server MUST complete the delivery of QoS 1 and 2 messages.
    fn mqtt_3_10_4_3_server_completes_inflight;
    /// [MQTT-3.10.4-4] The Server MUST respond with an UNSUBACK with the same Packet Identifier.
    fn mqtt_3_10_4_4_server_responds_unsuback;
    /// [MQTT-3.10.4-5] The Server MUST respond with an UNSUBACK even if nothing was deleted.
    fn mqtt_3_10_4_5_server_unsuback_without_deletion;
    /// [MQTT-3.10.4-6] Multiple filters MUST be handled as a sequence, with one UNSUBACK.
    fn mqtt_3_10_4_6_server_multiple_filters;
}
