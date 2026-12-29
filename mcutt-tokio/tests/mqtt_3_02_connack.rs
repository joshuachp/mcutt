//! Section 3.2: CONNACK, Acknowledge connection request.
//!
//! All the statements of this section are requirements for the Server. The Client checks the
//! ones it can observe and closes the connection on a violation [MQTT-4.8.0-1].

mod common;

use self::common::*;

/// [MQTT-3.2.0-1] The first packet from the Server MUST be a CONNACK, otherwise the Client
/// MUST close the Network Connection.
#[test]
fn mqtt_3_2_0_1_client_rejects_non_connack_first() {
    timed(|| async {
        let (res, mut peer) =
            connect_answered(builder().clean_session(), publish_qos0("a/b", b"payload")).await;

        assert!(
            res.is_err(),
            "a PUBLISH before the CONNACK must be rejected"
        );
        peer.assert_closed();
    });
}

/// [MQTT-3.2.2-4] A CONNACK with a non-zero return code and Session Present 1 is a protocol
/// violation, the Client MUST close the Network Connection.
#[test]
fn mqtt_3_2_2_4_client_rejects_session_present_on_error() {
    timed(|| async {
        let (res, mut peer) =
            connect_answered(builder().clean_session(), connack(true, 0x05)).await;

        assert!(
            res.is_err(),
            "Session Present with a refused connection must be rejected"
        );
        peer.assert_closed();
    });
}
