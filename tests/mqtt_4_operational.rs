//! Section 4: Operational behavior.

#[macro_use]
mod common;

use std::time::Duration;

use mcutt::sync::{Receiver, Sender};
use mcutt::v3::packets::packet::Packet;
use mcutt::v3::packets::publish::builder::{PublishBuilder, PublishQos};
use mcutt::v3::packets::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt::v3::packets::subscribe::topic::RequestedQos;
use mcutt::v3::packets::unsubscribe::builder::UnsubscribeBuilder;
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

const DELAY: Duration = Duration::from_millis(200);

fn qos1(id: u16) -> PublishQos {
    PublishQos::AtLeastOnce {
        dup: false,
        pkid: pkid(id),
    }
}

fn qos2(id: u16) -> PublishQos {
    PublishQos::ExactlyOnce {
        dup: false,
        pkid: pkid(id),
    }
}

fn recv_publish(client: &mut Client) -> (String, Vec<u8>) {
    let pkt = client.recv().expect("recv PUBLISH");

    let Packet::Publish(p) = pkt else {
        panic!("expected PUBLISH, got {pkt}");
    };

    (p.topic().to_string(), p.payload().to_vec())
}

unsupported! {
    "unsupported: the client has no session state",
    /// [MQTT-4.1.0-1] The Client MUST store Session state for the entire Session.
    fn mqtt_4_1_0_1_client_stores_session_state;
    /// [MQTT-4.1.0-2] A Session MUST last at least as long as the Network Connection.
    fn mqtt_4_1_0_2_session_lasts_for_connection;
}

unsupported! {
    "unsupported: the client has no re-send mechanism",
    /// [MQTT-4.4.0-1] On reconnect with CleanSession 0, unacknowledged PUBLISH and PUBREL MUST be
    /// re-sent with their original Packet Identifiers.
    fn mqtt_4_4_0_1_resend_on_reconnect;
    /// [MQTT-4.6.0-1] Re-sent PUBLISH packets MUST be in the original order.
    fn mqtt_4_6_0_1_resend_in_order;
}

server_side! {
    /// [MQTT-4.5.0-1] The Server MUST add the message to the Session state of the subscribers.
    fn mqtt_4_5_0_1_server_adds_to_session;
    /// [MQTT-4.6.0-5] The Server MUST treat each Topic as an Ordered Topic by default.
    fn mqtt_4_6_0_5_server_ordered_topic;
    /// [MQTT-4.6.0-6] The Server MUST deliver messages of an Ordered Topic in order.
    fn mqtt_4_6_0_6_server_ordered_delivery;
    /// [MQTT-4.7.2-1] The Server MUST NOT match wildcards with Topic Names starting with $.
    fn mqtt_4_7_2_1_server_dollar_topics;
    /// [MQTT-4.7.3-4] The Server MUST NOT normalize Topic Names or Filters when matching.
    fn mqtt_4_7_3_4_server_no_normalization;
}

/// [MQTT-4.3.1-1] QoS 0 sender MUST send a PUBLISH with QoS=0, DUP=0.
#[test]
fn mqtt_4_3_1_1_qos0_sender() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"payload"))
            .unwrap();

        let p = peer.expect_packet("PUBLISH").publish();
        assert_eq!((p.qos, p.dup, p.pkid), (0, false, None));
    });
}

/// [MQTT-4.3.2-1] QoS 1 sender MUST send QoS=1, DUP=0 with an unused Packet Identifier.
#[test]
fn mqtt_4_3_2_1_qos1_sender_flags() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"payload").qos(qos1(5)))
            .unwrap();

        let p = peer.expect_packet("PUBLISH").publish();
        assert_eq!((p.qos, p.dup, p.pkid), (1, false, Some(5)));
    });
}

/// [MQTT-4.3.2-1] QoS 1 sender MUST treat the PUBLISH as unacknowledged until the PUBACK.
#[test]
fn mqtt_4_3_2_1_qos1_unacknowledged_until_puback() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"1").qos(qos1(5)))
            .unwrap();
        peer.expect_packet("PUBLISH");

        // The pkid is in use until the PUBACK
        assert!(
            client
                .publish(&PublishBuilder::new("a/b", b"2").qos(qos1(5)))
                .is_err(),
            "the Packet Identifier is still unacknowledged"
        );
        peer.assert_no_packet(SHORT);

        peer.send(&puback(5));
        assert!(matches!(client.recv().unwrap(), Packet::PubAck(_)));

        client
            .publish(&PublishBuilder::new("a/b", b"3").qos(qos1(5)))
            .expect("the Packet Identifier is free after the PUBACK");
        peer.expect_packet("PUBLISH");
    });
}

/// [MQTT-4.3.2-2] QoS 1 receiver MUST respond with a PUBACK with the Packet Identifier.
#[test]
fn mqtt_4_3_2_2_qos1_receiver_puback() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos1("a/b", 9, false, b"payload"));
        recv_publish(&mut client);

        let ack = peer.expect_packet("PUBACK");
        assert_eq!((ack.header, ack.pkid()), (0x40, 9));
    });
}

/// [MQTT-4.3.2-2] After the PUBACK, a PUBLISH with the same Packet Identifier is a new
/// publication, irrespective of the DUP flag.
#[test]
fn mqtt_4_3_2_2_qos1_same_pkid_after_puback_is_new() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos1("a/b", 9, false, b"first"));
        assert_eq!(recv_publish(&mut client).1, b"first");
        let ack = peer.expect_packet("first PUBACK");
        assert_eq!((ack.header, ack.pkid()), (0x40, 9));

        peer.send(&publish_qos1("a/b", 9, true, b"second"));
        assert_eq!(recv_publish(&mut client).1, b"second");
        let ack = peer.expect_packet("second PUBACK");
        assert_eq!((ack.header, ack.pkid()), (0x40, 9));
    });
}

/// [MQTT-4.3.3-1] QoS 2 sender MUST send QoS=2, DUP=0, and a PUBREL with the same Packet
/// Identifier when the PUBREC is received.
#[test]
fn mqtt_4_3_3_1_qos2_sender() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"payload").qos(qos2(5)))
            .unwrap();

        let p = peer.expect_packet("PUBLISH").publish();
        assert_eq!((p.qos, p.dup, p.pkid), (2, false, Some(5)));

        peer.send(&pubrec(5));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));

        let rel = peer.expect_packet("PUBREL");
        assert_eq!((rel.header, rel.pkid()), (0x62, 5));

        peer.send(&pubcomp(5));
        assert!(matches!(client.recv().unwrap(), Packet::PubComp(_)));

        // The PUBLISH MUST NOT be re-sent after the PUBREL.
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-4.3.3-1] QoS 2 sender MUST treat the PUBLISH as unacknowledged until the PUBREC.
#[test]
fn mqtt_4_3_3_1_qos2_unacknowledged_until_pubrec() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"1").qos(qos2(5)))
            .unwrap();
        peer.expect_packet("PUBLISH");

        assert!(
            client
                .publish(&PublishBuilder::new("a/b", b"2").qos(qos2(5)))
                .is_err(),
            "the Packet Identifier is still unacknowledged"
        );
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-4.3.3-2] QoS 2 receiver MUST respond with a PUBREC with the Packet Identifier.
#[test]
fn mqtt_4_3_3_2_qos2_receiver_pubrec() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos2("a/b", 9, false, b"payload"));
        recv_publish(&mut client);

        let rec = peer.expect_packet("PUBREC");
        assert_eq!((rec.header, rec.pkid()), (0x50, 9));
    });
}

/// [MQTT-4.3.3-2] Until the PUBREL, a duplicate PUBLISH MUST be acknowledged with a PUBREC and
/// MUST NOT be delivered again.
#[test]
fn mqtt_4_3_3_2_qos2_duplicate_not_redelivered() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos2("a/b", 9, false, b"payload"));
        assert_eq!(recv_publish(&mut client).1, b"payload");

        peer.send(&publish_qos2("a/b", 9, true, b"payload"));
        peer.send_delayed(publish_qos0(SENTINEL, b""), DELAY);

        let received = recv_until_sentinel(&mut client);
        assert!(
            !received
                .iter()
                .any(|r| matches!(r, Received::Publish { .. })),
            "duplicate QoS 2 PUBLISH delivered again: {received:?}"
        );

        // Both the original and the duplicate are acknowledged.
        for i in 0..2 {
            let rec = peer.expect_packet("PUBREC");
            assert_eq!((rec.header, rec.pkid()), (0x50, 9), "PUBREC {i}");
        }
    });
}

/// [MQTT-4.3.3-2] QoS 2 receiver MUST respond to a PUBREL with a PUBCOMP with the same Packet
/// Identifier.
#[test]
fn mqtt_4_3_3_2_qos2_receiver_pubcomp() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos2("a/b", 9, false, b"payload"));
        recv_publish(&mut client);

        peer.send(&pubrel(9));
        peer.send_delayed(publish_qos0(SENTINEL, b""), DELAY);
        recv_until_sentinel(&mut client);

        let comp = loop {
            let pkt = peer.expect_packet("PUBCOMP");
            // Skip the PUBREC if sent
            if pkt.packet_type() != 5 {
                break pkt;
            }
        };
        assert_eq!((comp.header, comp.pkid()), (0x70, 9));
    });
}

/// [MQTT-4.3.3-2] After the PUBCOMP, a PUBLISH with the same Packet Identifier is new.
#[test]
fn mqtt_4_3_3_2_qos2_same_pkid_after_pubcomp_is_new() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos2("a/b", 9, false, b"first"));
        assert_eq!(recv_publish(&mut client).1, b"first");

        peer.send(&pubrel(9));
        peer.send_delayed(publish_qos0(SENTINEL, b""), DELAY);
        recv_until_sentinel(&mut client);

        peer.send(&publish_qos2("a/b", 9, false, b"second"));
        peer.send_delayed(publish_qos0(SENTINEL, b""), DELAY);
        let received = recv_until_sentinel(&mut client);

        assert_eq!(
            received,
            vec![Received::Publish {
                topic: "a/b".to_string(),
                payload: b"second".to_vec()
            }],
            "the PUBLISH after the PUBCOMP is a new publication"
        );

        let acks: Vec<_> = std::iter::from_fn(|| peer.next_packet(SHORT))
            .map(|p| (p.header, p.pkid()))
            .collect();
        assert_eq!(acks, vec![(0x50, 9), (0x70, 9), (0x50, 9)]);
    });
}

/// [MQTT-4.5.0-2] The Client MUST acknowledge any PUBLISH it receives, even if not processed.
#[test]
fn mqtt_4_5_0_2_client_acknowledges_ignored_publish() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos1("a/b", 3, false, b"payload"));
        // The application ignores the message.
        let _ = client.recv().unwrap();

        let ack = peer.expect_packet("PUBACK");
        assert_eq!((ack.header, ack.pkid()), (0x40, 3));
    });
}

/// [MQTT-4.6.0-2] The Client MUST send PUBACK packets in the order the PUBLISH were received.
#[test]
fn mqtt_4_6_0_2_puback_order() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        for id in [3, 1, 2] {
            peer.send(&publish_qos1("a/b", id, false, b"payload"));
            recv_publish(&mut client);
        }

        let acks: Vec<_> = std::iter::from_fn(|| peer.next_packet(SHORT))
            .map(|p| (p.header, p.pkid()))
            .collect();
        assert_eq!(acks, vec![(0x40, 3), (0x40, 1), (0x40, 2)]);
    });
}

/// [MQTT-4.6.0-3] The Client MUST send PUBREC packets in the order the PUBLISH were received.
#[test]
fn mqtt_4_6_0_3_pubrec_order() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        for id in [3, 1, 2] {
            peer.send(&publish_qos2("a/b", id, false, b"payload"));
            recv_publish(&mut client);
        }

        let recs: Vec<_> = std::iter::from_fn(|| peer.next_packet(SHORT))
            .map(|p| (p.header, p.pkid()))
            .collect();
        assert_eq!(recs, vec![(0x50, 3), (0x50, 1), (0x50, 2)]);
    });
}

/// [MQTT-4.6.0-4] The Client MUST send PUBREL packets in the order the PUBREC were received.
#[test]
fn mqtt_4_6_0_4_pubrel_order() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        for id in [1, 2] {
            client
                .publish(&PublishBuilder::new("a/b", b"payload").qos(qos2(id)))
                .unwrap();
            peer.expect_packet("PUBLISH");
        }

        for id in [2, 1] {
            peer.send(&pubrec(id));
            assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));
        }

        let rels: Vec<_> = std::iter::from_fn(|| peer.next_packet(SHORT))
            .map(|p| (p.header, p.pkid()))
            .collect();
        assert_eq!(rels, vec![(0x62, 2), (0x62, 1)]);
    });
}

/// [MQTT-4.7.1-1] The wildcard characters MUST NOT be used within a Topic Name.
#[rstest]
#[case::multi("#")]
#[case::single("+")]
#[case::multi_level("sport/tennis/#")]
#[case::single_level("sport/+/player1")]
fn mqtt_4_7_1_1_no_wildcards_in_topic_name(#[case] topic: &'static str) {
    timed(move || {
        let (_broker, client, mut peer) = default_client();

        let res = client.publish(&PublishBuilder::new(topic, b"payload"));

        assert!(res.is_err(), "wildcard topic name {topic} must be rejected");
        peer.assert_no_packet(SHORT);
    });
}

/// Subscribes and unsubscribes the filter, checking it's accepted or rejected.
fn check_filter(filter: &'static str, valid: bool) {
    timed(move || {
        let (_broker, client, mut peer) = default_client();

        let sub = client.subscribe(&SubscribeBuilder::with_topic(
            pkid(1),
            &SubscribeFilter {
                topic: filter,
                qos: RequestedQos::AtMostOnce,
            },
        ));
        let sub_pkt = peer.next_packet(SHORT);

        let unsub = client.unsubscribe(&UnsubscribeBuilder::with_topic(pkid(2), filter));
        let unsub_pkt = peer.next_packet(SHORT);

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
    });
}

/// [MQTT-4.7.1-2] The multi-level wildcard MUST be on its own or after a separator, and last.
#[rstest]
#[case::alone("#", true)]
#[case::after_separator("sport/#", true)]
#[case::root("/#", true)]
#[case::not_after_separator("sport/tennis#", false)]
#[case::not_last("sport/tennis/#/ranking", false)]
#[case::double("#/#", false)]
fn mqtt_4_7_1_2_multi_level_wildcard(#[case] filter: &'static str, #[case] valid: bool) {
    check_filter(filter, valid);
}

/// [MQTT-4.7.1-3] The single-level wildcard MUST occupy an entire level of the filter.
#[rstest]
#[case::alone("+", true)]
#[case::first_level("+/tennis/#", true)]
#[case::middle_level("sport/+/player1", true)]
#[case::last_level("sport/+", true)]
#[case::suffix("sport+", false)]
#[case::prefix("+sport", false)]
#[case::inside("sport/te+nis", false)]
fn mqtt_4_7_1_3_single_level_wildcard(#[case] filter: &'static str, #[case] valid: bool) {
    check_filter(filter, valid);
}

/// [MQTT-4.7.3-1] Topic Names MUST be at least one character long.
#[test]
fn mqtt_4_7_3_1_empty_topic_name_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let res = client.publish(&PublishBuilder::new("", b"payload"));

        assert!(res.is_err(), "empty topic name must be rejected");
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-4.7.3-1] Topic Filters MUST be at least one character long.
#[test]
fn mqtt_4_7_3_1_empty_topic_filter_rejected() {
    check_filter("", false);
}

/// [MQTT-4.7.3-1] A received PUBLISH with an empty Topic Name MUST close the connection.
#[test]
fn mqtt_4_7_3_1_received_empty_topic_closes_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos0("", b"payload"));

        assert!(client.recv().is_err(), "empty topic must be rejected");
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-4.7.3-2] Topic Names MUST NOT include the null character.
#[test]
fn mqtt_4_7_3_2_topic_name_null_char_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let res = client.publish(&PublishBuilder::new("a\0", b"payload"));

        assert!(res.is_err());
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-4.7.3-2] Topic Filters MUST NOT include the null character.
#[test]
fn mqtt_4_7_3_2_topic_filter_null_char_rejected() {
    check_filter("a/\0", false);
}

/// [MQTT-4.7.3-3] Topic Names MUST NOT encode to more than 65535 bytes.
#[test]
fn mqtt_4_7_3_3_topic_name_too_long_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let topic = "a".repeat(65_536);
        let res = client.publish(&PublishBuilder::new(&topic, b"payload"));

        assert!(res.is_err(), "topic name over 65535 bytes must be rejected");
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-4.7.3-3] Topic Filters MUST NOT encode to more than 65535 bytes.
#[test]
fn mqtt_4_7_3_3_topic_filter_too_long_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let filter = "a".repeat(65_536);

        let sub = client.subscribe(&SubscribeBuilder::with_topic(
            pkid(1),
            &SubscribeFilter {
                topic: &filter,
                qos: RequestedQos::AtMostOnce,
            },
        ));
        assert!(
            sub.is_err(),
            "SUBSCRIBE filter over 65535 bytes must be rejected"
        );

        let unsub = client.unsubscribe(&UnsubscribeBuilder::with_topic(pkid(2), &filter));
        assert!(
            unsub.is_err(),
            "UNSUBSCRIBE filter over 65535 bytes must be rejected"
        );

        peer.assert_no_packet(SHORT);
    });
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
fn mqtt_4_8_0_1_protocol_violation_closes_connection(#[case] bytes: Vec<u8>) {
    timed(move || {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&bytes);

        assert!(
            client.recv().is_err(),
            "protocol violation must be rejected: {bytes:02x?}"
        );
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-4.8.0-2] On a Transient Error the Client MUST close the Network Connection.
///
/// The packet is bigger than the client read buffer, so it can't be processed.
#[test]
fn mqtt_4_8_0_2_transient_error_closes_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos0("a/b", &vec![0x42; 16 * 1024]));

        assert!(client.recv().is_err(), "the packet can't be processed");
        peer.assert_closed();

        drop(client);
    });
}
