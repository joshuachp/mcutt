//! PUBLISH packets waiting for an acknowledgement and their identifiers.
//!
//! See `session_resume.rs` for new connections.

mod common;

use mcutt_tokio::mcutt_packets::v3::packet::Packet;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::{Receiver, Sender};
use pretty_assertions::assert_eq;

use self::common::*;

#[test]
fn publish_needs_a_reserved_pkid() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid(1)));
        let res = client.publish(publish).await;
        peer.assert_rejected(res, "not reserved");

        let id = client.reserve_pkid().unwrap();
        client.release_pkid(id).unwrap();
        let res = client.publish(publish).await;
        peer.assert_rejected(res, "released");

        let id = send_publish(&client, b"payload", qos1).await;
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), id.get());
        assert!(client.release_pkid(id).is_err(), "already sent");
    });
}

#[test]
fn invalid_publish_keeps_the_reservation() {
    timed(|| async {
        let (_broker, client, mut peer) = default_client().await;

        let id = client.reserve_pkid().unwrap();

        let res = client
            .publish(PublishBuilder::new("#", b"").qos(qos1(id)))
            .await;
        peer.assert_rejected(res, "invalid topic");

        client
            .publish(PublishBuilder::new("a/b", b"").qos(qos1(id)))
            .await
            .unwrap();
        assert_eq!(peer.expect_packet("PUBLISH").pkid(), id.get());
    });
}

#[test]
fn acks_not_matching_a_packet_are_skipped() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        let id = send_publish(&client, b"payload", qos1).await;
        peer.expect_packet("PUBLISH");

        // Unknown identifier, and the wrong acknowledgements for a QoS 1
        peer.send(&puback(id.get() + 1));
        peer.send(&pubrec(id.get()));
        peer.send(&pubcomp(id.get()));
        peer.send(&suback(id.get(), &[0]));
        peer.send(&unsuback(id.get()));
        peer.send(&puback(id.get()));

        let Packet::PubAck(ack) = client.recv().await.unwrap() else {
            panic!("only the PUBACK must be received");
        };
        assert_eq!(ack.pkid().read(), id);
        peer.assert_no_packet(SHORT);
    });
}

#[test]
fn repeated_pubrec_is_answered_but_not_received() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        let id = send_publish(&client, b"payload", qos2).await;
        peer.expect_packet("PUBLISH");

        peer.send(&pubrec(id.get()));
        peer.send(&pubrec(id.get()));
        peer.send(&pubcomp(id.get()));

        assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));

        for _ in 0..2 {
            let rel = peer.expect_packet("PUBREL");
            assert_eq!((rel.header, rel.pkid()), (0x62, id.get()));
        }
    });
}

/// The application must be able to find the message of an acknowledgement, before its identifier is
/// used for another one.
#[test]
fn pkid_not_reused_while_handling_the_ack() {
    timed(|| async {
        let (_broker, mut client, mut peer) = default_client().await;

        let id = send_publish(&client, b"payload", qos1).await;
        peer.send(&puback(id.get()));
        assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

        assert_ne!(client.reserve_pkid().unwrap(), id);

        recv_ping(&mut client, &mut peer).await;
        assert_eq!(client.reserve_pkid().unwrap(), id);
    });
}
