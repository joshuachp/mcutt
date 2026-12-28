//! Section 3.3: PUBLISH, and 3.6: PUBREL.

mod common;

use mcutt_tokio::Receiver;
use mcutt_tokio::Sender;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

/// [MQTT-3.3.1-1] The DUP flag MUST be set to 1 when re-delivering a PUBLISH.
#[rstest]
#[case::qos1(PublishQos::AtLeastOnce { pkid: pkid(1), dup: true }, 1)]
#[case::qos2(PublishQos::ExactlyOnce { pkid: pkid(1), dup: true }, 2)]
fn mqtt_3_3_1_1_dup_flag_set_on_redelivery(#[case] qos: PublishQos, #[case] exp_qos: u8) {
    timed(move || async move {
        let (_broker, client, mut peer) = default_client().await;
        assert_eq!(client.reserve_pkid().unwrap(), pkid(1));

        client
            .publish(PublishBuilder::new("a/b", b"payload").qos(qos))
            .await
            .unwrap();

        let publish = peer.expect_packet("PUBLISH").publish();
        assert!(publish.dup, "DUP must be set");
        assert_eq!(publish.qos, exp_qos);
        assert_eq!(publish.pkid, Some(1));
    });
}

/// [MQTT-3.3.1-1] The DUP flag MUST NOT be set on the first delivery.
#[rstest]
#[case::qos1(qos1(pkid(1)))]
#[case::qos2(qos2(pkid(1)))]
fn mqtt_3_3_1_1_dup_flag_unset_on_first_delivery(#[case] qos: PublishQos) {
    timed(move || async move {
        let (_broker, client, mut peer) = default_client().await;
        assert_eq!(client.reserve_pkid().unwrap(), pkid(1));

        client
            .publish(PublishBuilder::new("a/b", b"payload").qos(qos))
            .await
            .unwrap();

        let publish = peer.expect_packet("PUBLISH").publish();
        assert!(!publish.dup, "DUP must not be set");
    });
}

/// [MQTT-3.3.1-2] The DUP flag MUST be set to 0 for all QoS 0 messages.
#[test]
fn mqtt_3_3_1_2_qos0_dup_flag_zero() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        client
            .publish(PublishBuilder::new("a/b", b"payload"))
            .await
            .unwrap();

        let publish = peer.expect_packet("PUBLISH").publish();
        assert_eq!(publish.qos, 0);
        assert!(!publish.dup);
    });
}

/// [MQTT-3.3.1-2] Changing the QoS back to 0 MUST clear the DUP flag.
#[test]
fn mqtt_3_3_1_2_qos_reset_to_0_clears_dup() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let publish = PublishBuilder::new("a/b", b"payload")
            .qos(PublishQos::AtLeastOnce {
                pkid: pkid(1),
                dup: true,
            })
            .qos(PublishQos::AtMostOnce);

        client.publish(publish).await.unwrap();

        let pkt = peer.expect_packet("PUBLISH");
        assert_eq!(pkt.flags() & 0b0110, 0, "QoS 0");
        assert_eq!(pkt.flags() & 0b1000, 0, "DUP must be 0 for QoS 0");
    });
}

/// [MQTT-3.3.1-4] A PUBLISH with both QoS bits set MUST close the Network Connection.
#[test]
fn mqtt_3_3_1_4_qos3_closes_connection() {
    assert_rejected_and_closed(publish_raw(0b0110, b"a/b", Some(1), b"payload"));
}

/// [MQTT-3.3.2-1] The Topic Name MUST be the first field of the PUBLISH variable header.
#[test]
fn mqtt_3_3_2_1_topic_is_first_field() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let pkid = send_publish(&client, b"payload", qos1).await;

        let pkt = peer.expect_packet("PUBLISH");
        let mut c = pkt.cursor();
        assert_eq!(c.str(), "a/b");
        assert_eq!(c.u16(), pkid.get());
        assert_eq!(c.rest(), b"payload");
    });
}

/// [MQTT-3.3.2-1] The Topic Name MUST be a UTF-8 encoded string.
#[test]
fn mqtt_3_3_2_1_topic_null_char_rejected() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let res = client
            .publish(PublishBuilder::new("a/\0", b"payload"))
            .await;

        peer.assert_rejected(res, "must be rejected");
    });
}

/// [MQTT-3.3.2-2] The Topic Name in the PUBLISH MUST NOT contain wildcard characters.
#[rstest]
#[case::single("a/+")]
#[case::multi("a/#")]
#[case::inner("a/+/b")]
fn mqtt_3_3_2_2_wildcard_topic_rejected(#[case] topic: &'static str) {
    timed(move || async move {
        let (_broker, client, mut peer) = default_client().await;

        let res = client.publish(PublishBuilder::new(topic, b"payload")).await;

        peer.assert_rejected(res, format!("wildcard topic {topic} must be rejected"));
    });
}

/// [MQTT-3.3.2-2] A received PUBLISH with a wildcard Topic Name MUST close the connection.
#[test]
fn mqtt_3_3_2_2_received_wildcard_topic_closes_connection() {
    assert_rejected_and_closed(publish_qos0("a/#", b"payload"));
}

/// [MQTT-3.3.4-1] The receiver of a PUBLISH MUST respond according to its QoS.
#[rstest]
#[case::qos0(0, None)]
#[case::qos1(1, Some(0x40))]
#[case::qos2(2, Some(0x50))]
fn mqtt_3_3_4_1_publish_response_by_qos(#[case] qos: u8, #[case] exp: Option<u8>) {
    timed(move || async move {
        let (_broker, mut client, mut peer) = default_client().await;

        let pkid = (qos > 0).then_some(7);
        peer.send(&publish_raw(qos << 1, b"a/b", pkid, b"payload"));

        // The application acknowledges the PUBLISH
        recv_and_ack(&mut client).await;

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
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        let pkid = send_publish(&client, b"payload", qos2).await.get();
        peer.expect_packet("PUBLISH");

        peer.send(&pubrec(pkid));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));

        let rel = peer.expect_packet("PUBREL");
        assert_eq!(rel.header, 0x62);
        assert_eq!(rel.pkid(), pkid);
    });
}

/// [MQTT-3.3.1-2] A received QoS 0 PUBLISH with the DUP flag set MUST close the connection.
#[test]
fn mqtt_3_3_1_2_received_qos0_dup_closes_connection() {
    assert_rejected_and_closed(publish_raw(0b1000, b"a/b", None, b"payload"));
}
