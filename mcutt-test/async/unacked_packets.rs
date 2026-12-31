//! PUBLISH packets waiting for an acknowledgement and their identifiers.
//!
//! See `session_resume.rs` for new connections.

use crate::client::mcutt_packets::v3::packet::Packet;
use crate::client::mcutt_packets::v3::publish::builder::PublishBuilder;
use crate::client::{Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use crate::common::*;

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn publish_needs_a_reserved_pkid() {
    let (_broker, client, mut peer) = default_client().await;

    let publish = PublishBuilder::new("a/b", b"payload").qos(qos1(pkid(1)));
    let res = client.publish(publish).await;
    peer.assert_rejected(res, "not reserved").await;

    let id = client.reserve_pkid().unwrap();
    client.release_pkid(id).unwrap();
    let res = client.publish(publish).await;
    peer.assert_rejected(res, "released").await;

    let id = send_publish(&client, b"payload", qos1).await;
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), id.get());
    assert!(client.release_pkid(id).is_err(), "already sent");
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn invalid_publish_keeps_the_reservation() {
    let (_broker, client, mut peer) = default_client().await;

    let id = client.reserve_pkid().unwrap();

    let res = client
        .publish(PublishBuilder::new("#", b"").qos(qos1(id)))
        .await;
    peer.assert_rejected(res, "invalid topic").await;

    client
        .publish(PublishBuilder::new("a/b", b"").qos(qos1(id)))
        .await
        .unwrap();
    assert_eq!(peer.expect_packet("PUBLISH").await.pkid(), id.get());
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn acks_not_matching_a_packet_are_skipped() {
    let (_broker, mut client, mut peer) = default_client().await;

    let id = send_publish(&client, b"payload", qos1).await;
    peer.expect_packet("PUBLISH").await;

    // Unknown identifier, and the wrong acknowledgements for a QoS 1
    peer.send(&puback(id.get() + 1)).await;
    peer.send(&pubrec(id.get())).await;
    peer.send(&pubcomp(id.get())).await;
    peer.send(&suback(id.get(), &[0])).await;
    peer.send(&unsuback(id.get())).await;
    peer.send(&puback(id.get())).await;

    let Packet::PubAck(ack) = client.recv().await.unwrap() else {
        panic!("only the PUBACK must be received");
    };
    assert_eq!(ack.pkid().read(), id);
    peer.assert_no_packet(SHORT).await;
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn repeated_pubrec_is_answered_but_not_received() {
    let (_broker, mut client, mut peer) = default_client().await;

    let id = send_publish(&client, b"payload", qos2).await;
    peer.expect_packet("PUBLISH").await;

    peer.send(&pubrec(id.get())).await;
    peer.send(&pubrec(id.get())).await;
    peer.send(&pubcomp(id.get())).await;

    assert!(matches!(client.recv().await.unwrap(), Packet::PubRec(_)));
    assert!(matches!(client.recv().await.unwrap(), Packet::PubComp(_)));

    for _ in 0..2 {
        let rel = peer.expect_packet("PUBREL").await;
        assert_eq!((rel.header, rel.pkid()), (0x62, id.get()));
    }
}

/// The application must be able to find the message of an acknowledgement, before its identifier is
/// used for another one.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn pkid_not_reused_while_handling_the_ack() {
    let (_broker, mut client, mut peer) = default_client().await;

    let id = send_publish(&client, b"payload", qos1).await;
    peer.send(&puback(id.get())).await;
    assert!(matches!(client.recv().await.unwrap(), Packet::PubAck(_)));

    assert_ne!(client.reserve_pkid().unwrap(), id);

    recv_ping(&mut client, &mut peer).await;
    assert_eq!(client.reserve_pkid().unwrap(), id);
}
