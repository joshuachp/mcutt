//! Section 3.1: CONNECT, Client requests a connection to a Server.

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use mcutt::sync::{Receiver, Sender};
use mcutt::v3::packets::Qos;
use mcutt::v3::packets::connect::KeepAlive;
use mcutt::v3::packets::connect::builder::ConnectBuilder;
use mcutt::v3::packets::publish::builder::PublishBuilder;
use mcutt::v3::packets::subscribe::builder::{SubscribeBuilder, SubscribeFilter};
use mcutt::v3::packets::subscribe::topic::RequestedQos;
use pretty_assertions::assert_eq;
use rstest::rstest;

use self::common::*;

/// Sends the CONNECT built by the closure and returns it decoded.
fn capture_connect(build: fn() -> ConnectBuilder<'static>) -> ConnectInfo {
    let (tx, rx) = std::sync::mpsc::channel();

    timed(move || {
        let (_broker, _client, _peer, connect) = connected(build());
        tx.send(connect.connect()).unwrap();
    });

    rx.recv().unwrap()
}

/// Sends the CONNECT and expects the client to refuse it, without sending anything.
fn assert_connect_rejected(build: fn() -> ConnectBuilder<'static>) {
    timed(move || {
        let broker = MockBroker::new();
        let (mut client, mut peer) = broker.client(CONN_TIMEOUT);

        // Answer in advance, so the client doesn't wait if the CONNECT is sent.
        peer.send(&connack(false, 0));

        let res = client.connect(build());

        assert!(res.is_err(), "the CONNECT must be rejected");
        peer.assert_no_packet(SHORT);
    });
}

fn plain() -> ConnectBuilder<'static> {
    ConnectBuilder::create("mcutt-test").unwrap()
}

fn clean() -> ConnectBuilder<'static> {
    plain().clean_session()
}

fn with_will() -> ConnectBuilder<'static> {
    let mut b = clean();
    b.will("will/topic", b"will message", Qos::AtLeastOnce, true);
    b
}

fn with_username() -> ConnectBuilder<'static> {
    let mut b = clean();
    b.username("user");
    b
}

fn with_username_password() -> ConnectBuilder<'static> {
    let mut b = clean();
    b.username_password("user", b"secret");
    b
}

fn with_all() -> ConnectBuilder<'static> {
    let mut b = clean();
    b.will("will/topic", b"will message", Qos::ExactlyOnce, false);
    b.username_password("user", b"secret");
    b
}

fn with_keepalive(secs: u16) -> ConnectBuilder<'static> {
    clean().keepalive(KeepAlive::from(secs))
}

type Build = fn() -> ConnectBuilder<'static>;

const ALL_BUILDERS: &[(&str, Build)] = &[
    ("plain", plain),
    ("clean", clean),
    ("will", with_will),
    ("username", with_username),
    ("username_password", with_username_password),
    ("all", with_all),
];

/// [MQTT-3.1.0-1] The first packet sent from the Client to the Server MUST be a CONNECT.
#[test]
fn mqtt_3_1_0_1_publish_before_connect_is_rejected() {
    timed(|| {
        let broker = MockBroker::new();
        let (client, mut peer) = broker.client(CONN_TIMEOUT);

        let res = client.publish(&PublishBuilder::new("a/b", b"payload"));

        assert!(res.is_err(), "PUBLISH before CONNECT must be rejected");
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-3.1.0-1] The first packet sent from the Client to the Server MUST be a CONNECT.
#[test]
fn mqtt_3_1_0_1_subscribe_before_connect_is_rejected() {
    timed(|| {
        let broker = MockBroker::new();
        let (client, mut peer) = broker.client(CONN_TIMEOUT);

        let res = client.subscribe(&SubscribeBuilder::with_topic(
            pkid(1),
            &SubscribeFilter {
                topic: "a/b",
                qos: RequestedQos::AtMostOnce,
            },
        ));

        assert!(res.is_err(), "SUBSCRIBE before CONNECT must be rejected");
        peer.assert_no_packet(SHORT);
    });
}

/// [MQTT-3.1.0-1] The first packet sent from the Client to the Server MUST be a CONNECT.
#[test]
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

unsupported! {
    "unsupported: the client has no session state",
    /// [MQTT-3.1.2-4] With CleanSession 0 the Client MUST store the Session after disconnecting.
    fn mqtt_3_1_2_4_client_stores_session;
    /// [MQTT-3.1.2-6] With CleanSession 1 the Client MUST discard any previous Session.
    fn mqtt_3_1_2_6_client_discards_session;
    /// [MQTT-3.1.3-2] The ClientId MUST be used to identify the Session state.
    fn mqtt_3_1_3_2_client_id_identifies_session;
}

/// [MQTT-3.1.2-3] The reserved flag in the CONNECT MUST be zero.
#[test]
fn mqtt_3_1_2_3_reserved_flag_is_zero() {
    for (name, build) in ALL_BUILDERS {
        let connect = capture_connect(*build);

        assert_eq!(
            connect.flags & ConnectInfo::RESERVED,
            0,
            "reserved flag set for {name}"
        );
    }
}

/// [MQTT-3.1.2-9] With Will Flag 1, the Will Topic and Will Message MUST be present.
#[test]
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
#[test]
fn mqtt_3_1_2_11_no_will_no_fields() {
    for (name, build) in [
        ("clean", clean as fn() -> _),
        ("username_password", with_username_password),
    ] {
        let connect = capture_connect(build);

        assert_eq!(
            connect.flags
                & (ConnectInfo::WILL_FLAG | ConnectInfo::WILL_QOS | ConnectInfo::WILL_RETAIN),
            0,
            "will flags set for {name}"
        );
        assert_eq!(connect.will_topic, None);
        assert!(
            connect.trailing.is_empty(),
            "unexpected trailing bytes for {name}"
        );
    }
}

/// [MQTT-3.1.2-13] With Will Flag 0, the Will QoS MUST be 0.
#[test]
fn mqtt_3_1_2_13_no_will_qos_zero() {
    let connect = capture_connect(clean);

    assert_eq!(connect.flags & ConnectInfo::WILL_QOS, 0);
}

/// [MQTT-3.1.2-14] The Will QoS MUST NOT be 3.
#[rstest]
#[case::qos0(Qos::AtMostOnce, 0)]
#[case::qos1(Qos::AtLeastOnce, 1)]
#[case::qos2(Qos::ExactlyOnce, 2)]
fn mqtt_3_1_2_14_will_qos_is_valid(#[case] qos: Qos, #[case] exp: u8) {
    let (tx, rx) = std::sync::mpsc::channel();

    timed(move || {
        let mut b = clean();
        b.will("will/topic", b"msg", qos, false);

        let (_broker, _client, _peer, connect) = connected(b);
        tx.send(connect.connect()).unwrap();
    });

    let connect = rx.recv().unwrap();
    assert_eq!((connect.flags & ConnectInfo::WILL_QOS) >> 3, exp);
}

/// [MQTT-3.1.2-14] Setting the will twice MUST NOT combine the QoS bits into 3.
#[test]
fn mqtt_3_1_2_14_will_set_twice_is_not_qos3() {
    let connect = capture_connect(|| {
        let mut b = clean();
        b.will("will/topic", b"msg", Qos::AtLeastOnce, false);
        b.will("will/topic", b"msg", Qos::ExactlyOnce, false);
        b
    });

    assert_eq!((connect.flags & ConnectInfo::WILL_QOS) >> 3, 2);
}

/// [MQTT-3.1.2-15] With Will Flag 0, the Will Retain MUST be 0.
#[test]
fn mqtt_3_1_2_15_no_will_retain_zero() {
    let connect = capture_connect(clean);

    assert_eq!(connect.flags & ConnectInfo::WILL_RETAIN, 0);
}

/// [MQTT-3.1.2-18] With User Name Flag 0, a user name MUST NOT be present.
#[test]
fn mqtt_3_1_2_18_no_username_flag_no_username() {
    let connect = capture_connect(clean);

    assert_eq!(connect.flags & ConnectInfo::USERNAME, 0);
    assert_eq!(connect.username, None);
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-19] With User Name Flag 1, a user name MUST be present.
#[test]
fn mqtt_3_1_2_19_username_flag_has_username() {
    for build in [with_username as fn() -> _, with_username_password] {
        let connect = capture_connect(build);

        assert_ne!(connect.flags & ConnectInfo::USERNAME, 0);
        assert_eq!(connect.username.as_deref(), Some(b"user".as_slice()));
    }
}

/// [MQTT-3.1.2-20] With Password Flag 0, a password MUST NOT be present.
#[test]
fn mqtt_3_1_2_20_no_password_flag_no_password() {
    let connect = capture_connect(with_username);

    assert_eq!(connect.flags & ConnectInfo::PASSWORD, 0);
    assert_eq!(connect.password, None);
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-21] With Password Flag 1, a password MUST be present.
#[test]
fn mqtt_3_1_2_21_password_flag_has_password() {
    let connect = capture_connect(with_username_password);

    assert_ne!(connect.flags & ConnectInfo::PASSWORD, 0);
    assert_eq!(connect.password.as_deref(), Some(b"secret".as_slice()));
    assert!(connect.trailing.is_empty());
}

/// [MQTT-3.1.2-22] With User Name Flag 0, the Password Flag MUST be 0.
#[test]
fn mqtt_3_1_2_22_password_requires_username() {
    for (name, build) in ALL_BUILDERS {
        let connect = capture_connect(*build);

        if connect.flags & ConnectInfo::USERNAME == 0 {
            assert_eq!(
                connect.flags & ConnectInfo::PASSWORD,
                0,
                "password flag without username for {name}"
            );
        }
    }
}

/// [MQTT-3.1.2-23] In the absence of other packets, the Client MUST send a PINGREQ within the
/// Keep Alive.
#[test]
fn mqtt_3_1_2_23_pingreq_within_keep_alive() {
    timed(|| {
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
    });
}

/// [MQTT-3.1.2-23] The Client MUST keep sending PINGREQ so the interval never exceeds the Keep
/// Alive.
#[test]
fn mqtt_3_1_2_23_pingreq_repeated_within_keep_alive() {
    timed(|| {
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
        }

        peer.shutdown();
    });
}

/// [MQTT-3.1.3-1] The payload fields MUST appear in the order Client Identifier, Will Topic,
/// Will Message, User Name, Password.
#[test]
fn mqtt_3_1_3_1_payload_field_order() {
    let (tx, rx) = std::sync::mpsc::channel();

    timed(move || {
        let (_broker, _client, _peer, connect) = connected(with_all());
        tx.send(connect).unwrap();
    });

    let connect = rx.recv().unwrap();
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
#[test]
fn mqtt_3_1_3_3_client_id_first_field() {
    let connect = capture_connect(with_all);

    assert_eq!(connect.client_id, b"mcutt-test");
}

/// [MQTT-3.1.3-3] An empty ClientId MUST still be present as a zero length string.
#[test]
fn mqtt_3_1_3_3_empty_client_id_present() {
    let (tx, rx) = std::sync::mpsc::channel();

    timed(move || {
        let (_broker, _client, _peer, connect) = connected(ConnectBuilder::with_empty_client_id());
        tx.send(connect).unwrap();
    });

    let connect = rx.recv().unwrap();
    // 10 bytes of variable header, then the ClientId length
    assert_eq!(&connect.body[10..], &[0x00, 0x00]);
}

/// [MQTT-3.1.3-4] The ClientId MUST be a UTF-8 encoded string as defined in Section 1.5.3.
#[test]
fn mqtt_3_1_3_4_client_id_null_char_rejected_by_builder() {
    assert!(ConnectBuilder::create("a\0b").is_err());
}

/// [MQTT-3.1.3-4] The ClientId MUST be a UTF-8 encoded string as defined in Section 1.5.3.
#[test]
fn mqtt_3_1_3_4_client_id_null_char_rejected_on_connect() {
    assert_connect_rejected(|| ConnectBuilder::new_unchecked("a\0b").clean_session());
}

/// [MQTT-3.1.3-7] With a zero-byte ClientId the Client MUST set CleanSession to 1.
#[rstest]
#[case::with_empty_client_id(ConnectBuilder::with_empty_client_id)]
#[case::create(|| ConnectBuilder::create("").unwrap())]
#[case::new_unchecked(|| ConnectBuilder::new_unchecked(""))]
fn mqtt_3_1_3_7_empty_client_id_sets_clean_session(#[case] build: fn() -> ConnectBuilder<'static>) {
    timed(move || {
        let broker = MockBroker::new();
        let (mut client, mut peer) = broker.client(CONN_TIMEOUT);

        peer.send(&connack(false, 0));

        // Rejecting the CONNECT is also compliant.
        match client.connect(build()) {
            Ok(_) => {
                let connect = peer.expect_packet("CONNECT").connect();

                assert!(connect.client_id.is_empty());
                assert_ne!(
                    connect.flags & ConnectInfo::CLEAN_SESSION,
                    0,
                    "CleanSession MUST be 1 with an empty ClientId"
                );
            }
            Err(_) => peer.assert_no_packet(SHORT),
        }
    });
}

/// [MQTT-3.1.3-10] The Will Topic MUST be a UTF-8 encoded string.
#[test]
fn mqtt_3_1_3_10_will_topic_null_char_rejected() {
    assert_connect_rejected(|| {
        let mut b = clean();
        b.will("will\0topic", b"msg", Qos::AtMostOnce, false);
        b
    });
}

/// [MQTT-3.1.3-11] The User Name MUST be a UTF-8 encoded string.
#[test]
fn mqtt_3_1_3_11_username_null_char_rejected() {
    assert_connect_rejected(|| {
        let mut b = clean();
        b.username("us\0er");
        b
    });
}
