//! Section 3.1: CONNECT, Client requests a connection to a Server.

mod common;

use std::time::{Duration, Instant};

use mcutt_tokio::mcutt_core::bytes::ErrorKind;
use mcutt_tokio::mcutt_packets::v3::Qos;
use mcutt_tokio::mcutt_packets::v3::connect::KeepAlive;
use mcutt_tokio::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_tokio::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::{MemoryStore, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

/// Function that creates a client builder.
type Build = fn() -> Builder;

/// Sends the CONNECT built by the closure and returns it decoded.
async fn capture_connect(build: Build) -> ConnectInfo {
    connected(build()).await.3.connect()
}

/// Expects the client to refuse the settings, so the CONNECT can't be sent.
fn assert_connect_rejected(build: Build) {
    let err = build().store(MemoryStore::new()).build().unwrap_err();

    assert_eq!(err.kind(), ErrorKind::Invalid);
}

fn clean() -> Builder {
    builder().clean_session()
}

fn with_will() -> Builder {
    clean().will("will/topic", b"will message", Qos::AtLeastOnce, true)
}

fn with_username() -> Builder {
    clean().username("user")
}

fn with_username_password() -> Builder {
    clean().username_password("user", b"secret")
}

fn with_all() -> Builder {
    clean()
        .will("will/topic", b"will message", Qos::ExactlyOnce, false)
        .username_password("user", b"secret")
}

fn with_keepalive(secs: u16) -> Builder {
    clean().keep_alive(KeepAlive::from(secs))
}

/// [MQTT-3.1.0-1] The first packet sent from the Client to the Server MUST be a CONNECT.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_0_1_publish_before_connect_is_rejected() {
    let client = builder().store(MemoryStore::new()).build().unwrap();

    let res = client.publish(PublishBuilder::new("a/b", b"payload")).await;

    assert_eq!(
        res.unwrap_err().kind(),
        ErrorKind::Invalid,
        "PUBLISH before CONNECT must be rejected"
    );
}

/// [MQTT-3.1.0-1] The first packet sent from the Client to the Server MUST be a CONNECT.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_0_1_subscribe_before_connect_is_rejected() {
    let client = builder().store(MemoryStore::new()).build().unwrap();

    let res = client
        .subscribe(&[SubscribeFilter {
            topic: "a/b",
            qos: RequestedQos::AtMostOnce,
        }])
        .await;

    assert_eq!(
        res.unwrap_err().kind(),
        ErrorKind::Invalid,
        "SUBSCRIBE before CONNECT must be rejected"
    );
}

/// [MQTT-3.1.0-1] The first packet sent from the Client to the Server MUST be a CONNECT.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_0_1_first_packet_is_connect() {
    let connect = capture_connect(clean).await;

    assert_eq!(connect.protocol_name, b"MQTT");
    assert_eq!(connect.protocol_level, 4);
}

/// [MQTT-3.1.2-3] The reserved flag in the CONNECT MUST be zero.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_3_reserved_flag_is_zero(
    #[values(
        builder,
        clean,
        with_will,
        with_username,
        with_username_password,
        with_all
    )]
    build: Build,
) {
    let connect = capture_connect(build).await;

    assert_eq!(connect.flags & ConnectInfo::RESERVED, 0);
}

/// [MQTT-3.1.2-9] With Will Flag 1, the Will Topic and Will Message MUST be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_9_will_fields_present() {
    let connect = capture_connect(with_will).await;

    assert_ne!(connect.flags & ConnectInfo::WILL_FLAG, 0);
    assert_eq!(
        connect.will_topic.as_deref(),
        Some(b"will/topic".as_slice())
    );
    assert_eq!(
        connect.will_message.as_deref(),
        Some(b"will message".as_slice())
    );
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-11] With Will Flag 0, Will QoS and Will Retain MUST be zero and no will fields.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_11_no_will_no_fields(#[values(clean, with_username_password)] build: Build) {
    let connect = capture_connect(build).await;

    assert_eq!(
        connect.flags & (ConnectInfo::WILL_FLAG | ConnectInfo::WILL_QOS | ConnectInfo::WILL_RETAIN),
        0,
        "will flags set"
    );
    assert_eq!(connect.will_topic, None);
    assert!(connect.trailing.is_empty(), "unexpected trailing bytes");
}

/// [MQTT-3.1.2-13] With Will Flag 0, the Will QoS MUST be 0.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_13_no_will_qos_zero() {
    let connect = capture_connect(clean).await;

    assert_eq!(connect.flags & ConnectInfo::WILL_QOS, 0);
}

/// [MQTT-3.1.2-14] The Will QoS MUST NOT be 3.
#[rstest]
#[case::qos0(Qos::AtMostOnce, 0)]
#[case::qos1(Qos::AtLeastOnce, 1)]
#[case::qos2(Qos::ExactlyOnce, 2)]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_14_will_qos_is_valid(#[case] qos: Qos, #[case] exp: u8) {
    let connect = {
        let b = clean();
        let b = b.will("will/topic", b"msg", qos, false);

        connected(b).await.3.connect()
    };

    assert_eq!((connect.flags & ConnectInfo::WILL_QOS) >> 3, exp);
}

/// [MQTT-3.1.2-14] Setting the will twice MUST NOT combine the QoS bits into 3.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_14_will_set_twice_is_not_qos3() {
    let connect = capture_connect(|| {
        clean()
            .will("will/topic", b"msg", Qos::AtLeastOnce, false)
            .will("will/topic", b"msg", Qos::ExactlyOnce, false)
    })
    .await;

    assert_eq!((connect.flags & ConnectInfo::WILL_QOS) >> 3, 2);
}

/// [MQTT-3.1.2-15] With Will Flag 0, the Will Retain MUST be 0.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_15_no_will_retain_zero() {
    let connect = capture_connect(clean).await;

    assert_eq!(connect.flags & ConnectInfo::WILL_RETAIN, 0);
}

/// [MQTT-3.1.2-17] Setting the will again MUST NOT keep the Will Retain of the previous one.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_17_will_set_twice_clears_retain() {
    let connect =
        capture_connect(|| with_will().will("will/topic", b"will message", Qos::AtMostOnce, false))
            .await;

    assert_eq!(connect.flags & ConnectInfo::WILL_RETAIN, 0);
}

/// [MQTT-3.1.2-18] With User Name Flag 0, a user name MUST NOT be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_18_no_username_flag_no_username() {
    let connect = capture_connect(clean).await;

    assert_eq!(connect.flags & ConnectInfo::USERNAME, 0);
    assert_eq!(connect.username, None);
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-19] With User Name Flag 1, a user name MUST be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_19_username_flag_has_username(
    #[values(with_username, with_username_password)] build: Build,
) {
    let connect = capture_connect(build).await;

    assert_ne!(connect.flags & ConnectInfo::USERNAME, 0);
    assert_eq!(connect.username.as_deref(), Some(b"user".as_slice()));
}

/// [MQTT-3.1.2-20] With Password Flag 0, a password MUST NOT be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_20_no_password_flag_no_password() {
    let connect = capture_connect(with_username).await;

    assert_eq!(connect.flags & ConnectInfo::PASSWORD, 0);
    assert_eq!(connect.password, None);
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-21] With Password Flag 1, a password MUST be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_21_password_flag_has_password() {
    let connect = capture_connect(with_username_password).await;

    assert_ne!(connect.flags & ConnectInfo::PASSWORD, 0);
    assert_eq!(connect.password.as_deref(), Some(b"secret".as_slice()));
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-22] With User Name Flag 0, the Password Flag MUST be 0.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_22_password_requires_username(
    #[values(
        builder,
        clean,
        with_will,
        with_username,
        with_username_password,
        with_all
    )]
    build: Build,
) {
    let connect = capture_connect(build).await;

    if connect.flags & ConnectInfo::USERNAME == 0 {
        assert_eq!(
            connect.flags & ConnectInfo::PASSWORD,
            0,
            "password flag without username"
        );
    }
}

/// [MQTT-3.1.2-23] In the absence of other packets, the Client MUST send a PINGREQ within the
/// Keep Alive.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_23_pingreq_within_keep_alive() {
    let (_broker, mut client, mut peer, _) = connected(with_keepalive(1)).await;
    let start = Instant::now();

    tokio::spawn(async move { while client.recv().await.is_ok() {} });

    let pkt = peer.next_packet_raw(Duration::from_millis(1500)).await;
    let elapsed = start.elapsed();

    peer.shutdown();

    let pkt = pkt.expect("no PINGREQ within the 1s keep alive");
    assert_eq!(pkt.header, 0xC0);
    assert!(
        elapsed <= Duration::from_millis(1250),
        "PINGREQ sent after {elapsed:?}, keep alive is 1s"
    );
}

/// [MQTT-3.1.2-23] The Client MUST keep sending PINGREQ so the interval never exceeds the Keep
/// Alive.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_23_pingreq_repeated_within_keep_alive() {
    let (_broker, mut client, mut peer, _) = connected(with_keepalive(1)).await;

    tokio::spawn(async move { while client.recv().await.is_ok() {} });

    let mut last = Instant::now();
    for i in 0..3 {
        let pkt = peer.next_packet_raw(Duration::from_millis(1500)).await;
        let elapsed = last.elapsed();
        last = Instant::now();

        let Some(pkt) = pkt else {
            peer.shutdown();
            panic!("no PINGREQ number {i} within the 1s keep alive");
        };

        assert_eq!(pkt.header, 0xC0);
        assert!(
            elapsed <= Duration::from_millis(1250),
            "PINGREQ {i} sent after {elapsed:?}, keep alive is 1s"
        );
        // Otherwise the connection is dead
        peer.send(&pingresp()).await;
    }

    peer.shutdown();
}

/// [MQTT-3.1.2-23] The Client MUST send the PINGREQ even if it's always receiving packets.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_2_23_pingreq_while_receiving() {
    let (_broker, mut client, mut peer, _) = connected(with_keepalive(1)).await;

    tokio::spawn(async move { while client.recv().await.is_ok() {} });

    peer.send_repeatedly(
        publish_qos0("a/b", b"payload").repeat(16),
        Duration::from_millis(1),
    );
    let pkt = peer.next_packet_raw(Duration::from_millis(1250)).await;

    peer.shutdown();

    let pkt = pkt.expect("no PINGREQ within the 1s keep alive");
    assert_eq!(pkt.header, 0xC0);
}

/// [MQTT-3.1.3-1] The payload fields MUST appear in the order Client Identifier, Will Topic,
/// Will Message, User Name, Password.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_3_1_payload_field_order() {
    let connect = connected(with_all()).await.3;
    let mut c = connect.cursor();
    // Variable header
    c.take(10);

    assert_eq!(c.str(), "mcutt-test");
    assert_eq!(c.str(), "will/topic");
    assert_eq!(c.bytes_u16(), b"will message");
    assert_eq!(c.str(), "user");
    assert_eq!(c.bytes_u16(), b"secret");
    assert!(c.is_empty());
}

/// [MQTT-3.1.3-3] The ClientId MUST be present and MUST be the first field of the payload.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_3_3_client_id_first_field() {
    let connect = capture_connect(with_all).await;

    assert_eq!(connect.client_id, b"mcutt-test");
}

/// [MQTT-3.1.3-3] An empty ClientId MUST still be present as a zero length string.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_3_3_empty_client_id_present() {
    let connect = connected(builder_for("").clean_session()).await.3;
    // 10 bytes of variable header, then the ClientId length
    assert_eq!(&connect.body[10..], &[0x00, 0x00]);
}

/// [MQTT-3.1.3-4] The ClientId MUST be a UTF-8 encoded string as defined in Section 1.5.3.
#[test]
fn mqtt_3_1_3_4_client_id_null_char_rejected() {
    assert_connect_rejected(|| builder_for("a\0b"));
}

/// [MQTT-3.1.3-4] The ClientId MUST be a UTF-8 encoded string as defined in Section 1.5.3.
#[test]
fn mqtt_3_1_3_4_client_id_null_char_rejected_with_clean_session() {
    assert_connect_rejected(|| builder_for("a\0b").clean_session());
}

/// [MQTT-3.1.3-7] With a zero-byte ClientId the Client MUST set CleanSession to 1.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[tokio::test]
async fn mqtt_3_1_3_7_empty_client_id_needs_a_clean_session() {
    assert_connect_rejected(|| builder_for(""));

    let connect = capture_connect(|| builder_for("").clean_session()).await;

    assert!(connect.client_id.is_empty());
    assert_ne!(connect.flags & ConnectInfo::CLEAN_SESSION, 0);
}

/// [MQTT-3.1.3-10] The Will Topic MUST be a UTF-8 encoded string.
#[test]
fn mqtt_3_1_3_10_will_topic_null_char_rejected() {
    assert_connect_rejected(|| clean().will("will\0topic", b"msg", Qos::AtMostOnce, false));
}

/// [MQTT-3.1.3-11] The User Name MUST be a UTF-8 encoded string.
#[test]
fn mqtt_3_1_3_11_username_null_char_rejected() {
    assert_connect_rejected(|| clean().username("us\0er"));
}
