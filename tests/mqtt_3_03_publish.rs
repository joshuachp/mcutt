//! Section 3.3: PUBLISH, and 3.6: PUBREL.

#[macro_use]
mod common;

use mcutt::sync::Receiver;
use mcutt::v3::packets::packet::Packet;
use mcutt::v3::packets::publish::builder::{PublishBuilder, PublishQos};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

/// [MQTT-3.3.1-1] The DUP flag MUST be set to 1 when re-delivering a PUBLISH.
#[rstest]
#[case::qos1(PublishQos::AtLeastOnce { dup: true, pkid: pkid(1) }, 1)]
#[case::qos2(PublishQos::ExactlyOnce { dup: true, pkid: pkid(1) }, 2)]
fn mqtt_3_3_1_1_dup_flag_set_on_redelivery(#[case] qos: PublishQos, #[case] exp_qos: u8) {
    timed(move || {
        let (_broker, client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"payload").qos(qos))
            .unwrap();

        let publish = peer.expect_packet("PUBLISH").publish();
        assert!(publish.dup, "DUP must be set");
        assert_eq!(publish.qos, exp_qos);
        assert_eq!(publish.pkid, Some(1));
    });
}

/// [MQTT-3.3.1-1] The DUP flag MUST NOT be set on the first delivery.
#[rstest]
#[case::qos1(PublishQos::AtLeastOnce { dup: false, pkid: pkid(1) })]
#[case::qos2(PublishQos::ExactlyOnce { dup: false, pkid: pkid(1) })]
fn mqtt_3_3_1_1_dup_flag_unset_on_first_delivery(#[case] qos: PublishQos) {
    timed(move || {
        let (_broker, client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"payload").qos(qos))
            .unwrap();

        let publish = peer.expect_packet("PUBLISH").publish();
        assert!(!publish.dup, "DUP must not be set");
    });
}

/// [MQTT-3.3.1-2] The DUP flag MUST be set to 0 for all QoS 0 messages.
#[test]
fn mqtt_3_3_1_2_qos0_dup_flag_zero() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"payload"))
            .unwrap();

        let publish = peer.expect_packet("PUBLISH").publish();
        assert_eq!(publish.qos, 0);
        assert!(!publish.dup);
    });
}

/// [MQTT-3.3.1-2] Changing the QoS back to 0 MUST clear the DUP flag.
#[test]
fn mqtt_3_3_1_2_qos_reset_to_0_clears_dup() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let publish = PublishBuilder::new("a/b", b"payload")
            .qos(PublishQos::AtLeastOnce {
                dup: true,
                pkid: pkid(1),
            })
            .qos(PublishQos::AtMostOnce);

        client.publish(&publish).unwrap();

        let pkt = peer.expect_packet("PUBLISH");
        assert_eq!(pkt.flags() & 0b0110, 0, "QoS 0");
        assert_eq!(pkt.flags() & 0b1000, 0, "DUP must be 0 for QoS 0");
    });
}

/// [MQTT-3.3.1-4] A PUBLISH with both QoS bits set MUST close the Network Connection.
#[test]
fn mqtt_3_3_1_4_qos3_closes_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_raw(0b0110, b"a/b", Some(1), b"payload"));

        assert!(client.recv().is_err(), "QoS 3 must be rejected");
        peer.assert_closed();

        drop(client);
    });
}

server_side! {
    /// [MQTT-3.3.1-3] The DUP flag MUST NOT be propagated by the Server to subscribers.
    fn mqtt_3_3_1_3_server_dup_not_propagated;
    /// [MQTT-3.3.1-5] With RETAIN 1, the Server MUST store the Application Message.
    fn mqtt_3_3_1_5_server_stores_retained;
    /// [MQTT-3.3.1-6] On a new subscription, the last retained message MUST be sent.
    fn mqtt_3_3_1_6_server_sends_retained_on_subscribe;
    /// [MQTT-3.3.1-7] A QoS 0 retained message MUST discard the previous retained message.
    fn mqtt_3_3_1_7_server_qos0_retained_replaces;
    /// [MQTT-3.3.1-8] The Server MUST set RETAIN 1 for messages sent for a new subscription.
    fn mqtt_3_3_1_8_server_retain_flag_on_new_subscription;
    /// [MQTT-3.3.1-9] The Server MUST set RETAIN 0 for an established subscription.
    fn mqtt_3_3_1_9_server_retain_flag_on_established_subscription;
    /// [MQTT-3.3.1-10] A zero byte retained message MUST remove the retained message.
    fn mqtt_3_3_1_10_server_empty_retained_removes;
    /// [MQTT-3.3.1-11] A zero byte retained message MUST NOT be stored.
    fn mqtt_3_3_1_11_server_empty_retained_not_stored;
    /// [MQTT-3.3.1-12] With RETAIN 0, the Server MUST NOT store or replace retained messages.
    fn mqtt_3_3_1_12_server_retain_zero_not_stored;
    /// [MQTT-3.3.2-3] The Topic Name sent by the Server MUST match the subscription filter.
    fn mqtt_3_3_2_3_server_topic_matches_filter;
    /// [MQTT-3.3.5-1] The Server MUST respect the maximum QoS of the matching subscriptions.
    fn mqtt_3_3_5_1_server_max_qos;
    /// [MQTT-3.3.5-2] An unauthorized PUBLISH MUST be acknowledged or the connection closed.
    fn mqtt_3_3_5_2_server_unauthorized_publish;
}

/// [MQTT-3.3.2-1] The Topic Name MUST be the first field of the PUBLISH variable header.
#[test]
fn mqtt_3_3_2_1_topic_is_first_field() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .publish(
                &PublishBuilder::new("a/b", b"payload").qos(PublishQos::AtLeastOnce {
                    dup: false,
                    pkid: pkid(0x0A0B),
                }),
            )
            .unwrap();

        let pkt = peer.expect_packet("PUBLISH");
        let mut c = pkt.cursor();
        assert_eq!(c.str(), "a/b");
        assert_eq!(c.u16(), 0x0A0B);
        assert_eq!(c.rest(), b"payload");
    });
}

/// [MQTT-3.3.2-1] The Topic Name MUST be a UTF-8 encoded string.
#[test]
fn mqtt_3_3_2_1_topic_null_char_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let res = client.publish(&PublishBuilder::new("a/\0", b"payload"));

        assert!(res.is_err());
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-3.3.2-2] The Topic Name in the PUBLISH MUST NOT contain wildcard characters.
#[rstest]
#[case::single("a/+")]
#[case::multi("a/#")]
#[case::inner("a/+/b")]
fn mqtt_3_3_2_2_wildcard_topic_rejected(#[case] topic: &'static str) {
    timed(move || {
        let (_broker, client, mut peer) = default_client();

        let res = client.publish(&PublishBuilder::new(topic, b"payload"));

        assert!(res.is_err(), "wildcard topic {topic} must be rejected");
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-3.3.2-2] A received PUBLISH with a wildcard Topic Name MUST close the connection.
#[test]
fn mqtt_3_3_2_2_received_wildcard_topic_closes_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos0("a/#", b"payload"));

        assert!(client.recv().is_err(), "wildcard topic must be rejected");
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-3.3.4-1] The receiver of a PUBLISH MUST respond according to its QoS.
#[rstest]
#[case::qos0(0, None)]
#[case::qos1(1, Some(0x40))]
#[case::qos2(2, Some(0x50))]
fn mqtt_3_3_4_1_publish_response_by_qos(#[case] qos: u8, #[case] exp: Option<u8>) {
    timed(move || {
        let (_broker, mut client, mut peer) = default_client();

        let pkid = (qos > 0).then_some(7);
        peer.send(&publish_raw(qos << 1, b"a/b", pkid, b"payload"));

        assert!(matches!(client.recv().unwrap(), Packet::Publish(_)));

        match exp {
            None => peer.assert_no_packet(SHORT),
            Some(header) => {
                let pkt = peer.expect_packet("PUBLISH response");
                assert_eq!(pkt.header, header);
                assert_eq!(pkt.pkid(), 7);
            }
        }
    });
}

/// [MQTT-3.6.1-1] The PUBREL fixed header flags MUST be 0,0,1,0.
#[test]
fn mqtt_3_6_1_1_pubrel_reserved_flags() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        client
            .publish(
                &PublishBuilder::new("a/b", b"payload").qos(PublishQos::ExactlyOnce {
                    dup: false,
                    pkid: pkid(1),
                }),
            )
            .unwrap();
        peer.expect_packet("PUBLISH");

        peer.send(&pubrec(1));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));

        let rel = peer.expect_packet("PUBREL");
        assert_eq!(rel.header, 0x62);
    });
}
