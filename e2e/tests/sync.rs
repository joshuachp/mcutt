//! End-to-end tests of `mcutt-sync`.
//!
//! They need a running broker, use `scripts/ci/e2e-test.sh` to start it and run them.

use std::time::{Duration, Instant};

use e2e::sync::TestClient;
use e2e::{Event, Message, Proxy, TEST_TIMEOUT, unique_topic};
use eyre::{bail, eyre};
use mcutt_sync::mcutt_packets::v3::Qos;
use mcutt_sync::mcutt_packets::v3::publish::builder::{PublishBuilder, PublishQos};
use mcutt_sync::mcutt_packets::v3::subscribe::ack::SubAckCode;
use mcutt_sync::mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_sync::mcutt_store::{EntryRef, PublishRef, Store, StoredQos};
use mcutt_sync::{Options, Sender};
use pretty_assertions::assert_eq;
use rstest::rstest;

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn connects_with_a_clean_session() -> eyre::Result<()> {
    let client = TestClient::connect("connect")?;

    assert!(!client.session_present());

    client.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn connects_with_an_empty_client_id() -> eyre::Result<()> {
    let topic = unique_topic("empty-client-id");
    let mut client = TestClient::connect_with(&TestClient::builder("").empty_client_id())?;

    client.subscribe(&[(&topic, RequestedQos::AtMostOnce)])?;
    client.publish(&topic, b"payload", Qos::AtMostOnce)?;

    assert_eq!(
        client.recv_message()?,
        Message::new(topic, "payload", Qos::AtMostOnce)
    );

    client.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn persistent_session_keeps_subscriptions_and_messages() -> eyre::Result<()> {
    let topic = unique_topic("session");
    let options = TestClient::builder("session");
    let persistent = options.clone().persistent_session();

    let mut client = TestClient::connect_with(&persistent)?;
    assert!(!client.session_present());
    client.subscribe(&[(&topic, RequestedQos::AtLeastOnce)])?;
    client.disconnect()?;

    TestClient::connect("session-publisher")?.publish(&topic, b"offline", Qos::AtLeastOnce)?;

    let mut client = TestClient::connect_with(&persistent)?;
    assert!(client.session_present());
    assert_eq!(
        client.recv_message()?,
        Message::new(topic, "offline", Qos::AtLeastOnce)
    );
    client.disconnect()?;

    // A clean session removes the stored one from the broker
    let client = TestClient::connect_with(&options)?;
    assert!(!client.session_present());
    client.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn sending_after_disconnect_fails() -> eyre::Result<()> {
    let topic = unique_topic("disconnected");
    let mut client = TestClient::connect("disconnected")?;

    client.client().disconnect()?;

    assert!(client.publish(&topic, b"", Qos::AtMostOnce).is_err());
    assert!(client.recv_event().is_err());

    Ok(())
}

#[rstest]
#[case::qos0(Qos::AtMostOnce)]
#[case::qos1(Qos::AtLeastOnce)]
#[case::qos2(Qos::ExactlyOnce)]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn delivers_a_message(#[case] qos: Qos) -> eyre::Result<()> {
    let topic = unique_topic("deliver");
    let mut subscriber = TestClient::connect("subscriber")?;
    let mut publisher = TestClient::connect("publisher")?;

    subscriber.subscribe(&[(&topic, RequestedQos::ExactlyOnce)])?;

    // The second message checks that the exchange of the first one was completed
    for payload in ["first", "second"] {
        // Waits for the acknowledgements of the broker
        publisher.publish(&topic, payload.as_bytes(), qos)?;

        assert_eq!(
            subscriber.recv_event()?,
            Event::Message(Message::new(&topic, payload, qos))
        );

        if qos == Qos::ExactlyOnce {
            let event = subscriber.recv_event()?;
            assert!(matches!(event, Event::PubRel(_)), "received {event:?}");
        }
    }

    publisher.disconnect()?;
    subscriber.disconnect()
}

#[rstest]
#[case::qos0(RequestedQos::AtMostOnce, SubAckCode::Qos0, Qos::AtMostOnce)]
#[case::qos1(RequestedQos::AtLeastOnce, SubAckCode::Qos1, Qos::AtLeastOnce)]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn lowers_the_qos_to_the_subscription(
    #[case] requested: RequestedQos,
    #[case] code: SubAckCode,
    #[case] delivered: Qos,
) -> eyre::Result<()> {
    let topic = unique_topic("lower-qos");
    let mut subscriber = TestClient::connect("subscriber")?;
    let mut publisher = TestClient::connect("publisher")?;

    assert_eq!(subscriber.subscribe(&[(&topic, requested)])?, [code]);
    publisher.publish(&topic, b"payload", Qos::ExactlyOnce)?;

    assert_eq!(
        subscriber.recv_message()?,
        Message::new(topic, "payload", delivered)
    );

    publisher.disconnect()?;
    subscriber.disconnect()
}

#[rstest]
#[case::single_level("+/value", &["a/value", "b/value"], &["a", "a/b/value", "a/other"])]
#[case::multi_level("a/#", &["a", "a/b", "a/b/c"], &["b", "b/a"])]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn wildcards_match_the_topics(
    #[case] filter: &'static str,
    #[case] matching: &'static [&'static str],
    #[case] other: &'static [&'static str],
) -> eyre::Result<()> {
    let base = unique_topic("wildcard");
    let mut client = TestClient::connect("wildcard")?;

    client.subscribe(&[(&format!("{base}/{filter}"), RequestedQos::AtLeastOnce)])?;

    // The matching ones are last, so another topic would be received before them
    for topic in other.iter().chain(matching) {
        client.publish(&format!("{base}/{topic}"), b"", Qos::AtLeastOnce)?;
    }

    for topic in matching {
        assert_eq!(client.recv_message()?.topic, format!("{base}/{topic}"));
    }

    client.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn subscribes_to_many_filters() -> eyre::Result<()> {
    let base = unique_topic("filters");
    let topics = ["a", "b", "c"].map(|topic| format!("{base}/{topic}"));
    let mut client = TestClient::connect("filters")?;

    // The return codes are in the order of the filters
    let codes = client.subscribe(&[
        (&topics[0], RequestedQos::ExactlyOnce),
        (&topics[1], RequestedQos::AtMostOnce),
        (&topics[2], RequestedQos::AtLeastOnce),
    ])?;
    assert_eq!(
        codes,
        [SubAckCode::Qos2, SubAckCode::Qos0, SubAckCode::Qos1]
    );

    let delivered = [Qos::ExactlyOnce, Qos::AtMostOnce, Qos::AtLeastOnce];
    for (topic, qos) in topics.iter().zip(delivered) {
        client.publish(topic, b"payload", Qos::ExactlyOnce)?;

        assert_eq!(client.recv_message()?, Message::new(topic, "payload", qos));
    }

    client.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn unsubscribe_stops_the_delivery() -> eyre::Result<()> {
    let removed = unique_topic("removed");
    let kept = unique_topic("kept");
    let mut client = TestClient::connect("unsubscribe")?;

    client.subscribe(&[
        (&removed, RequestedQos::AtLeastOnce),
        (&kept, RequestedQos::AtLeastOnce),
    ])?;

    client.publish(&removed, b"before", Qos::AtLeastOnce)?;
    assert_eq!(client.recv_message()?.payload, b"before");

    client.unsubscribe(&removed)?;

    client.publish(&removed, b"after", Qos::AtLeastOnce)?;
    client.publish(&kept, b"kept", Qos::AtLeastOnce)?;
    assert_eq!(client.recv_message()?.payload, b"kept");

    client.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn retained_message_is_delivered_until_cleared() -> eyre::Result<()> {
    let topic = unique_topic("retained");
    let mut publisher = TestClient::connect("publisher")?;

    publisher.publish_retained(&topic, b"retained", Qos::AtLeastOnce)?;

    let mut subscriber = TestClient::connect("subscriber")?;
    subscriber.subscribe(&[(&topic, RequestedQos::AtLeastOnce)])?;
    assert_eq!(
        subscriber.recv_message()?,
        Message::new(&topic, "retained", Qos::AtLeastOnce)
    );
    subscriber.disconnect()?;

    // An empty payload removes the message
    publisher.publish_retained(&topic, b"", Qos::AtLeastOnce)?;

    let mut subscriber = TestClient::connect("subscriber")?;
    subscriber.subscribe(&[(&topic, RequestedQos::AtLeastOnce)])?;
    publisher.publish(&topic, b"live", Qos::AtLeastOnce)?;
    assert_eq!(subscriber.recv_message()?.payload, b"live");

    subscriber.disconnect()?;
    publisher.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn will_is_sent_when_the_connection_is_lost() -> eyre::Result<()> {
    let topic = unique_topic("will");
    let mut observer = TestClient::connect("observer")?;
    observer.subscribe(&[(&topic, RequestedQos::AtLeastOnce)])?;

    TestClient::connect_with(&TestClient::builder("will").will(&topic, b"lost", Qos::AtLeastOnce))?
        .abort();

    assert_eq!(
        observer.recv_message()?,
        Message::new(topic, "lost", Qos::AtLeastOnce)
    );

    observer.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn will_is_discarded_after_a_disconnect() -> eyre::Result<()> {
    let topic = unique_topic("no-will");
    let mut observer = TestClient::connect("observer")?;
    observer.subscribe(&[(&topic, RequestedQos::AtLeastOnce)])?;

    let options = TestClient::builder("no-will").will(&topic, b"lost", Qos::AtLeastOnce);
    TestClient::connect_with(&options)?.disconnect()?;

    // With the same client id, the broker has to be done with the previous connection
    let mut client = TestClient::connect_with(&options)?;
    client.publish(&topic, b"alive", Qos::AtLeastOnce)?;
    assert_eq!(observer.recv_message()?.payload, b"alive");

    client.disconnect()?;
    observer.disconnect()
}

/// The broker closes the connection after 1.5 times the keep alive without packets.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn keep_alive_keeps_an_idle_client_connected() -> eyre::Result<()> {
    let idle = Duration::from_secs(3);
    let topic = unique_topic("keep-alive");

    let mut client = TestClient::connect_with(&TestClient::builder("keep-alive").keep_alive(1))?;
    client.subscribe(&[(&topic, RequestedQos::AtLeastOnce)])?;

    let start = Instant::now();
    let publisher = std::thread::spawn({
        let topic = topic.clone();
        move || {
            std::thread::sleep(idle);

            TestClient::connect("publisher")?.publish(&topic, b"awake", Qos::AtLeastOnce)
        }
    });

    let mut pings = 0;
    let message = loop {
        match client.recv_event()? {
            Event::PingResp => pings += 1,
            Event::Message(message) => break message,
            event => bail!("unexpected {event:?}"),
        }
    };

    assert_eq!(message.payload, b"awake");
    assert!(start.elapsed() >= idle);
    assert!(pings >= 2, "only {pings} PINGRESP received");

    publisher
        .join()
        .map_err(|_| eyre!("the publisher panicked"))??;

    client.disconnect()
}

#[rstest]
#[case::qos0(Qos::AtMostOnce)]
#[case::qos1(Qos::AtLeastOnce)]
#[case::qos2(Qos::ExactlyOnce)]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn queued_messages_are_received_in_order(#[case] qos: Qos) -> eyre::Result<()> {
    const MESSAGES: u32 = 200;

    let topic = unique_topic("queued");
    let mut subscriber = TestClient::connect("subscriber")?;
    let mut publisher = TestClient::connect("publisher")?;

    subscriber.subscribe(&[(&topic, RequestedQos::ExactlyOnce)])?;

    // The subscriber doesn't read until all the messages are sent
    for i in 0..MESSAGES {
        publisher.publish(&topic, &i.to_be_bytes(), qos)?;
    }

    for i in 0..MESSAGES {
        assert_eq!(
            subscriber.recv_message()?,
            Message::new(&topic, i.to_be_bytes(), qos)
        );
    }

    publisher.disconnect()?;
    subscriber.disconnect()
}

/// The biggest packet that can be received is the size of the read buffer of the client.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn receives_a_packet_as_big_as_the_buffer() -> eyre::Result<()> {
    const BUFFER: usize = 8 * 1024;
    /// Type, two bytes of remaining length, and the length of the topic
    const HEADERS: usize = 1 + 2 + 2;

    let topic = unique_topic("big");
    let mut client = TestClient::connect_with(
        &TestClient::builder("big").limits(Options::new().max_receive_size(BUFFER)),
    )?;
    client.subscribe(&[(&topic, RequestedQos::AtMostOnce)])?;

    let payload: Vec<u8> = (0..=u8::MAX)
        .cycle()
        .take(BUFFER - HEADERS - topic.len())
        .collect();

    client
        .client()
        .publish(PublishBuilder::new(&topic, &payload))?;

    assert_eq!(
        client.recv_message()?,
        Message::new(topic, payload, Qos::AtMostOnce)
    );

    client.disconnect()
}

#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn unacked_packets_are_sent_again() -> eyre::Result<()> {
    let topic = unique_topic("resend");
    let mut subscriber = TestClient::connect("resend-subscriber")?;
    subscriber.subscribe(&[(&topic, RequestedQos::ExactlyOnce)])?;

    let options = TestClient::builder("resend");
    let persistent = options.clone().persistent_session();
    let mut client = TestClient::connect_with(&persistent)?;

    // The PUBREL is sent, but the PUBCOMP is not received
    let released = client.client().reserve_pkid()?;
    let qos = PublishQos::ExactlyOnce {
        pkid: released,
        dup: false,
    };
    client
        .client()
        .publish(PublishBuilder::new(&topic, b"released").qos(qos))?;
    assert_eq!(client.recv_event()?, Event::PubRec(released));

    let once = client.client().reserve_pkid()?;
    let qos = PublishQos::ExactlyOnce {
        pkid: once,
        dup: false,
    };
    client
        .client()
        .publish(PublishBuilder::new(&topic, b"once").qos(qos))?;

    let least = client.client().reserve_pkid()?;
    let qos = PublishQos::AtLeastOnce {
        pkid: least,
        dup: false,
    };
    client
        .client()
        .publish(PublishBuilder::new(&topic, b"least").qos(qos))?;

    let mut client = TestClient::connect_with_store(&persistent, client.into_store())?;
    assert!(client.session_present());

    let mut expected = vec![
        Event::PubComp(released),
        Event::PubRec(once),
        Event::PubComp(once),
        Event::PubAck(least),
    ];
    while !expected.is_empty() {
        let event = client.recv_event()?;
        let position = expected.iter().position(|exp| *exp == event);
        expected.remove(position.ok_or_else(|| eyre!("unexpected {event:?}"))?);
    }

    // The messages with QoS 2 are received only once
    client.publish(&topic, b"end", Qos::ExactlyOnce)?;
    let mut messages = Vec::new();
    loop {
        let message = subscriber.recv_message()?;
        if message == Message::new(topic.as_str(), "end", Qos::ExactlyOnce) {
            break;
        }
        messages.push(message);
    }
    let count = |payload: &str, qos| {
        let message = Message::new(topic.as_str(), payload, qos);

        messages.iter().filter(|msg| **msg == message).count()
    };
    assert_eq!(count("released", Qos::ExactlyOnce), 1);
    assert_eq!(count("once", Qos::ExactlyOnce), 1);
    assert!(count("least", Qos::AtLeastOnce) >= 1);

    client.disconnect()?;
    subscriber.disconnect()?;

    // Removes the session from the broker
    TestClient::connect_with(&options)?.disconnect()
}

/// The broker must not send again a message that is too big for the client.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn too_big_message_is_not_sent_again() -> eyre::Result<()> {
    let topic = unique_topic("too-big");
    let options = TestClient::builder("too-big");
    let limited = options
        .clone()
        .persistent_session()
        .limits(Options::new().max_receive_size(1000));

    let mut client = TestClient::connect_with(&limited)?;
    client.subscribe(&[(&topic, RequestedQos::ExactlyOnce)])?;

    let mut publisher = TestClient::connect("too-big-publisher")?;
    for qos in [Qos::AtMostOnce, Qos::AtLeastOnce, Qos::ExactlyOnce] {
        publisher.publish(&topic, &[0x42; 10_000], qos)?;
    }
    publisher.publish(&topic, b"first", Qos::ExactlyOnce)?;

    assert_eq!(
        client.recv_message()?,
        Message::new(topic.as_str(), "first", Qos::ExactlyOnce)
    );
    // Waits for the last PUBREL
    while !matches!(client.recv_event()?, Event::PubRel(_)) {}
    client.disconnect()?;

    // Without the limit, so the big ones would be received
    let unlimited = options.clone().persistent_session();
    let mut client = TestClient::connect_with(&unlimited)?;
    assert!(client.session_present());
    publisher.publish(&topic, b"second", Qos::AtLeastOnce)?;
    assert_eq!(
        client.recv_message()?,
        Message::new(topic.as_str(), "second", Qos::AtLeastOnce)
    );

    client.disconnect()?;
    publisher.disconnect()?;

    // Removes the session from the broker
    TestClient::connect_with(&options)?.disconnect()
}

/// The client and the broker continue from the same state, with nothing lost or duplicated.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn reconnects_with_the_session() -> eyre::Result<()> {
    const BATCH: u8 = 10;

    let to_client = unique_topic("reconnect-in");
    let from_client = unique_topic("reconnect-out");
    let proxy = Proxy::start()?;
    let options = TestClient::builder("reconnect");
    let persistent = options.clone().persistent_session().proxy(&proxy);

    let mut other = TestClient::connect("reconnect-other")?;
    other.subscribe(&[(&from_client, RequestedQos::ExactlyOnce)])?;
    let mut client = TestClient::connect_with(&persistent)?;
    client.subscribe(&[(&to_client, RequestedQos::ExactlyOnce)])?;

    for round in 0..5 {
        let mut last = None;
        for i in 0..2 * BATCH {
            if i == BATCH {
                // While the broker is acknowledging the first ones
                proxy.cut();
                while client.recv_event().is_ok() {}
                other.publish(&to_client, &[round], Qos::ExactlyOnce)?;

                // The first ones are sent again before the other ones
                client.reconnect(&persistent)?;
                assert!(client.session_present());
            }

            let pkid = client.client().reserve_pkid()?;
            let payload = [round, i];
            let publish = PublishBuilder::new(&from_client, &payload)
                .qos(PublishQos::ExactlyOnce { pkid, dup: false });
            client.client().publish(publish)?;
            last = Some(pkid);
        }

        // The packets are sent in order, so the last one sent is acknowledged last
        let mut received = false;
        let mut acked = false;
        while !received || !acked {
            match client.recv_event()? {
                Event::Message(message) => {
                    assert!(!received, "received twice");
                    assert_eq!(message, Message::new(&to_client, [round], Qos::ExactlyOnce));
                    received = true;
                }
                Event::PubComp(pkid) => acked |= Some(pkid) == last,
                Event::PubRec(_) | Event::PubRel(_) | Event::PingResp => {}
                event => bail!("unexpected {event:?}"),
            }
        }

        for i in 0..2 * BATCH {
            assert_eq!(
                other.recv_message()?,
                Message::new(&from_client, [round, i], Qos::ExactlyOnce)
            );
        }
    }

    client.disconnect()?;
    other.disconnect()?;

    // Removes the session from the broker
    TestClient::connect_with(&options)?.disconnect()
}

/// The broker loses the subscriptions with a clean session, the application subscribes again.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn reconnects_with_a_clean_session() -> eyre::Result<()> {
    let topic = unique_topic("reconnect-clean");
    let proxy = Proxy::start()?;
    let options = TestClient::builder("reconnect-clean").proxy(&proxy);
    let filter = [(topic.as_str(), RequestedQos::AtLeastOnce)];

    let mut publisher = TestClient::connect("reconnect-publisher")?;
    let mut client = TestClient::connect_with(&options)?;
    client.subscribe(&filter)?;

    proxy.cut();
    assert!(client.recv_event().is_err());
    client.reconnect(&options)?;
    assert!(!client.session_present());

    publisher.publish(&topic, b"lost", Qos::AtLeastOnce)?;
    client.subscribe(&filter)?;
    publisher.publish(&topic, b"received", Qos::AtLeastOnce)?;
    assert_eq!(
        client.recv_message()?,
        Message::new(topic.as_str(), "received", Qos::AtLeastOnce)
    );

    client.disconnect()?;
    publisher.disconnect()
}

/// The network is lost without closing the connection, only the missing PINGRESP detects it.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn reconnects_after_losing_the_network() -> eyre::Result<()> {
    let topic = unique_topic("frozen");
    let proxy = Proxy::start()?;
    let options = TestClient::builder("frozen").keep_alive(1);
    let persistent = options.clone().persistent_session().proxy(&proxy);

    let mut publisher = TestClient::connect("frozen-publisher")?;
    let mut client = TestClient::connect_with(&persistent)?;
    client.subscribe(&[(&topic, RequestedQos::ExactlyOnce)])?;

    for round in 0..2 {
        proxy.freeze();
        publisher.publish(&topic, &[round], Qos::ExactlyOnce)?;

        let start = Instant::now();
        assert!(client.recv_event().is_err());
        assert!(start.elapsed() < Duration::from_secs(4));

        client.reconnect(&persistent)?;
        assert!(client.session_present());
        assert_eq!(
            client.recv_message()?,
            Message::new(topic.as_str(), [round], Qos::ExactlyOnce)
        );
    }

    client.disconnect()?;
    publisher.disconnect()?;

    // Removes the session from the broker
    TestClient::connect_with(&options)?.disconnect()
}

/// If the broker lost the session, the application sends again the messages that were not delivered.
#[rstest]
#[timeout(TEST_TIMEOUT)]
#[ignore = "requires the MQTT broker"]
fn lost_session_is_sent_again_by_the_application() -> eyre::Result<()> {
    let topic = unique_topic("lost");
    let mut subscriber = TestClient::connect("lost-subscriber")?;
    subscriber.subscribe(&[(&topic, RequestedQos::ExactlyOnce)])?;

    let options = TestClient::builder("lost");
    let persistent = options.clone().persistent_session();
    let mut client = TestClient::connect_with(&persistent)?;
    // It also waits for the PUBCOMP, the broker delivers it only after the PUBREL
    client.publish(&topic, b"delivered", Qos::ExactlyOnce)?;

    // As if the connection was lost before the PUBCOMP, and before sending the other one
    let mut store = client.into_store();
    let released = store.reserve()?;
    store.set(released, EntryRef::PubRel)?;
    let lost = store.reserve()?;
    let publish = PublishRef {
        topic: &topic,
        payload: b"lost",
        qos: StoredQos::ExactlyOnce,
        retain: false,
    };
    store.set(lost, EntryRef::Publish(publish))?;

    // Removes the session from the broker
    TestClient::connect_with(&options)?.disconnect()?;

    let mut client = TestClient::connect_with_store(&persistent, store)?;
    assert!(!client.session_present());
    client.publish(&topic, b"lost", Qos::ExactlyOnce)?;
    client.publish(&topic, b"end", Qos::ExactlyOnce)?;

    for payload in ["delivered", "lost", "end"] {
        let expected = Message::new(topic.as_str(), payload, Qos::ExactlyOnce);
        assert_eq!(subscriber.recv_message()?, expected);
    }

    client.disconnect()?;
    subscriber.disconnect()?;

    TestClient::connect_with(&options)?.disconnect()
}
