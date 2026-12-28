//! End-to-end tests of `mcutt-sync` using TLS.
//!
//! They need a running broker, use `scripts/ci/e2e-test.sh` to start it and run them.

use std::time::{Duration, Instant};

use e2e::sync::{TestClient, TlsTestClient, timed};
use e2e::{Event, Message, Proxy, tls, unique_topic, untrusted_tls};
use mcutt_sync::Sender;
use mcutt_sync::mcutt_core::bytes::{Error, ErrorKind};
use mcutt_sync::mcutt_packets::v3::Qos;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_packets::v3::subscribe::topic::RequestedQos;
use pretty_assertions::assert_eq;
use rstest::rstest;

#[rstest]
#[case::qos0(Qos::AtMostOnce)]
#[case::qos1(Qos::AtLeastOnce)]
#[case::qos2(Qos::ExactlyOnce)]
#[ignore = "requires the MQTT broker"]
fn delivers_messages(#[case] qos: Qos) -> eyre::Result<()> {
    timed(move || {
        let topic = unique_topic("tls-deliver");
        let options = TestClient::builder("tls-deliver").tls(tls()?);
        let mut client = TlsTestClient::connect_with(&options)?;
        client.subscribe(&[(&topic, RequestedQos::ExactlyOnce)])?;

        // The last one is almost as big as the buffer of the client
        for len in [0, 1, 1000, 100_000, 250_000] {
            let payload = vec![0x42; len];
            client.publish(&topic, &payload, qos)?;

            let message = client.recv_message()?;
            assert!(message == Message::new(&topic, payload, qos));
        }

        client.disconnect()
    })
}

#[test]
#[ignore = "requires the MQTT broker"]
fn untrusted_certificate_is_refused() -> eyre::Result<()> {
    timed(|| {
        let options = TestClient::builder("tls-untrusted").tls(untrusted_tls()?);

        let err = TlsTestClient::connect_with(&options).unwrap_err();
        assert_eq!(
            err.downcast_ref::<Error>().map(Error::kind),
            Some(ErrorKind::StdIo(std::io::ErrorKind::InvalidData))
        );

        Ok(())
    })
}

#[test]
#[ignore = "requires the MQTT broker"]
fn keep_alive_keeps_an_idle_client_connected() -> eyre::Result<()> {
    timed(|| {
        let options = TestClient::builder("tls-idle").tls(tls()?).keep_alive(1);
        let mut client = TlsTestClient::connect_with(&options)?;

        // The broker closes the connection after one and a half keep alive
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            assert_eq!(client.recv_event()?, Event::PingResp);
        }

        client.disconnect()
    })
}

#[test]
#[ignore = "requires the MQTT broker"]
fn reconnects_with_the_session() -> eyre::Result<()> {
    timed(|| {
        let topic = unique_topic("tls-reconnect");
        let proxy = Proxy::start_tls()?;
        let options = TestClient::builder("tls-reconnect").tls(tls()?);
        let persistent = options.clone().persistent_session().proxy(&proxy);

        let mut client = TlsTestClient::connect_with(&persistent)?;
        client.subscribe(&[(&topic, RequestedQos::ExactlyOnce)])?;

        for round in 0..3 {
            proxy.cut();
            while client.recv_event().is_ok() {}

            // It's stored until the client reconnects
            let pkid = client.connection().reserve_pkid()?;
            let qos = PublishQos::ExactlyOnce { pkid, dup: false };
            client
                .connection()
                .publish(PublishBuilder::new(&topic, &[round]).qos(qos))?;

            client.reconnect(&persistent)?;
            assert!(client.session_present());

            let (mut received, mut acked) = (false, false);
            while !received || !acked {
                match client.recv_event()? {
                    Event::Message(message) => {
                        assert_eq!(message, Message::new(&topic, [round], Qos::ExactlyOnce));
                        received = true;
                    }
                    Event::PubComp(id) => acked |= id == pkid,
                    _ => {}
                }
            }
        }

        client.disconnect()?;

        // Removes the session from the broker
        TlsTestClient::connect_with(&options)?.disconnect()
    })
}
