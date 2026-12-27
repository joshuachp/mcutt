//! Section 3.2: CONNACK, Acknowledge connection request.
//!
//! All the statements of this section are requirements for the Server.

#[macro_use]
mod common;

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
