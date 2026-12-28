//! Section 3.2: CONNACK, Acknowledge connection request.
//!
//! All the statements of this section are requirements for the Server. The Client checks the
//! ones it can observe and closes the connection on a violation [MQTT-4.8.0-1].

#[macro_use]
mod common;

use self::common::*;

/// [MQTT-3.2.0-1] The first packet from the Server MUST be a CONNACK, otherwise the Client
/// MUST close the Network Connection.
#[test]
fn mqtt_3_2_0_1_client_rejects_non_connack_first() {
    timed(|| {
        let broker = MockBroker::new();
        let (mut client, mut peer) = broker.client();

        peer.send(&publish_qos0("a/b", b"payload"));

        let builder =
            mcutt_sync::mcutt_packets::v3::connect::builder::ConnectBuilder::create("mcutt-test")
                .unwrap()
                .clean_session();
        let res = client.connect(builder);

        assert!(
            res.is_err(),
            "a PUBLISH before the CONNACK must be rejected"
        );
        assert_eq!(peer.expect_packet("CONNECT").packet_type(), 1);
        peer.assert_closed();
    });
}

/// [MQTT-3.2.2-4] A CONNACK with a non-zero return code and Session Present 1 is a protocol
/// violation, the Client MUST close the Network Connection.
#[test]
fn mqtt_3_2_2_4_client_rejects_session_present_on_error() {
    timed(|| {
        let broker = MockBroker::new();
        let (mut client, mut peer) = broker.client();

        peer.send(&connack(true, 0x05));

        let builder =
            mcutt_sync::mcutt_packets::v3::connect::builder::ConnectBuilder::create("mcutt-test")
                .unwrap()
                .clean_session();
        let res = client.connect(builder);

        assert!(
            res.is_err(),
            "Session Present with a refused connection must be rejected"
        );
        peer.assert_closed();
    });
}

server_side! {
    /// [MQTT-3.2.0-1] The first packet sent from the Server to the Client MUST be a CONNACK.
    fn mqtt_3_2_0_1_server_first_packet_connack;
    /// [MQTT-3.2.2-1] With CleanSession 1, the Server MUST set Session Present to 0.
    fn mqtt_3_2_2_1_server_session_present_clean_session;
    /// [MQTT-3.2.2-2] With stored Session state, the Server MUST set Session Present to 1.
    fn mqtt_3_2_2_2_server_session_present_stored;
    /// [MQTT-3.2.2-3] Without stored Session state, the Server MUST set Session Present to 0.
    fn mqtt_3_2_2_3_server_session_present_not_stored;
    /// [MQTT-3.2.2-4] With a non-zero return code, the Server MUST set Session Present to 0.
    fn mqtt_3_2_2_4_server_session_present_on_error;
    /// [MQTT-3.2.2-5] With a non-zero return code, the Server MUST close the connection.
    fn mqtt_3_2_2_5_server_closes_on_error;
    /// [MQTT-3.2.2-6] Without an applicable return code, the Server MUST close without CONNACK.
    fn mqtt_3_2_2_6_server_closes_without_connack;
}
