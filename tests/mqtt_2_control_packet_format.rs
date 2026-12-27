//! Section 2: MQTT Control Packet format.

#[macro_use]
mod common;

use std::time::Duration;

use mcutt::sync::{Receiver, Sender};
use mcutt::v3::packets::connect::builder::ConnectBuilder;
use mcutt::v3::packets::packet::Packet;
use mcutt::v3::packets::publish::builder::{PublishBuilder, PublishQos};
use mcutt::v3::packets::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt::v3::packets::subscribe::topic::RequestedQos;
use mcutt::v3::packets::unsubscribe::builder::UnsubscribeBuilder;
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
    timed(|| {
        let builder = ConnectBuilder::create("mcutt-test")
            .unwrap()
            .clean_session();
        let (_broker, _client, _peer, connect) = connected(builder);

        assert_eq!(connect.header, 0x10);
    });
}

/// [MQTT-2.2.2-1] Reserved flags of the client packets MUST be set as in Table 2.2.
#[rstest]
#[case::subscribe("SUBSCRIBE", 0x82)]
#[case::unsubscribe("UNSUBSCRIBE", 0xA2)]
#[case::disconnect("DISCONNECT", 0xE0)]
fn mqtt_2_2_2_1_client_packet_reserved_flags(#[case] name: &'static str, #[case] exp: u8) {
    timed(move || {
        let (_broker, client, mut peer) = default_client();

        match name {
            "SUBSCRIBE" => client
                .subscribe(&SubscribeBuilder::with_topic(pkid(1), &FILTER))
                .unwrap(),
            "UNSUBSCRIBE" => client
                .unsubscribe(&UnsubscribeBuilder::with_topic(pkid(1), "a/b"))
                .unwrap(),
            "DISCONNECT" => client.disconnect().unwrap(),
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
    timed(|| {
        let builder = ConnectBuilder::create("mcutt-test")
            .unwrap()
            .clean_session();
        let (_broker, mut client, mut peer, _) =
            connected_with_timeout(builder, Duration::from_secs(1));

        // The client sends the PINGREQ only while it's polling the connection.
        std::thread::spawn(move || while client.recv().is_ok() {});

        let pkt = peer
            .next_packet_raw(Duration::from_secs(3))
            .expect("expected PINGREQ from the client");

        assert_eq!(pkt.header, 0xC0);
        assert!(pkt.body.is_empty());

        peer.shutdown();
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
    timed(move || {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&bytes);

        assert!(
            client.recv().is_err(),
            "packet with invalid flags must be rejected: {bytes:02x?}"
        );
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-2.3.1-1] SUBSCRIBE, UNSUBSCRIBE and PUBLISH (QoS > 0) MUST contain a non-zero Packet Identifier.
#[test]
fn mqtt_2_3_1_1_client_packets_have_non_zero_pkid() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .subscribe(&SubscribeBuilder::with_topic(pkid(1), &FILTER))
            .unwrap();
        let sub = peer.expect_packet("SUBSCRIBE");
        assert_eq!(sub.pkid(), 1);

        client
            .unsubscribe(&UnsubscribeBuilder::with_topic(pkid(2), "a/b"))
            .unwrap();
        let unsub = peer.expect_packet("UNSUBSCRIBE");
        assert_eq!(unsub.pkid(), 2);

        client
            .publish(
                &PublishBuilder::new("a/b", b"1").qos(PublishQos::AtLeastOnce {
                    dup: false,
                    pkid: pkid(3),
                }),
            )
            .unwrap();
        let qos1 = peer.expect_packet("PUBLISH").publish();
        assert_eq!(qos1.pkid, Some(3));

        client
            .publish(
                &PublishBuilder::new("a/b", b"2").qos(PublishQos::ExactlyOnce {
                    dup: false,
                    pkid: pkid(4),
                }),
            )
            .unwrap();
        let qos2 = peer.expect_packet("PUBLISH").publish();
        assert_eq!(qos2.pkid, Some(4));
    });
}

/// [MQTT-2.3.1-1] A received PUBLISH with QoS > 0 and Packet Identifier 0 is malformed.
#[test]
fn mqtt_2_3_1_1_received_zero_pkid_closes_connection() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos1("a/b", 0, false, b"payload"));

        assert!(client.recv().is_err(), "pkid 0 must be rejected");
        peer.assert_closed();

        drop(client);
    });
}

/// [MQTT-2.3.1-2] A new SUBSCRIBE MUST use a currently unused Packet Identifier.
#[test]
fn mqtt_2_3_1_2_subscribe_in_use_pkid_is_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .subscribe(&SubscribeBuilder::with_topic(pkid(1), &FILTER))
            .unwrap();
        peer.expect_packet("SUBSCRIBE");

        // No SUBACK received, the identifier is still in use.
        let res = client.subscribe(&SubscribeBuilder::with_topic(pkid(1), &FILTER));

        assert!(res.is_err(), "pkid 1 is still in use");
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-2.3.1-2] A new QoS 1 PUBLISH MUST use a currently unused Packet Identifier.
#[test]
fn mqtt_2_3_1_2_publish_in_use_pkid_is_rejected() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let publish = PublishBuilder::new("a/b", b"payload").qos(PublishQos::AtLeastOnce {
            dup: false,
            pkid: pkid(1),
        });

        client.publish(&publish).unwrap();
        peer.expect_packet("PUBLISH");

        // No PUBACK received, the identifier is still in use.
        let res = client.publish(&publish);

        assert!(res.is_err(), "pkid 1 is still in use");
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-2.3.1-3] The Packet Identifier becomes available for reuse after the acknowledgement.
#[rstest]
#[case::qos1_puback("QOS1")]
#[case::qos2_pubcomp("QOS2")]
#[case::subscribe_suback("SUBSCRIBE")]
#[case::unsubscribe_unsuback("UNSUBSCRIBE")]
fn mqtt_2_3_1_3_pkid_reusable_after_ack(#[case] kind: &'static str) {
    timed(move || {
        let (_broker, mut client, mut peer) = default_client();

        let send = |client: &Client| match kind {
            "QOS1" => client.publish(&PublishBuilder::new("a/b", b"1").qos(
                PublishQos::AtLeastOnce {
                    dup: false,
                    pkid: pkid(1),
                },
            )),
            "QOS2" => client.publish(&PublishBuilder::new("a/b", b"1").qos(
                PublishQos::ExactlyOnce {
                    dup: false,
                    pkid: pkid(1),
                },
            )),
            "SUBSCRIBE" => client.subscribe(&SubscribeBuilder::with_topic(pkid(1), &FILTER)),
            "UNSUBSCRIBE" => client.unsubscribe(&UnsubscribeBuilder::with_topic(pkid(1), "a/b")),
            _ => unreachable!(),
        };

        send(&client).expect("first send");
        let first = peer.expect_packet(kind);
        assert_eq!(first.pkid(), 1);

        match kind {
            "QOS1" => {
                peer.send(&puback(1));
                client.recv().expect("PUBACK");
            }
            "QOS2" => {
                peer.send(&pubrec(1));
                client.recv().expect("PUBREC");
                let rel = peer.expect_packet("PUBREL");
                assert_eq!(rel.header, 0x62);
                peer.send(&pubcomp(1));
                client.recv().expect("PUBCOMP");
            }
            "SUBSCRIBE" => {
                peer.send(&suback(1, &[0x01]));
                client.recv().expect("SUBACK");
            }
            "UNSUBSCRIBE" => {
                peer.send(&unsuback(1));
                client.recv().expect("UNSUBACK");
            }
            _ => unreachable!(),
        }

        send(&client).expect("pkid must be available after the acknowledgement");
        let second = peer.expect_packet(kind);
        assert_eq!(second.pkid(), 1);
    });
}

unsupported! {
    "unsupported: the client has no re-send mechanism",
    /// [MQTT-2.3.1-3] A re-sent Control Packet MUST use the same Packet Identifier.
    fn mqtt_2_3_1_3_resend_uses_same_pkid;
}

server_side! {
    /// [MQTT-2.3.1-4] The conditions of [MQTT-2.3.1-3] apply to a Server PUBLISH with QoS > 0.
    fn mqtt_2_3_1_4_server_publish_pkid;
    /// [MQTT-2.3.1-7] SUBACK and UNSUBACK MUST contain the Packet Identifier of the request.
    fn mqtt_2_3_1_7_server_suback_unsuback_pkid;
}

/// [MQTT-2.3.1-5] A PUBLISH Packet MUST NOT contain a Packet Identifier if its QoS is 0.
#[test]
fn mqtt_2_3_1_5_qos0_publish_has_no_pkid() {
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        client
            .publish(&PublishBuilder::new("a/b", b"payload"))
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
    timed(|| {
        let (_broker, client, mut peer) = default_client();

        let publish = PublishBuilder::new("a/b", b"payload")
            .qos(PublishQos::AtLeastOnce {
                dup: false,
                pkid: pkid(1),
            })
            .qos(PublishQos::AtMostOnce);

        client.publish(&publish).unwrap();

        let pkt = peer.expect_packet("PUBLISH");
        assert_eq!(pkt.flags() & 0b0110, 0, "QoS 0");
        assert_eq!(pkt.body.len(), 2 + 3 + 7, "no packet identifier");
    });
}

/// [MQTT-2.3.1-6] A PUBACK MUST contain the Packet Identifier of the QoS 1 PUBLISH.
#[test]
fn mqtt_2_3_1_6_puback_has_publish_pkid() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos1("a/b", 0x1234, false, b"payload"));
        assert!(matches!(client.recv().unwrap(), Packet::Publish(_)));

        let ack = peer.expect_packet("PUBACK");
        assert_eq!(ack.header, 0x40);
        assert_eq!(ack.pkid(), 0x1234);
    });
}

/// [MQTT-2.3.1-6] A PUBREC MUST contain the Packet Identifier of the QoS 2 PUBLISH.
#[test]
fn mqtt_2_3_1_6_pubrec_has_publish_pkid() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        peer.send(&publish_qos2("a/b", 0x1234, false, b"payload"));
        assert!(matches!(client.recv().unwrap(), Packet::Publish(_)));

        let rec = peer.expect_packet("PUBREC");
        assert_eq!(rec.header, 0x50);
        assert_eq!(rec.pkid(), 0x1234);
    });
}

/// [MQTT-2.3.1-6] A PUBREL MUST contain the Packet Identifier of the QoS 2 PUBLISH sent.
#[test]
fn mqtt_2_3_1_6_pubrel_has_publish_pkid() {
    timed(|| {
        let (_broker, mut client, mut peer) = default_client();

        client
            .publish(
                &PublishBuilder::new("a/b", b"payload").qos(PublishQos::ExactlyOnce {
                    dup: false,
                    pkid: pkid(0x1234),
                }),
            )
            .unwrap();
        peer.expect_packet("PUBLISH");

        peer.send(&pubrec(0x1234));
        assert!(matches!(client.recv().unwrap(), Packet::PubRec(_)));

        let rel = peer.expect_packet("PUBREL");
        assert_eq!(rel.header, 0x62);
        assert_eq!(rel.pkid(), 0x1234);
    });
}
