//! Section 2: MQTT Control Packet format.

mod common;

use std::num::NonZero;
use std::time::Duration;

use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::connect::builder::ConnectBuilder;
use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::mcutt_packets::v3::unsubscribe::builder::UnsubscribeBuilder;
use mcutt_tokio::{Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

const FILTER: SubscribeFilter<'static> = SubscribeFilter {
    topic: "a/b",
    qos: RequestedQos::AtLeastOnce,
};

/// [MQTT-2.2.2-1] Reserved flags of the CONNECT fixed header MUST be set as in Table 2.2.
#[test]
fn mqtt_2_2_2_1_connect_reserved_flags() {
    timed(|| async {
        let builder = ConnectBuilder::create("mcutt-test")
            .unwrap()
            .clean_session();
        let (_broker, _client, _peer, connect) = connected(builder).await;

        assert_eq!(connect.header, 0x10);
    });
}

/// [MQTT-2.2.2-1] Reserved flags of the client packets MUST be set as in Table 2.2.
#[rstest]
#[case::subscribe("SUBSCRIBE", 0x82)]
#[case::unsubscribe("UNSUBSCRIBE", 0xA2)]
#[case::disconnect("DISCONNECT", 0xE0)]
fn mqtt_2_2_2_1_client_packet_reserved_flags(#[case] name: &'static str, #[case] exp: u8) {
    timed(move || async move {
        let (_broker, client, mut peer) = default_client().await;

        match name {
            "SUBSCRIBE" => {
                client
                    .subscribe(SubscribeBuilder::with_topic(&FILTER))
                    .await
                    .unwrap();
            }
            "UNSUBSCRIBE" => {
                client
                    .unsubscribe(UnsubscribeBuilder::with_topic("a/b"))
                    .await
                    .unwrap();
            }
            "DISCONNECT" => client.disconnect().await.unwrap(),
            _ => unreachable!(),
        }

        let pkt = peer.expect_packet(name);

        assert_eq!(pkt.header, exp, "{name} fixed header");
        if name == "DISCONNECT" {
            assert!(pkt.body.is_empty(), "DISCONNECT has no body");
        }
    });
}

/// [MQTT-2.2.2-1] Reserved flags of the PINGREQ fixed header MUST be set as in Table 2.2.
#[test]
fn mqtt_2_2_2_1_pingreq_reserved_flags() {
    timed(|| async {
        let builder = ConnectBuilder::create("mcutt-test")
            .unwrap()
            .clean_session()
            .keepalive(KeepAlive::from(1));
        let (_broker, mut client, mut peer, _) = connected(builder).await;

        // The client sends the PINGREQ only while it's polling the connection.
        tokio::spawn(async move { while client.recv().await.is_ok() {} });

        let pkt = peer
            .next_packet_raw(Duration::from_secs(3))
            .expect("expected PINGREQ from the client");

        assert_eq!(pkt.header, 0xC0);
        assert!(pkt.body.is_empty());

        peer.shutdown();
    });
}

/// [MQTT-2.2.2-1] Reserved flags of the publish acknowledgements MUST be set as in Table 2.2.
#[rstest]
#[case::puback(1, 0x40)]
#[case::pubrec(2, 0x50)]
fn mqtt_2_2_2_1_publish_ack_reserved_flags(#[case] qos: u8, #[case] exp: u8) {
    timed(move || async move {
        let (_broker, mut client, mut peer) = default_client().await;

        peer.send(&publish_raw(qos << 1, b"a/b", Some(5), b"payload"));
        recv_and_ack(&mut client).await;

        let pkt = peer.expect_packet("PUBLISH acknowledgement");
        assert_eq!(pkt.header, exp);
        assert_eq!(pkt.body.len(), 2, "only the packet identifier");
    });
}

/// [MQTT-2.2.2-1] Reserved flags of the PUBREL fixed header MUST be set as in Table 2.2.
#[test]
fn mqtt_2_2_2_1_pubrel_reserved_flags() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        let pkid = client
            .publish(PublishBuilder::new("a/b", b"payload").qos(QOS2))
            .await
            .unwrap()
            .expect("pkid")
            .get();
        peer.expect_packet("PUBLISH");

        peer.send(&pubrec(pkid));
        client.recv().await.expect("PUBREC");

        let pkt = peer.expect_packet("PUBREL");
        assert_eq!(pkt.header, 0x62);
        assert_eq!(pkt.body.len(), 2, "only the packet identifier");
    });
}

/// [MQTT-2.2.2-1] Reserved flags of the PUBCOMP fixed header MUST be set as in Table 2.2.
#[test]
fn mqtt_2_2_2_1_pubcomp_reserved_flags() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        peer.send(&publish_qos2("a/b", 5, false, b"payload"));
        recv_and_ack(&mut client).await;
        assert_eq!(peer.expect_packet("PUBREC").header, 0x50);

        peer.send(&pubrel(5));
        peer.send_delayed(publish_qos0(SENTINEL, b""), Duration::from_millis(50));
        recv_until_sentinel(&mut client).await;

        let pkt = peer.expect_packet("PUBCOMP");
        assert_eq!(pkt.header, 0x70);
        assert_eq!(pkt.body.len(), 2, "only the packet identifier");
    });
}

/// [MQTT-2.2.2-2] If invalid flags are received, the receiver MUST close the Network Connection.
#[rstest]
#[case::connack(vec![0x21, 0x02, 0x00, 0x00])]
#[case::puback(ack_raw(0x41, 1))]
#[case::pubrec(ack_raw(0x58, 1))]
#[case::pubrel_zero(ack_raw(0x60, 1))]
#[case::pubrel_bit3(ack_raw(0x6A, 1))]
#[case::pubcomp(ack_raw(0x72, 1))]
#[case::suback(suback_raw(0x92, 1, &[0x00]))]
#[case::unsuback(ack_raw(0xB4, 1))]
#[case::pingresp(vec![0xD1, 0x00])]
fn mqtt_2_2_2_2_invalid_flags_close_connection(#[case] bytes: Vec<u8>) {
    assert_rejected_and_closed(bytes);
}

/// [MQTT-2.3.1-1] SUBSCRIBE, UNSUBSCRIBE and PUBLISH (QoS > 0) MUST contain a non-zero Packet Identifier.
#[test]
fn mqtt_2_3_1_1_client_packets_have_non_zero_pkid() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let mut pkids = Vec::new();

        client
            .subscribe(SubscribeBuilder::with_topic(&FILTER))
            .await
            .unwrap();
        pkids.push(peer.expect_packet("SUBSCRIBE").pkid());

        client
            .unsubscribe(UnsubscribeBuilder::with_topic("a/b"))
            .await
            .unwrap();
        pkids.push(peer.expect_packet("UNSUBSCRIBE").pkid());

        client
            .publish(PublishBuilder::new("a/b", b"1").qos(QOS1))
            .await
            .unwrap();
        pkids.push(peer.expect_packet("PUBLISH").pkid());

        client
            .publish(PublishBuilder::new("a/b", b"2").qos(QOS2))
            .await
            .unwrap();
        pkids.push(peer.expect_packet("PUBLISH").pkid());

        assert!(!pkids.contains(&0), "zero packet identifier: {pkids:?}");
    });
}

/// [MQTT-2.3.1-1] A received QoS 2 PUBLISH with Packet Identifier 0 is malformed.
#[test]
fn mqtt_2_3_1_1_received_qos2_zero_pkid_closes_connection() {
    assert_rejected_and_closed(publish_qos2("a/b", 0, false, b"payload"));
}

/// [MQTT-2.3.1-1] A received PUBLISH with QoS > 0 and Packet Identifier 0 is malformed.
#[test]
fn mqtt_2_3_1_1_received_zero_pkid_closes_connection() {
    assert_rejected_and_closed(publish_qos1("a/b", 0, false, b"payload"));
}

/// [MQTT-2.3.1-2] A new SUBSCRIBE MUST use a currently unused Packet Identifier.
#[test]
fn mqtt_2_3_1_2_subscribe_uses_unused_pkid() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let first = client
            .subscribe(SubscribeBuilder::with_topic(&FILTER))
            .await
            .unwrap();
        assert_eq!(peer.expect_packet("SUBSCRIBE").pkid(), first.get());

        // No SUBACK received, the identifier is still in use.
        let second = client
            .subscribe(SubscribeBuilder::with_topic(&FILTER))
            .await
            .unwrap();
        assert_ne!(first, second, "pkid {first} is still in use");
        assert_eq!(peer.expect_packet("SUBSCRIBE").pkid(), second.get());
    });
}

/// [MQTT-2.3.1-2] A new QoS 1 PUBLISH MUST use a currently unused Packet Identifier.
#[test]
fn mqtt_2_3_1_2_publish_uses_unused_pkid() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let publish = PublishBuilder::new("a/b", b"payload").qos(QOS1);

        let first = client.publish(publish).await.unwrap().expect("pkid");
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), first.get());

        // No PUBACK received, the identifier is still in use.
        let second = client.publish(publish).await.unwrap().expect("pkid");
        assert_ne!(first, second, "pkid {first} is still in use");
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), second.get());
    });
}

/// [MQTT-2.3.1-3] The Packet Identifier becomes available for reuse after the acknowledgement.
///
/// The spec only allows the reuse. The test also pins mcutt's allocation of the lowest free
/// identifier, which is the only black-box way to see that the identifier was released.
#[rstest]
#[case::qos1_puback("QOS1")]
#[case::qos2_pubcomp("QOS2")]
#[case::subscribe_suback("SUBSCRIBE")]
#[case::unsubscribe_unsuback("UNSUBSCRIBE")]
fn mqtt_2_3_1_3_pkid_reusable_after_ack(#[case] kind: &'static str) {
    timed(move || async move {
        let (_broker, mut client, mut peer) = default_client().await;

        let send = async |client: &Client| {
            let pkid = match kind {
                "QOS1" => client
                    .publish(PublishBuilder::new("a/b", b"1").qos(QOS1))
                    .await
                    .map(|p| p.expect("QoS 1 has a pkid")),
                "QOS2" => client
                    .publish(PublishBuilder::new("a/b", b"1").qos(QOS2))
                    .await
                    .map(|p| p.expect("QoS 2 has a pkid")),
                "SUBSCRIBE" => {
                    client
                        .subscribe(SubscribeBuilder::with_topic(&FILTER))
                        .await
                }
                "UNSUBSCRIBE" => {
                    client
                        .unsubscribe(UnsubscribeBuilder::with_topic("a/b"))
                        .await
                }
                _ => unreachable!(),
            };

            pkid.map(NonZero::get)
        };

        let pkid = send(&client).await.expect("first send");
        let first = peer.expect_packet(kind);
        assert_eq!(first.pkid(), pkid);

        match kind {
            "QOS1" => {
                peer.send(&puback(pkid));
                client.recv().await.expect("PUBACK");
            }
            "QOS2" => {
                peer.send(&pubrec(pkid));
                client.recv().await.expect("PUBREC");
                let rel = peer.expect_packet("PUBREL");
                assert_eq!(rel.header, 0x62);
                peer.send(&pubcomp(pkid));
                client.recv().await.expect("PUBCOMP");
            }
            "SUBSCRIBE" => {
                peer.send(&suback(pkid, &[0x01]));
                client.recv().await.expect("SUBACK");
            }
            "UNSUBSCRIBE" => {
                peer.send(&unsuback(pkid));
                client.recv().await.expect("UNSUBACK");
            }
            _ => unreachable!(),
        }

        let second = send(&client).await.expect("second send");
        assert_eq!(second, pkid, "the pkid is reused after the acknowledgement");
        assert_eq!(peer.expect_packet(kind).pkid(), pkid);
    });
}

/// [MQTT-2.3.1-5] A PUBLISH Packet MUST NOT contain a Packet Identifier if its QoS is 0.
#[test]
fn mqtt_2_3_1_5_qos0_publish_has_no_pkid() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        client
            .publish(PublishBuilder::new("a/b", b"payload"))
            .await
            .unwrap();

        let pkt = peer.expect_packet("PUBLISH");
        assert_eq!(pkt.flags() & 0b0110, 0, "QoS 0");
        // topic length + topic + payload
        assert_eq!(pkt.body.len(), 2 + 3 + 7);
        assert_eq!(pkt.publish().payload, b"payload");
    });
}

/// [MQTT-2.3.1-5] Changing the builder QoS back to 0 MUST remove the Packet Identifier.
#[test]
fn mqtt_2_3_1_5_qos_reset_to_0_has_no_pkid() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let publish = PublishBuilder::new("a/b", b"payload")
            .qos(QOS1)
            .qos(PublishQos::AtMostOnce);

        client.publish(publish).await.unwrap();

        let pkt = peer.expect_packet("PUBLISH");
        assert_eq!(pkt.flags() & 0b0110, 0, "QoS 0");
        assert_eq!(pkt.body.len(), 2 + 3 + 7, "no packet identifier");
    });
}

/// [MQTT-2.3.1-6] A PUBACK MUST contain the Packet Identifier of the QoS 1 PUBLISH.
#[test]
fn mqtt_2_3_1_6_puback_has_publish_pkid() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        peer.send(&publish_qos1("a/b", 0x1234, false, b"payload"));
        // The application acknowledges the PUBLISH
        recv_and_ack(&mut client).await;

        let ack = peer.expect_packet("PUBACK");
        assert_eq!(ack.header, 0x40);
        assert_eq!(ack.pkid(), 0x1234);
    });
}

/// [MQTT-2.3.1-6] A PUBREC MUST contain the Packet Identifier of the QoS 2 PUBLISH.
#[test]
fn mqtt_2_3_1_6_pubrec_has_publish_pkid() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        peer.send(&publish_qos2("a/b", 0x1234, false, b"payload"));
        // The application acknowledges the PUBLISH
        recv_and_ack(&mut client).await;

        let rec = peer.expect_packet("PUBREC");
        assert_eq!(rec.header, 0x50);
        assert_eq!(rec.pkid(), 0x1234);
    });
}

/// [MQTT-2.3.1-6] A PUBREL MUST contain the Packet Identifier of the QoS 2 PUBLISH sent.
#[test]
fn mqtt_2_3_1_6_pubrel_has_publish_pkid() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        let pkid = client
            .publish(PublishBuilder::new("a/b", b"payload").qos(QOS2))
            .await
            .unwrap()
            .expect("pkid")
            .get();
        peer.expect_packet("PUBLISH");

        peer.send(&pubrec(pkid));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));

        let rel = peer.expect_packet("PUBREL");
        assert_eq!(rel.header, 0x62);
        assert_eq!(rel.pkid(), pkid);
    });
}
