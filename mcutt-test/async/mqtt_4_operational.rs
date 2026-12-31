//! Section 4: Operational behavior.

use std::time::Duration;

use crate::client::mcutt_packets::v3::packet::Packet;
use crate::client::mcutt_packets::v3::publish::PublishAck;
use crate::client::mcutt_packets::v3::publish::builder::PublishBuilder;
use crate::client::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use crate::client::mcutt_packets::v3::subscribe::topic::RequestedQos;
use crate::client::{Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use crate::common::*;

/// Delay before the sentinel, so it arrives after the client polled the socket again.
const DELAY: Duration = Duration::from_millis(50);

/// [MQTT-4.3.1-1] QoS 0 sender MUST send a PUBLISH with QoS=0, DUP=0.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_1_1_qos0_sender() {
    let (_broker, client, mut peer) = default_client().await;

    client
        .publish(PublishBuilder::new("a/b", b"payload"))
        .await
        .unwrap();

    let p = peer.expect_packet("PUBLISH").await.publish();
    assert_eq!((p.qos, p.dup, p.pkid), (0, false, None));
}

/// [MQTT-4.3.2-1] QoS 1 sender MUST send QoS=1, DUP=0 with an unused Packet Identifier.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_2_1_qos1_sender_flags() {
    let (_broker, client, mut peer) = default_client().await;

    let pkid = send_publish(&client, b"payload", qos1).await;

    let p = peer.expect_packet("PUBLISH").await.publish();
    assert_eq!((p.qos, p.dup, p.pkid), (1, false, Some(pkid.get())));
}

/// [MQTT-4.3.2-1] QoS 1 sender MUST treat the PUBLISH as unacknowledged until the PUBACK, so the
/// Packet Identifier is in use until then.
///
/// Reusing the identifier after the PUBACK is only allowed by the spec; the test pins mcutt's
/// lowest free identifier allocation to observe the release.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_2_1_qos1_pkid_in_use_until_puback() {
    let (_broker, mut client, mut peer) = default_client().await;

    let publish = async |payload: &'static [u8]| send_publish(&client, payload, qos1).await;

    let first = publish(b"1").await;
    peer.expect_packet("PUBLISH").await;

    // The pkid is in use until the PUBACK
    let second = publish(b"2").await;
    assert_ne!(
        first, second,
        "the Packet Identifier is still unacknowledged"
    );
    peer.expect_packet("PUBLISH").await;

    peer.send(&puback(first.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

    recv_ping(&mut client, &mut peer).await;

    let third = send_publish(&client, b"3", qos1).await;
    assert_eq!(
        third, first,
        "the Packet Identifier is free after the PUBACK"
    );
    peer.expect_packet("PUBLISH").await;
}

/// [MQTT-4.3.2-2] QoS 1 receiver MUST respond with a PUBACK with the Packet Identifier.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_2_2_qos1_receiver_puback() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_qos1("a/b", 9, false, b"payload")).await;
    recv_and_ack(&mut client).await;

    let ack = peer.expect_packet("PUBACK").await;
    assert_eq!((ack.header, ack.pkid()), (0x40, 9));
}

/// [MQTT-4.3.2-2] After the PUBACK, a PUBLISH with the same Packet Identifier is a new
/// publication, irrespective of the DUP flag.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_2_2_qos1_same_pkid_after_puback_is_new() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_qos1("a/b", 9, false, b"first")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"first");
    let ack = peer.expect_packet("first PUBACK").await;
    assert_eq!((ack.header, ack.pkid()), (0x40, 9));

    peer.send(&publish_qos1("a/b", 9, true, b"second")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"second");
    let ack = peer.expect_packet("second PUBACK").await;
    assert_eq!((ack.header, ack.pkid()), (0x40, 9));
}

/// [MQTT-4.3.3-1] QoS 2 sender MUST send QoS=2, DUP=0, and a PUBREL with the same Packet
/// Identifier when the PUBREC is received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_3_1_qos2_sender() {
    let (_broker, mut client, mut peer) = default_client().await;

    let pkid = send_publish(&client, b"payload", qos2).await.get();

    let p = peer.expect_packet("PUBLISH").await.publish();
    assert_eq!((p.qos, p.dup, p.pkid), (2, false, Some(pkid)));

    peer.send(&pubrec(pkid)).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
    // The application is still handling it
    peer.assert_no_packet(SHORT).await;
    recv_ping(&mut client, &mut peer).await;

    let rel = peer.expect_packet("PUBREL").await;
    assert_eq!((rel.header, rel.pkid()), (0x62, pkid));

    peer.send(&pubcomp(pkid)).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));

    // The PUBLISH MUST NOT be re-sent after the PUBREL.
    peer.assert_no_packet(SHORT).await;
}

/// [MQTT-4.3.3-1] QoS 2 sender MUST treat the PUBLISH as unacknowledged until the PUBREC, and
/// the PUBREL until the PUBCOMP, so the Packet Identifier is in use until the PUBCOMP.
///
/// Reusing the identifier after the PUBCOMP is only allowed by the spec; the test pins mcutt's
/// lowest free identifier allocation to observe the release.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_3_1_qos2_pkid_in_use_until_pubcomp() {
    let (_broker, mut client, mut peer) = default_client().await;

    let mut publish = async |payload: &'static [u8]| {
        let pkid = send_publish(&client, payload, qos2).await;
        peer.expect_packet("PUBLISH").await;

        pkid
    };

    let first = publish(b"1").await;
    let second = publish(b"2").await;
    assert_ne!(
        first, second,
        "the Packet Identifier is still unacknowledged"
    );

    recv_pubrec(&mut client, &mut peer, first.get()).await;
    assert_eq!(peer.expect_packet("PUBREL").await.pkid(), first.get());

    // Still in use until the PUBCOMP
    let third = send_publish(&client, b"3", qos2).await;
    assert!(third != first && third != second, "pkid {third} is in use");
    peer.expect_packet("PUBLISH").await;

    peer.send(&pubcomp(first.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));

    recv_ping(&mut client, &mut peer).await;

    let fourth = send_publish(&client, b"4", qos2).await;
    assert_eq!(
        fourth, first,
        "the Packet Identifier is free after the PUBCOMP"
    );
}

/// [MQTT-4.3.3-2] QoS 2 receiver MUST respond with a PUBREC with the Packet Identifier.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_3_2_qos2_receiver_pubrec() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_qos2("a/b", 9, false, b"payload")).await;
    recv_and_ack(&mut client).await;

    let rec = peer.expect_packet("PUBREC").await;
    assert_eq!((rec.header, rec.pkid()), (0x50, 9));
}

/// [MQTT-4.3.3-2] Until the PUBREL, a duplicate PUBLISH MUST be acknowledged with a PUBREC and
/// MUST NOT be delivered again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_3_2_qos2_duplicate_not_redelivered() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_qos2("a/b", 9, false, b"payload")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"payload");

    peer.send(&publish_qos2("a/b", 9, true, b"payload")).await;
    peer.send_delayed(publish_qos0(SENTINEL, b""), DELAY);

    let received = recv_until_sentinel(&mut client).await;
    assert!(
        !received
            .iter()
            .any(|r| matches!(r, Received::Publish { .. })),
        "duplicate QoS 2 PUBLISH delivered again: {received:?}"
    );

    // Both the original and the duplicate are acknowledged.
    for i in 0..2 {
        let rec = peer.expect_packet("PUBREC").await;
        assert_eq!((rec.header, rec.pkid()), (0x50, 9), "PUBREC {i}");
    }
}

/// [MQTT-4.3.3-2] QoS 2 receiver MUST respond to a PUBREL with a PUBCOMP with the same Packet
/// Identifier.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_3_2_qos2_receiver_pubcomp() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_qos2("a/b", 9, false, b"payload")).await;
    recv_and_ack(&mut client).await;

    peer.send(&pubrel(9)).await;
    peer.send_delayed(publish_qos0(SENTINEL, b""), DELAY);
    recv_until_sentinel(&mut client).await;

    let comp = loop {
        let pkt = peer.expect_packet("PUBCOMP").await;
        // Skip the PUBREC if sent
        if pkt.packet_type() != 5 {
            break pkt;
        }
    };
    assert_eq!((comp.header, comp.pkid()), (0x70, 9));
}

/// [MQTT-4.3.3-2] After the PUBCOMP, a PUBLISH with the same Packet Identifier is new.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_3_3_2_qos2_same_pkid_after_pubcomp_is_new() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_qos2("a/b", 9, false, b"first")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"first");

    peer.send(&pubrel(9)).await;
    peer.send_delayed(publish_qos0(SENTINEL, b""), DELAY);
    recv_until_sentinel(&mut client).await;

    peer.send(&publish_qos2("a/b", 9, false, b"second")).await;
    peer.send_delayed(publish_qos0(SENTINEL, b""), DELAY);
    let received = recv_until_sentinel(&mut client).await;

    assert_eq!(
        received,
        vec![Received::Publish {
            topic: "a/b".to_string(),
            payload: b"second".to_vec()
        }],
        "the PUBLISH after the PUBCOMP is a new publication"
    );

    let acks: Vec<_> = peer
        .remaining_packets(SHORT)
        .await
        .iter()
        .map(|p| (p.header, p.pkid()))
        .collect();
    assert_eq!(acks, vec![(0x50, 9), (0x70, 9), (0x50, 9)]);
}

/// [MQTT-4.5.0-2] The Client MUST acknowledge any PUBLISH it receives, even if not processed.
///
/// The PUBLISH is acknowledged by the application.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_5_0_2_client_acknowledges_ignored_publish() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_qos1("a/b", 3, false, b"payload")).await;

    // The application ignores the message, but acknowledges it.
    recv_and_ack(&mut client).await;

    let ack = peer.expect_packet("PUBACK").await;
    assert_eq!((ack.header, ack.pkid()), (0x40, 3));
}

/// [MQTT-4.6.0-2] The Client MUST send PUBACK packets in the order the PUBLISH were received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_6_0_2_puback_order() {
    let (_broker, mut client, mut peer) = default_client().await;

    for id in [3, 1, 2] {
        peer.send(&publish_qos1("a/b", id, false, b"payload")).await;
        recv_and_ack(&mut client).await;
    }

    let acks: Vec<_> = peer
        .remaining_packets(SHORT)
        .await
        .iter()
        .map(|p| (p.header, p.pkid()))
        .collect();
    assert_eq!(acks, vec![(0x40, 3), (0x40, 1), (0x40, 2)]);
}

/// [MQTT-4.6.0-2] The PUBLISH must be acknowledged before the next packet is received, so the
/// acknowledgements are sent in order.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_6_0_2_recv_before_ack_is_rejected() {
    let (_broker, mut client, mut peer) = default_client().await;

    peer.send(&publish_qos1("a/b", 3, false, b"1")).await;
    let (_, _, ack) = recv_publish(&mut client).await;

    assert!(
        client.recv().await.is_err(),
        "the PUBLISH must be acknowledged first"
    );
    peer.assert_no_packet(SHORT).await;

    // The connection is still usable
    client.ack(ack.expect("QoS 1 ack")).await.unwrap();
    assert_eq!(peer.expect_packet("PUBACK").await.pkid(), 3);

    peer.send(&publish_qos1("a/b", 4, false, b"2")).await;
    assert_eq!(recv_and_ack(&mut client).await.1, b"2");
    assert_eq!(peer.expect_packet("PUBACK").await.pkid(), 4);
}

/// [MQTT-4.6.0-2] Only the acknowledgement of the last PUBLISH received can be sent.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_6_0_2_mismatched_ack_is_rejected() {
    let (_broker, mut client, mut peer) = default_client().await;

    let res = client.ack(PublishAck::PubAck(pkid(3))).await;
    peer.assert_rejected(res, "no PUBLISH to acknowledge").await;

    peer.send(&publish_qos1("a/b", 3, false, b"payload")).await;
    let (_, _, ack) = recv_publish(&mut client).await;

    let res = client.ack(PublishAck::PubAck(pkid(4))).await;
    peer.assert_rejected(res, "wrong packet identifier").await;

    let res = client.ack(PublishAck::PubRec(pkid(3))).await;
    peer.assert_rejected(res, "PUBREC for a QoS 1 PUBLISH")
        .await;

    client.ack(ack.expect("QoS 1 ack")).await.unwrap();
    assert_eq!(peer.expect_packet("PUBACK").await.pkid(), 3);

    let res = client.ack(PublishAck::PubAck(pkid(3))).await;
    peer.assert_rejected(res, "PUBLISH already acknowledged")
        .await;
}

/// [MQTT-4.6.0-3] The Client MUST send PUBREC packets in the order the PUBLISH were received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_6_0_3_pubrec_order() {
    let (_broker, mut client, mut peer) = default_client().await;

    for id in [3, 1, 2] {
        peer.send(&publish_qos2("a/b", id, false, b"payload")).await;
        recv_and_ack(&mut client).await;
    }

    let recs: Vec<_> = peer
        .remaining_packets(SHORT)
        .await
        .iter()
        .map(|p| (p.header, p.pkid()))
        .collect();
    assert_eq!(recs, vec![(0x50, 3), (0x50, 1), (0x50, 2)]);
}

/// [MQTT-4.6.0-4] The Client MUST send PUBREL packets in the order the PUBREC were received.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_6_0_4_pubrel_order() {
    let (_broker, mut client, mut peer) = default_client().await;

    for id in [1, 2] {
        let pkid = send_publish(&client, b"payload", qos2).await;
        assert_eq!(pkid, crate::common::pkid(id));
        peer.expect_packet("PUBLISH").await;
    }

    for id in [2, 1] {
        peer.send(&pubrec(id)).await;
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
    }
    recv_ping(&mut client, &mut peer).await;

    let rels: Vec<_> = peer
        .remaining_packets(SHORT)
        .await
        .iter()
        .map(|p| (p.header, p.pkid()))
        .collect();
    assert_eq!(rels, vec![(0x62, 2), (0x62, 1)]);
}

/// [MQTT-4.7.1-1] The wildcard characters MUST NOT be used within a Topic Name.
#[rstest]
#[case::multi("#")]
#[case::single("+")]
#[case::multi_level("sport/tennis/#")]
#[case::single_level("sport/+/player1")]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_1_1_no_wildcards_in_topic_name(#[case] topic: &'static str) {
    let (_broker, client, mut peer) = default_client().await;

    let res = client.publish(PublishBuilder::new(topic, b"payload")).await;

    peer.assert_rejected(res, format!("wildcard topic name {topic} must be rejected"))
        .await;
}

/// Subscribes and unsubscribes the filter, checking it's accepted or rejected.
async fn check_filter(filter: &'static str, valid: bool) {
    let (_broker, client, mut peer) = default_client().await;

    let sub = client
        .subscribe(&[SubscribeFilter {
            topic: filter,
            qos: RequestedQos::AtMostOnce,
        }])
        .await;
    let sub_pkt = peer.next_packet(SHORT).await;

    let unsub = client.unsubscribe([filter]).await;
    let unsub_pkt = peer.next_packet(SHORT).await;

    if valid {
        assert!(sub.is_ok(), "SUBSCRIBE to {filter} must be accepted");
        assert!(unsub.is_ok(), "UNSUBSCRIBE from {filter} must be accepted");
        assert_eq!(sub_pkt.map(|p| p.header), Some(0x82));
        assert_eq!(unsub_pkt.map(|p| p.header), Some(0xA2));
    } else {
        assert!(sub.is_err(), "SUBSCRIBE to {filter} must be rejected");
        assert!(unsub.is_err(), "UNSUBSCRIBE from {filter} must be rejected");
        assert_eq!(sub_pkt, None);
        assert_eq!(unsub_pkt, None);
    }
}

/// [MQTT-4.7.1-2] The multi-level wildcard MUST be on its own or after a separator, and last.
#[rstest]
#[case::alone("#", true)]
#[case::after_separator("sport/#", true)]
#[case::root("/#", true)]
#[case::after_single("+/#", true)]
#[case::not_after_separator("sport/tennis#", false)]
#[case::not_last("sport/tennis/#/ranking", false)]
#[case::double("#/#", false)]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_1_2_multi_level_wildcard(#[case] filter: &'static str, #[case] valid: bool) {
    check_filter(filter, valid).await;
}

/// [MQTT-4.7.1-3] The single-level wildcard MUST occupy an entire level of the filter.
#[rstest]
#[case::alone("+", true)]
#[case::first_level("+/tennis/#", true)]
#[case::middle_level("sport/+/player1", true)]
#[case::last_level("sport/+", true)]
#[case::double_level("+/+", true)]
#[case::after_root("/+", true)]
#[case::double("++", false)]
#[case::suffix("sport+", false)]
#[case::prefix("+sport", false)]
#[case::inside("sport/te+nis", false)]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_1_3_single_level_wildcard(#[case] filter: &'static str, #[case] valid: bool) {
    check_filter(filter, valid).await;
}

/// [MQTT-4.7.3-1] Topic Names MUST be at least one character long.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_3_1_empty_topic_name_rejected() {
    let (_broker, client, mut peer) = default_client().await;

    let res = client.publish(PublishBuilder::new("", b"payload")).await;

    peer.assert_rejected(res, "empty topic name must be rejected")
        .await;
}

/// [MQTT-4.7.3-1] Topic Filters MUST be at least one character long.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_3_1_empty_topic_filter_rejected() {
    check_filter("", false).await;
}

/// [MQTT-4.7.3-1] A received PUBLISH with an empty Topic Name MUST close the connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_3_1_received_empty_topic_closes_connection() {
    assert_rejected_and_closed(publish_qos0("", b"payload")).await;
}

/// [MQTT-4.7.3-2] Topic Names MUST NOT include the null character.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_3_2_topic_name_null_char_rejected() {
    let (_broker, client, mut peer) = default_client().await;

    let res = client.publish(PublishBuilder::new("a\0", b"payload")).await;

    peer.assert_rejected(res, "must be rejected").await;
}

/// [MQTT-4.7.3-2] Topic Filters MUST NOT include the null character.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_3_2_topic_filter_null_char_rejected() {
    check_filter("a/\0", false).await;
}

/// [MQTT-4.7.3-3] Topic Names MUST NOT encode to more than 65535 bytes.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_3_3_topic_name_too_long_rejected() {
    let (_broker, client, mut peer) = default_client().await;

    let topic = "a".repeat(65_536);
    let res = client
        .publish(PublishBuilder::new(&topic, b"payload"))
        .await;

    peer.assert_rejected(res, "topic name over 65535 bytes must be rejected")
        .await;
}

/// [MQTT-4.7.3-3] Topic Filters MUST NOT encode to more than 65535 bytes.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_7_3_3_topic_filter_too_long_rejected() {
    let (_broker, client, mut peer) = default_client().await;

    let filter = "a".repeat(65_536);

    let sub = client
        .subscribe(&[SubscribeFilter {
            topic: &filter,
            qos: RequestedQos::AtMostOnce,
        }])
        .await;
    assert!(
        sub.is_err(),
        "SUBSCRIBE filter over 65535 bytes must be rejected"
    );

    let unsub = client.unsubscribe([filter.as_str()]).await;
    peer.assert_rejected(
        unsub,
        "UNSUBSCRIBE filter over 65535 bytes must be rejected",
    )
    .await;
}

/// [MQTT-4.8.0-1] On a protocol violation the Client MUST close the Network Connection.
#[rstest]
#[case::reserved_0(vec![0x00, 0x00])]
#[case::connect(packet(0x10, b"\x00\x04MQTT\x04\x02\x00\x3C\x00\x00"))]
#[case::subscribe(packet(0x82, b"\x00\x01\x00\x01a\x00"))]
#[case::unsubscribe(packet(0xA2, b"\x00\x01\x00\x01a"))]
#[case::pingreq(vec![0xC0, 0x00])]
#[case::disconnect(vec![0xE0, 0x00])]
#[case::reserved_15(vec![0xF0, 0x00])]
#[case::second_connack(connack(false, 0))]
#[case::remaining_length_5_bytes(vec![0x30, 0xFF, 0xFF, 0xFF, 0xFF, 0x01])]
#[case::truncated_puback(vec![0x40, 0x00])]
#[case::long_puback(vec![0x40, 0x03, 0x00, 0x01, 0x00])]
#[case::connack_reserved_ack_flags(vec![0x20, 0x02, 0x02, 0x00])]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_8_0_1_protocol_violation_closes_connection(#[case] bytes: Vec<u8>) {
    assert_rejected_and_closed(bytes).await;
}

/// [MQTT-4.8.0-2] On a Transient Error the Client MUST close the Network Connection.
///
/// The packet is bigger than the default limit, and only a PUBLISH can be skipped.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_4_8_0_2_transient_error_closes_connection() {
    assert_rejected_and_closed(suback(1, &vec![0x00; 256 * 1024])).await;
}

/// Packets that arrive in the same TCP segment MUST all be received, in order.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn receives_packets_sent_in_a_single_write() {
    let (_broker, mut client, mut peer) = default_client().await;

    let mut bytes = Vec::new();
    // Shorter than the bytes read for the fixed header of the next packet
    bytes.extend(pingresp());
    bytes.extend(pingresp());
    bytes.extend(publish_qos0("a/b", b"first"));
    bytes.extend(pingresp());
    bytes.extend(publish_qos0("a/b", b"second"));
    bytes.extend(publish_qos0(SENTINEL, b""));
    peer.send(&bytes).await;

    let payloads: Vec<_> = recv_until_sentinel(&mut client)
        .await
        .into_iter()
        .filter_map(|received| match received {
            Received::Publish { payload, .. } => Some(payload),
            Received::Other(_) => None,
        })
        .collect();

    assert_eq!(payloads, [b"first".to_vec(), b"second".to_vec()]);
}

/// A packet MUST be received even if its bytes arrive in many TCP segments.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn receives_packet_split_across_writes() {
    let (_broker, mut client, peer) = default_client().await;

    let payload: Vec<u8> = (0..=255).collect();
    let bytes = publish_qos0("a/b", &payload);

    // In the fixed header, in the topic, and in the payload
    let mut start = 0;
    let chunks = [1, 2, 6, 100, bytes.len()]
        .into_iter()
        .map(|end| {
            let chunk = bytes[start..end].to_vec();
            start = end;
            chunk
        })
        .collect();
    let sender = peer.send_chunks(chunks, DELAY);

    assert_eq!(
        recv_publish(&mut client).await,
        ("a/b".to_string(), payload, None)
    );

    sender.await.expect("broker thread");
}
