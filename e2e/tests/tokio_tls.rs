//! End-to-end tests of `mcutt-tokio` using TLS.
//!
//! They need a running broker, use `scripts/ci/e2e-test.sh` to start it and run them.

use std::time::{Duration, Instant};

use e2e::tokio::{TestClient, timed};
use e2e::{Event, Message, Proxy, tls, unique_topic, untrusted_tls};
use mcutt_tokio::Sender;
use mcutt_tokio::mcutt_core::bytes::{Error, ErrorKind};
use mcutt_tokio::mcutt_packets::v3::Qos;
use mcutt_tokio::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_tokio::mcutt_packets::v3::subscribe::topic::RequestedQos;
use pretty_assertions::assert_eq;
use rstest::rstest;

#[rstest]
#[case::qos0(Qos::AtMostOnce)]
#[case::qos1(Qos::AtLeastOnce)]
#[case::qos2(Qos::ExactlyOnce)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the MQTT broker"]
async fn delivers_messages(#[case] qos: Qos) -> eyre::Result<()> {
    timed(async {
        let topic = unique_topic("tls-deliver");
        let options = TestClient::builder("tls-deliver").tls(tls()?);
        let mut client = TestClient::connect_with(&options).await?;
        client
            .subscribe(&[(&topic, RequestedQos::ExactlyOnce)])
            .await?;

        // The last one is almost as big as the buffer of the client
        for len in [0, 1, 1000, 100_000, 250_000] {
            let payload = vec![0x42; len];
            client.publish(&topic, &payload, qos).await?;

            let message = client.recv_message().await?;
            assert!(message == Message::new(&topic, payload, qos));
        }

        client.disconnect().await
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the MQTT broker"]
async fn untrusted_certificate_is_refused() -> eyre::Result<()> {
    timed(async {
        let options = TestClient::builder("tls-untrusted").tls(untrusted_tls()?);

        let err = TestClient::connect_with(&options).await.unwrap_err();
        assert_eq!(
            err.downcast_ref::<Error>().map(Error::kind),
            Some(ErrorKind::StdIo(std::io::ErrorKind::InvalidData))
        );

        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the MQTT broker"]
async fn keep_alive_keeps_an_idle_client_connected() -> eyre::Result<()> {
    timed(async {
        let options = TestClient::builder("tls-idle").tls(tls()?).keep_alive(1);
        let mut client = TestClient::connect_with(&options).await?;

        // The broker closes the connection after one and a half keep alive
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            assert_eq!(client.recv_event().await?, Event::PingResp);
        }

        client.disconnect().await
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the MQTT broker"]
async fn reconnects_with_the_session() -> eyre::Result<()> {
    timed(async {
        let topic = unique_topic("tls-reconnect");
        let proxy = Proxy::start_tls()?;
        let options = TestClient::builder("tls-reconnect").tls(tls()?);
        let persistent = options.clone().persistent_session().proxy(&proxy);

        let mut client = TestClient::connect_with(&persistent).await?;
        client
            .subscribe(&[(&topic, RequestedQos::ExactlyOnce)])
            .await?;

        for round in 0..3 {
            proxy.cut();
            while client.recv_event().await.is_ok() {}

            // It's stored until the client reconnects
            let pkid = client.connection().reserve_pkid()?;
            let qos = PublishQos::ExactlyOnce { pkid, dup: false };
            client
                .connection()
                .publish(PublishBuilder::new(&topic, &[round]).qos(qos))
                .await?;

            client.reconnect(&persistent).await?;
            assert!(client.session_present());

            let (mut received, mut acked) = (false, false);
            while !received || !acked {
                match client.recv_event().await? {
                    Event::Message(message) => {
                        assert_eq!(message, Message::new(&topic, [round], Qos::ExactlyOnce));
                        received = true;
                    }
                    Event::PubComp(id) => acked |= id == pkid,
                    _ => {}
                }
            }
        }

        client.disconnect().await?;

        // Removes the session from the broker
        TestClient::connect_with(&options).await?.disconnect().await
    })
    .await
}
