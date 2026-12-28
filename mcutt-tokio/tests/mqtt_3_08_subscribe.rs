//! Section 3.8: SUBSCRIBE, and 3.9: SUBACK.

mod common;

use mcutt_tokio::Sender;
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use pretty_assertions::assert_eq;

use self::common::*;

/// [MQTT-3.8.1-1] The SUBSCRIBE fixed header flags MUST be 0,0,1,0.
#[test]
fn mqtt_3_8_1_1_subscribe_reserved_flags() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        client
            .subscribe(SubscribeBuilder::with_topic(&SubscribeFilter {
                topic: "a/b",
                qos: RequestedQos::AtMostOnce,
            }))
            .await
            .unwrap();

        let pkt = peer.expect_packet("SUBSCRIBE");
        assert_eq!(pkt.header, 0x82);
    });
}

/// [MQTT-3.8.3-1] The Topic Filters MUST be UTF-8 encoded strings.
#[test]
fn mqtt_3_8_3_1_filters_are_utf8_strings() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let filters = [
            SubscribeFilter {
                topic: "a/b",
                qos: RequestedQos::AtMostOnce,
            },
            SubscribeFilter {
                topic: "ü/+",
                qos: RequestedQos::AtLeastOnce,
            },
        ];

        client
            .subscribe(SubscribeBuilder::new(&filters))
            .await
            .unwrap();

        let pkt = peer.expect_packet("SUBSCRIBE");
        let mut c = pkt.cursor();
        assert_eq!(c.u16(), 1);
        assert_eq!(c.str(), "a/b");
        assert_eq!(c.u8(), 0);
        assert_eq!(c.str(), "ü/+");
        assert_eq!(c.u8(), 1);
        assert!(c.is_empty());
    });
}

/// [MQTT-3.8.3-1] A Topic Filter with U+0000 MUST be rejected.
#[test]
fn mqtt_3_8_3_1_filter_null_char_rejected() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let res = client
            .subscribe(SubscribeBuilder::with_topic(&SubscribeFilter {
                topic: "a/\0",
                qos: RequestedQos::AtMostOnce,
            }))
            .await;

        peer.assert_rejected(res, "must be rejected");
    });
}

/// [MQTT-3.8.3-3] The SUBSCRIBE payload MUST contain at least one Topic Filter / QoS pair.
#[test]
fn mqtt_3_8_3_3_empty_subscribe_rejected() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let res = client.subscribe(SubscribeBuilder::new(&[])).await;

        peer.assert_rejected(res, "SUBSCRIBE without filters is a protocol violation");
    });
}

/// [MQTT-3-8.3-4] The reserved bits of the Requested QoS MUST be zero and QoS 0, 1 or 2.
#[test]
fn mqtt_3_8_3_4_requested_qos_byte() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let filters = [
            SubscribeFilter {
                topic: "a",
                qos: RequestedQos::AtMostOnce,
            },
            SubscribeFilter {
                topic: "b",
                qos: RequestedQos::AtLeastOnce,
            },
            SubscribeFilter {
                topic: "c",
                qos: RequestedQos::ExactlyOnce,
            },
        ];

        client
            .subscribe(SubscribeBuilder::new(&filters))
            .await
            .unwrap();

        let pkt = peer.expect_packet("SUBSCRIBE");
        let mut c = pkt.cursor();
        c.u16();

        for exp in 0..=2u8 {
            c.str();
            let qos = c.u8();
            assert_eq!(qos & 0b1111_1100, 0, "reserved bits must be zero");
            assert_eq!(qos, exp);
        }
    });
}

/// [MQTT-3.9.3-2] A SUBACK with a reserved return code MUST close the Network Connection.
#[rstest::rstest]
#[case::qos3(0x03)]
#[case::reserved(0x7F)]
#[case::failure_bits(0x81)]
fn mqtt_3_9_3_2_received_reserved_return_code_closes_connection(#[case] code: u8) {
    use mcutt_tokio::Receiver;

    timed(move || async move {
        let (_broker, mut client, mut peer) = default_client().await;

        let pkid = client
            .subscribe(SubscribeBuilder::with_topic(&SubscribeFilter {
                topic: "a/b",
                qos: RequestedQos::AtMostOnce,
            }))
            .await
            .unwrap();
        peer.expect_packet("SUBSCRIBE");

        peer.send(&suback(pkid.get(), &[code]));

        assert!(
            client.recv().await.is_err(),
            "SUBACK return code {code:#04x} must be rejected"
        );
        peer.assert_closed();
    });
}
