//! Client for the tests of `mcutt-tokio`.

use std::collections::VecDeque;

use eyre::{WrapErr, bail, ensure};
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::publish::builder::PublishBuilder;
use mcutt_packets::v3::subscribe::ack::SubAckCode;
use mcutt_packets::v3::subscribe::topic::RequestedQos;
use mcutt_tokio::mcutt_store::MemoryStore;
use mcutt_tokio::{Connection, Receiver, Sender};

use crate::{
    CONNECT_TIMEOUT, Event, Message, TEST_TIMEOUT, TestClientBuilder, expected_acks, publish_qos,
    subscribe_filters,
};

/// Runs a test, failing if it takes more than 30 seconds.
pub async fn timed<F>(f: F) -> eyre::Result<()>
where
    F: Future<Output = eyre::Result<()>>,
{
    tokio::time::timeout(TEST_TIMEOUT, f)
        .await
        .wrap_err_with(|| format!("test timed out after {TEST_TIMEOUT:?}"))?
}

/// Client connected to the broker.
#[derive(Debug)]
pub struct TestClient {
    connection: Connection,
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

    /// Connects to the broker with the options, it can be called many times to reconnect with the
    /// same client id.
    pub async fn connect_with(options: &TestClientBuilder) -> eyre::Result<Self> {
        Self::connect_with_store(options, MemoryStore::new()).await
    }

    /// Connects to the broker with the packets not acknowledged of a previous connection.
    pub async fn connect_with_store(
        options: &TestClientBuilder,
        store: MemoryStore,
    ) -> eyre::Result<Self> {
        let addr = options.addr();

        let connection = match options.tls.clone() {
            Some(tls) => {
                Connection::create_tls_with_options(
                    addr.as_str(),
                    CONNECT_TIMEOUT,
                    tls,
                    store,
                    options.limits,
                )
                .await
            }
            None => {
                Connection::create_with_options(
                    addr.as_str(),
                    CONNECT_TIMEOUT,
                    store,
                    options.limits,
                )
                .await
            }
        };
        let mut connection = connection
            .wrap_err_with(|| format!("couldn't open a connection to the broker {addr}"))?;

        let connack = connection
            .connect(options.packet()?)
            .await?
            .error_for_code()?;

        Ok(Self {
            connection,
            session_present: connack.session_present(),
            messages: VecDeque::new(),
        })
    }

    /// Connects a client with the default options.
    pub async fn connect(name: &str) -> eyre::Result<Self> {
        Self::connect_with(&Self::builder(name)).await
    }

    /// Connects again after the connection was lost, with the same store.
    pub async fn reconnect(&mut self, options: &TestClientBuilder) -> eyre::Result<()> {
        let connack = self
            .connection
            .reconnect(options.addr().as_str(), CONNECT_TIMEOUT, options.packet()?)
            .await?
            .error_for_code()?;

        self.session_present = connack.session_present();

        Ok(())
    }

    /// Returns whether the broker had a session for the client.
    #[must_use]
    pub fn session_present(&self) -> bool {
        self.session_present
    }

    /// Returns the underlying connection, to send a packet without waiting for the response.
    pub fn connection(&mut self) -> &mut Connection {
        &mut self.connection
    }

    /// Receives the next packet, acknowledging it if it's a PUBLISH.
    pub async fn recv_event(&mut self) -> eyre::Result<Event> {
        let (event, ack) = Event::from_packet(&self.connection.recv().await?)?;

        if let Some(ack) = ack {
            self.connection.ack(ack).await?;
        }

        Ok(event)
    }

    /// Receives the next response, storing the messages for [`TestClient::recv_message`].
    async fn recv_response(&mut self) -> eyre::Result<Event> {
        loop {
            match self.recv_event().await? {
                Event::Message(message) => self.messages.push_back(message),
                // For a message received before
                event if event.is_unsolicited() => {}
                event => return Ok(event),
            }
        }
    }

    /// Receives the next message.
    pub async fn recv_message(&mut self) -> eyre::Result<Message> {
        if let Some(message) = self.messages.pop_front() {
            return Ok(message);
        }

        loop {
            match self.recv_event().await? {
                Event::Message(message) => return Ok(message),
                event if event.is_unsolicited() => {}
                event => bail!("expected a message, received {event:?}"),
            }
        }
    }

    /// Subscribes to the filters, returning the codes of the SUBACK.
    pub async fn subscribe(
        &mut self,
        filters: &[(&str, RequestedQos)],
    ) -> eyre::Result<Vec<SubAckCode>> {
        let filters = subscribe_filters(filters);

        let pkid = self.connection.subscribe(&filters).await?;

        match self.recv_response().await? {
            Event::SubAck(id, codes) if id == pkid => Ok(codes),
            event => bail!("expected the SUBACK for {pkid}, received {event:?}"),
        }
    }

    /// Unsubscribes from a filter, waiting for the UNSUBACK.
    pub async fn unsubscribe(&mut self, topic: &str) -> eyre::Result<()> {
        let pkid = self.connection.unsubscribe([topic]).await?;

        let event = self.recv_response().await?;
        ensure!(
            event == Event::UnsubAck(pkid),
            "expected the UNSUBACK for {pkid}, received {event:?}"
        );

        Ok(())
    }

    /// Publishes a message, waiting for all the acknowledgements of the QoS.
    pub async fn publish(&mut self, topic: &str, payload: &[u8], qos: Qos) -> eyre::Result<()> {
        self.publish_packet(PublishBuilder::new(topic, payload), qos)
            .await
    }

    /// Publishes a retained message, an empty payload removes it from the broker.
    pub async fn publish_retained(
        &mut self,
        topic: &str,
        payload: &[u8],
        qos: Qos,
    ) -> eyre::Result<()> {
        self.publish_packet(PublishBuilder::new(topic, payload).retain(), qos)
            .await
    }

    async fn publish_packet(&mut self, publish: PublishBuilder<'_>, qos: Qos) -> eyre::Result<()> {
        let qos = publish_qos(qos, || self.connection.reserve_pkid())?;
        self.connection.publish(publish.qos(qos)).await?;

        for exp in expected_acks(qos) {
            let event = self.recv_response().await?;
            ensure!(event == exp, "expected {exp:?}, received {event:?}");
        }

        Ok(())
    }

    /// Sends the DISCONNECT and closes the connection.
    pub async fn disconnect(self) -> eyre::Result<()> {
        self.connection.disconnect().await?;

        Ok(())
    }

    /// Closes the connection without sending the DISCONNECT, returning the store.
    #[must_use]
    pub fn into_store(self) -> MemoryStore {
        self.connection.into_store()
    }

    /// Closes the connection without sending the DISCONNECT.
    pub fn abort(self) {
        drop(self);
    }
}
