//! Client for the tests of `mcutt-sync`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};

use eyre::{bail, ensure};
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::connect::KeepAlive;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::subscribe::ack::SubAckCode;
use mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_sync::mcutt_store::MemoryStore;
use mcutt_sync::{Client, Receiver, Sender};

use crate::{
    CONNECT_TIMEOUT, Event, Message, TEST_TIMEOUT, TestClientBuilder, Will, expected_acks,
    publish_qos, subscribe_filters,
};

/// Runs a test in a separate thread, failing if it takes more than 30 seconds.
pub fn timed<F>(f: F) -> eyre::Result<()>
where
    F: FnOnce() -> eyre::Result<()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();

    let handle = std::thread::spawn(move || {
        // The receiver is dropped only after a timeout
        let _ = tx.send(f());
    });

    match rx.recv_timeout(TEST_TIMEOUT) {
        Ok(res) => res,
        Err(RecvTimeoutError::Timeout) => bail!("test timed out after {TEST_TIMEOUT:?}"),
        Err(RecvTimeoutError::Disconnected) => match handle.join() {
            Ok(()) => bail!("the test didn't return a result"),
            Err(payload) => std::panic::resume_unwind(payload),
        },
    }
}

/// Creates a client with the options.
fn build(options: &TestClientBuilder, store: MemoryStore) -> eyre::Result<Client> {
    let mut builder = Client::builder(&options.client_id)
        .keep_alive(KeepAlive::from(options.keep_alive))
        .timeout(CONNECT_TIMEOUT)
        .options(options.limits)
        .store(store);

    if options.clean_session {
        builder = builder.clean_session();
    }
    if let Some(Will {
        topic,
        payload,
        qos,
    }) = &options.will
    {
        builder = builder.will(topic, payload.as_slice(), *qos, false);
    }

    let builder = match &options.tls {
        Some(tls) => builder.tls_config(Arc::clone(tls)),
        None => builder.without_tls(),
    };

    Ok(builder.build()?)
}

/// Client connected to the broker.
#[derive(Debug)]
pub struct TestClient {
    client: Client,
    session_present: bool,
    /// Messages received while waiting for another packet.
    messages: VecDeque<Message>,
}

impl TestClient {
    /// Returns the options for a client with a unique client id and a clean session.
    #[must_use]
    pub fn builder(name: &str) -> TestClientBuilder {
        TestClientBuilder::new(name)
    }

    /// Connects a client with the default options.
    pub fn connect(name: &str) -> eyre::Result<Self> {
        Self::connect_with(&Self::builder(name))
    }

    /// Connects to the broker with the options, it can be called many times to reconnect with the
    /// same client id.
    pub fn connect_with(options: &TestClientBuilder) -> eyre::Result<Self> {
        Self::connect_with_store(options, MemoryStore::new())
    }

    /// Connects to the broker with the packets not acknowledged of a previous connection.
    pub fn connect_with_store(
        options: &TestClientBuilder,
        store: MemoryStore,
    ) -> eyre::Result<Self> {
        let mut client = build(options, store)?;

        let connack = client.connect(&options.url()?)?.error_for_code()?;

        Ok(Self {
            client,
            session_present: connack.session_present(),
            messages: VecDeque::new(),
        })
    }

    /// Connects again after the connection was lost, with the same settings and store.
    ///
    /// Only the address of the options is used.
    pub fn reconnect(&mut self, options: &TestClientBuilder) -> eyre::Result<()> {
        let connack = self.client.connect(&options.url()?)?.error_for_code()?;

        self.session_present = connack.session_present();

        Ok(())
    }

    /// Returns whether the broker had a session for the client.
    #[must_use]
    pub fn session_present(&self) -> bool {
        self.session_present
    }

    /// Returns the underlying client, to send a packet without waiting for the response.
    pub fn client(&mut self) -> &mut Client {
        &mut self.client
    }

    /// Receives the next packet, acknowledging it if it's a PUBLISH.
    pub fn recv_event(&mut self) -> eyre::Result<Event> {
        let (event, ack) = Event::from_packet(&self.client.recv()?)?;

        if let Some(ack) = ack {
            self.client.ack(ack)?;
        }

        Ok(event)
    }

    /// Receives the next response, storing the messages for [`TestClient::recv_message`].
    fn recv_response(&mut self) -> eyre::Result<Event> {
        loop {
            match self.recv_event()? {
                Event::Message(message) => self.messages.push_back(message),
                // For a message received before
                event if event.is_unsolicited() => {}
                event => return Ok(event),
            }
        }
    }

    /// Receives the next message.
    pub fn recv_message(&mut self) -> eyre::Result<Message> {
        if let Some(message) = self.messages.pop_front() {
            return Ok(message);
        }

        loop {
            match self.recv_event()? {
                Event::Message(message) => return Ok(message),
                event if event.is_unsolicited() => {}
                event => bail!("expected a message, received {event:?}"),
            }
        }
    }

    /// Subscribes to the filters, returning the codes of the SUBACK.
    pub fn subscribe(&mut self, filters: &[(&str, RequestedQos)]) -> eyre::Result<Vec<SubAckCode>> {
        let filters = subscribe_filters(filters);

        let pkid = self.client.subscribe(&filters)?;

        match self.recv_response()? {
            Event::SubAck(id, codes) if id == pkid => Ok(codes),
            event => bail!("expected the SUBACK for {pkid}, received {event:?}"),
        }
    }

    /// Unsubscribes from a filter, waiting for the UNSUBACK.
    pub fn unsubscribe(&mut self, topic: &str) -> eyre::Result<()> {
        let pkid = self.client.unsubscribe([topic])?;

        let event = self.recv_response()?;
        ensure!(
            event == Event::UnsubAck(pkid),
            "expected the UNSUBACK for {pkid}, received {event:?}"
        );

        Ok(())
    }

    /// Publishes a message, waiting for all the acknowledgements of the QoS.
    pub fn publish(&mut self, topic: &str, payload: &[u8], qos: Qos) -> eyre::Result<()> {
        self.publish_packet(PublishBuilder::new(topic, payload), qos)
    }

    /// Publishes a retained message, an empty payload removes it from the broker.
    pub fn publish_retained(&mut self, topic: &str, payload: &[u8], qos: Qos) -> eyre::Result<()> {
        self.publish_packet(PublishBuilder::new(topic, payload).retain(), qos)
    }

    fn publish_packet(&mut self, publish: PublishBuilder<'_>, qos: Qos) -> eyre::Result<()> {
        let qos = publish_qos(qos, || self.client.reserve_pkid())?;
        self.client.publish(publish.qos(qos))?;

        for exp in expected_acks(qos) {
            let event = self.recv_response()?;
            ensure!(event == exp, "expected {exp:?}, received {event:?}");
        }

        Ok(())
    }

    /// Sends the DISCONNECT and closes the connection.
    pub fn disconnect(self) -> eyre::Result<()> {
        self.client.disconnect()?;

        Ok(())
    }

    /// Closes the connection without sending the DISCONNECT, returning the store.
    #[must_use]
    pub fn into_store(self) -> MemoryStore {
        self.client.into_store()
    }

    /// Closes the connection without sending the DISCONNECT.
    pub fn abort(self) {
        drop(self);
    }
}
