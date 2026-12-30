//! Section 3.1: CONNECT, Client requests a connection to a Server.

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use mcutt_sync::mcutt_core::bytes::ErrorKind;
use mcutt_sync::mcutt_packets::v3::Qos;
use mcutt_sync::mcutt_packets::v3::connect::KeepAlive;
use mcutt_sync::mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_sync::mcutt_packets::v3::subscribe::builder::SubscribeFilter;
use mcutt_sync::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_sync::{MemoryStore, Receiver, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

/// Function that creates a client builder.
type Build = fn() -> Builder;

/// Sends the CONNECT built by the closure and returns it decoded.
fn capture_connect(build: Build) -> ConnectInfo {
    connected(build()).3.connect()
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
fn mqtt_3_1_0_1_publish_before_connect_is_rejected() {
    let client = builder().store(MemoryStore::new()).build().unwrap();

    let res = client.publish(PublishBuilder::new("a/b", b"payload"));

    assert_eq!(
        res.unwrap_err().kind(),
        ErrorKind::Invalid,
        "PUBLISH before CONNECT must be rejected"
    );
}

/// [MQTT-3.1.0-1] The first packet sent from the Client to the Server MUST be a CONNECT.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_0_1_subscribe_before_connect_is_rejected() {
    let client = builder().store(MemoryStore::new()).build().unwrap();

    let res = client.subscribe(&[SubscribeFilter {
        topic: "a/b",
        qos: RequestedQos::AtMostOnce,
    }]);

    assert_eq!(
        res.unwrap_err().kind(),
        ErrorKind::Invalid,
        "SUBSCRIBE before CONNECT must be rejected"
    );
}

/// [MQTT-3.1.0-1] The first packet sent from the Client to the Server MUST be a CONNECT.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_0_1_first_packet_is_connect() {
    let connect = capture_connect(clean);

    assert_eq!(connect.protocol_name, b"MQTT");
    assert_eq!(connect.protocol_level, 4);
}

server_side! {
    /// [MQTT-3.1.0-2] The Server MUST process a second CONNECT as a protocol violation.
    fn mqtt_3_1_0_2_server_rejects_second_connect;
    /// [MQTT-3.1.2-1] Server handling of an incorrect protocol name.
    fn mqtt_3_1_2_1_server_incorrect_protocol_name;
    /// [MQTT-3.1.2-2] Server MUST answer 0x01 for an unsupported protocol level.
    fn mqtt_3_1_2_2_server_unsupported_protocol_level;
    /// [MQTT-3.1.2-5] Server MUST store QoS 1 and 2 messages for a disconnected session.
    fn mqtt_3_1_2_5_server_stores_messages_for_session;
    /// [MQTT-3.1.2.7] Retained messages MUST NOT be deleted when the Session ends.
    fn mqtt_3_1_2_7_server_keeps_retained_messages;
    /// [MQTT-3.1.2-8] The Will Message MUST be stored and published by the Server.
    fn mqtt_3_1_2_8_server_stores_and_publishes_will;
    /// [MQTT-3.1.2-10] The Will Message MUST be removed once published or on DISCONNECT.
    fn mqtt_3_1_2_10_server_removes_will;
    /// [MQTT-3.1.2-12] With Will Flag 0, a Will Message MUST NOT be published.
    fn mqtt_3_1_2_12_server_no_will_published;
    /// [MQTT-3.1.2-16] With Will Retain 0, the Server MUST publish a non-retained will.
    fn mqtt_3_1_2_16_server_publishes_non_retained_will;
    /// [MQTT-3.1.2-17] With Will Retain 1, the Server MUST publish a retained will.
    fn mqtt_3_1_2_17_server_publishes_retained_will;
    /// [MQTT-3.1.2-24] The Server MUST disconnect after 1.5 times the Keep Alive.
    fn mqtt_3_1_2_24_server_keep_alive_timeout;
    /// [MQTT-3.1.3-5] The Server MUST allow ClientIds of 1 to 23 alphanumeric bytes.
    fn mqtt_3_1_3_5_server_allows_client_ids;
    /// [MQTT-3.1.3-6] The Server MUST assign a unique ClientId for a zero length one.
    fn mqtt_3_1_3_6_server_assigns_client_id;
    /// [MQTT-3.1.3-8] Zero-byte ClientId with CleanSession 0 MUST be rejected with 0x02.
    fn mqtt_3_1_3_8_server_rejects_empty_id_without_clean_session;
    /// [MQTT-3.1.3-9] A rejected ClientId MUST be answered with 0x02.
    fn mqtt_3_1_3_9_server_rejects_client_id;
    /// [MQTT-3.1.4-1] The Server MUST validate the CONNECT.
    fn mqtt_3_1_4_1_server_validates_connect;
    /// [MQTT-3.1.4-2] The Server MUST disconnect an existing Client with the same ClientId.
    fn mqtt_3_1_4_2_server_disconnects_existing_client;
    /// [MQTT-3.1.4-3] The Server MUST process the CleanSession.
    fn mqtt_3_1_4_3_server_processes_clean_session;
    /// [MQTT-3.1.4-4] The Server MUST acknowledge with a zero return code.
    fn mqtt_3_1_4_4_server_acknowledges_connect;
    /// [MQTT-3.1.4-5] The Server MUST NOT process data after a rejected CONNECT.
    fn mqtt_3_1_4_5_server_ignores_data_after_rejected_connect;
}

/// [MQTT-3.1.2-3] The reserved flag in the CONNECT MUST be zero.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_3_reserved_flag_is_zero(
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
    let connect = capture_connect(build);

    assert_eq!(connect.flags & ConnectInfo::RESERVED, 0);
}

/// [MQTT-3.1.2-9] With Will Flag 1, the Will Topic and Will Message MUST be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_9_will_fields_present() {
    let connect = capture_connect(with_will);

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
fn mqtt_3_1_2_11_no_will_no_fields(#[values(clean, with_username_password)] build: Build) {
    let connect = capture_connect(build);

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
fn mqtt_3_1_2_13_no_will_qos_zero() {
    let connect = capture_connect(clean);

    assert_eq!(connect.flags & ConnectInfo::WILL_QOS, 0);
}

/// [MQTT-3.1.2-14] The Will QoS MUST NOT be 3.
#[rstest]
#[case::qos0(Qos::AtMostOnce, 0)]
#[case::qos1(Qos::AtLeastOnce, 1)]
#[case::qos2(Qos::ExactlyOnce, 2)]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_14_will_qos_is_valid(#[case] qos: Qos, #[case] exp: u8) {
    let connect = {
        let b = clean().will("will/topic", b"msg", qos, false);

        connected(b).3.connect()
    };

    assert_eq!((connect.flags & ConnectInfo::WILL_QOS) >> 3, exp);
}

/// [MQTT-3.1.2-14] Setting the will twice MUST NOT combine the QoS bits into 3.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_14_will_set_twice_is_not_qos3() {
    let connect = capture_connect(|| {
        clean()
            .will("will/topic", b"msg", Qos::AtLeastOnce, false)
            .will("will/topic", b"msg", Qos::ExactlyOnce, false)
    });

    assert_eq!((connect.flags & ConnectInfo::WILL_QOS) >> 3, 2);
}

/// [MQTT-3.1.2-15] With Will Flag 0, the Will Retain MUST be 0.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_15_no_will_retain_zero() {
    let connect = capture_connect(clean);

    assert_eq!(connect.flags & ConnectInfo::WILL_RETAIN, 0);
}

/// [MQTT-3.1.2-17] Setting the will again MUST NOT keep the Will Retain of the previous one.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_17_will_set_twice_clears_retain() {
    let connect =
        capture_connect(|| with_will().will("will/topic", b"will message", Qos::AtMostOnce, false));

    assert_eq!(connect.flags & ConnectInfo::WILL_RETAIN, 0);
}

/// [MQTT-3.1.2-18] With User Name Flag 0, a user name MUST NOT be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_18_no_username_flag_no_username() {
    let connect = capture_connect(clean);

    assert_eq!(connect.flags & ConnectInfo::USERNAME, 0);
    assert_eq!(connect.username, None);
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-19] With User Name Flag 1, a user name MUST be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_19_username_flag_has_username(
    #[values(with_username, with_username_password)] build: Build,
) {
    let connect = capture_connect(build);

    assert_ne!(connect.flags & ConnectInfo::USERNAME, 0);
    assert_eq!(connect.username.as_deref(), Some(b"user".as_slice()));
}

/// [MQTT-3.1.2-20] With Password Flag 0, a password MUST NOT be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_20_no_password_flag_no_password() {
    let connect = capture_connect(with_username);

    assert_eq!(connect.flags & ConnectInfo::PASSWORD, 0);
    assert_eq!(connect.password, None);
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-21] With Password Flag 1, a password MUST be present.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_21_password_flag_has_password() {
    let connect = capture_connect(with_username_password);

    assert_ne!(connect.flags & ConnectInfo::PASSWORD, 0);
    assert_eq!(connect.password.as_deref(), Some(b"secret".as_slice()));
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-22] With User Name Flag 0, the Password Flag MUST be 0.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_22_password_requires_username(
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
    let connect = capture_connect(build);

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
fn mqtt_3_1_2_23_pingreq_within_keep_alive() {
    let (_broker, mut client, mut peer, _) = connected(with_keepalive(1));
    let start = Instant::now();

    std::thread::spawn(move || while client.recv().is_ok() {});

    let pkt = peer.next_packet_raw(Duration::from_millis(1500));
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
fn mqtt_3_1_2_23_pingreq_repeated_within_keep_alive() {
    let (_broker, mut client, mut peer, _) = connected(with_keepalive(1));

    std::thread::spawn(move || while client.recv().is_ok() {});

    let mut last = Instant::now();
    for i in 0..3 {
        let pkt = peer.next_packet_raw(Duration::from_millis(1500));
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
        peer.send(&pingresp());
    }

    peer.shutdown();
}

/// [MQTT-3.1.2-23] The Client MUST send the PINGREQ even if it's always receiving packets.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_2_23_pingreq_while_receiving() {
    let (_broker, mut client, mut peer, _) = connected(with_keepalive(1));

    std::thread::spawn(move || while client.recv().is_ok() {});

    peer.send_repeatedly(
        publish_qos0("a/b", b"payload").repeat(16),
        Duration::from_millis(1),
    );
    let pkt = peer.next_packet_raw(Duration::from_millis(1250));

    peer.shutdown();

    let pkt = pkt.expect("no PINGREQ within the 1s keep alive");
    assert_eq!(pkt.header, 0xC0);
}

/// [MQTT-3.1.3-1] The payload fields MUST appear in the order Client Identifier, Will Topic,
/// Will Message, User Name, Password.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_3_1_payload_field_order() {
    let connect = connected(with_all()).3;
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
fn mqtt_3_1_3_3_client_id_first_field() {
    let connect = capture_connect(with_all);

    assert_eq!(connect.client_id, b"mcutt-test");
}

/// [MQTT-3.1.3-3] An empty ClientId MUST still be present as a zero length string.
#[rstest]
#[timeout(TEST_TIMEOUT)]
fn mqtt_3_1_3_3_empty_client_id_present() {
    let connect = connected(builder_for("").clean_session()).3;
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
fn mqtt_3_1_3_7_empty_client_id_needs_a_clean_session() {
    assert_connect_rejected(|| builder_for(""));

    let connect = capture_connect(|| builder_for("").clean_session());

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
