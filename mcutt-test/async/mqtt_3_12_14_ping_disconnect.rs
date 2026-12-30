//! Section 3.12: PINGREQ, and 3.14: DISCONNECT.

use crate::client::Sender;
use crate::client::mcutt_packets::v3::publish::builder::PublishBuilder;
use pretty_assertions::assert_eq;
use rstest::rstest;

use crate::common::*;

/// [MQTT-3.14.4-1] After sending a DISCONNECT the Client MUST close the Network Connection.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_14_4_1_disconnect_closes_connection() {
    let (_broker, client, mut peer) = default_client().await;

    client.disconnect().await.unwrap();

    let pkt = peer.expect_packet("DISCONNECT").await;
    assert_eq!(pkt.header, 0xE0);

    assert_closed(client, &mut peer).await;
}

/// [MQTT-3.14.4-2] After sending a DISCONNECT the Client MUST NOT send any more packets.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_14_4_2_no_packets_after_disconnect() {
    let (_broker, client, mut peer) = default_client().await;

    client.disconnect().await.unwrap();

    let pkt = peer.expect_packet("DISCONNECT").await;
    assert_eq!(pkt.header, 0xE0);

    let res = client.publish(PublishBuilder::new("a/b", b"payload")).await;
    let pkt = peer.next_packet(SHORT).await;

    assert!(res.is_err(), "PUBLISH after DISCONNECT must be rejected");
    assert_eq!(pkt, None, "no packet after DISCONNECT");
}
