//! Tests shared by the async clients.
//!
//! They are included by the `shared` test of each client, so they are compiled once for each of them.
//! Everything that depends on the client is there: the crate, imported as `client`, and the harness in
//! the `common` module.

mod mqtt_1_5_utf8;
mod mqtt_2_control_packet_format;
mod mqtt_3_02_connack;
mod mqtt_3_03_publish;
mod mqtt_3_08_subscribe;
mod mqtt_3_10_unsubscribe;
mod mqtt_3_12_14_ping_disconnect;
mod mqtt_4_operational;
mod mqtt_6_7_transport_conformance;
mod unacked_packets;
