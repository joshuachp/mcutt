//! Mock MQTT broker for the tests of the async clients.
//!
//! It's like the one in [`broker`](crate::broker), but it never blocks the thread. So the tests can use
//! `#[tokio::test]`, also with a single thread for both the client and the broker.

use std::future::poll_fn;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

use crate::broker::{
    RawPacket, ReadError, SHORT, TEST_TIMEOUT, WAIT, add_length, is_closed, pingresp,
};
use crate::stream::AsyncStream;
use crate::tls::ServerTls;

/// Polls the future only once, then it's dropped.
///
/// A [`timeout`] of zero does the same, but it waits for the next tick of the timer: too long if it's used
/// thousands of times.
pub async fn poll_once<F: Future>(future: F) -> Option<F::Output> {
    // Or tokio would make it wait after many calls, without polling it
    let mut future = pin!(tokio::task::unconstrained(future));

    poll_fn(|cx| match future.as_mut().poll(cx) {
        Poll::Ready(out) => Poll::Ready(Some(out)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
}

/// Mock MQTT broker listening on the loopback, it must be created in a runtime.
#[derive(Clone)]
pub struct AsyncBroker {
    listener: Arc<TcpListener>,
    tls: Option<ServerTls>,
}

impl Default for AsyncBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncBroker {
    pub fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock broker");
        listener.set_nonblocking(true).expect("nonblocking");

        Self {
            listener: Arc::new(TcpListener::from_std(listener).expect("tokio listener")),
            tls: None,
        }
    }

    /// Creates a broker that accepts only TLS connections.
    pub fn tls(tls: &ServerTls) -> Self {
        Self {
            tls: Some(tls.clone()),
            ..Self::new()
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("mock broker addr")
    }

    /// Returns the URL to connect to the broker.
    pub fn url(&self) -> String {
        let scheme = if self.tls.is_some() { "mqtts" } else { "mqtt" };

        format!("{scheme}://{}", self.addr())
    }

    /// Checks that no client opened a connection.
    pub async fn assert_no_client(&self) {
        let res = timeout(SHORT, self.listener.accept()).await;

        assert!(res.is_err(), "unexpected connection");
    }

    /// Accepts a client, that must connect at the same time if it uses TLS.
    pub async fn accept(&self) -> AsyncPeer {
        let (stream, _) = self.listener.accept().await.expect("accept client");

        stream.set_nodelay(true).expect("nodelay");

        AsyncPeer {
            stream: AsyncStream::new(stream, self.tls.as_ref()).await,
        }
    }

    /// Accepts a client from another task, without sending anything.
    pub fn accept_task(&self) -> JoinHandle<AsyncPeer> {
        let broker = self.clone();

        tokio::spawn(async move { broker.accept().await })
    }

    /// Accepts a client from another task and sends the bytes after its CONNECT.
    ///
    /// Used with a client that waits for the CONNACK. It returns the CONNECT too.
    pub fn accept_later(&self, connack: Vec<u8>) -> JoinHandle<(AsyncPeer, RawPacket)> {
        let broker = self.clone();

        tokio::spawn(async move {
            let mut peer = broker.accept().await;
            let connect = peer.expect_packet("CONNECT").await;
            assert_eq!(connect.packet_type(), 1, "first packet must be CONNECT");
            peer.send(&connack).await;

            (peer, connect)
        })
    }
}

/// Server side of a client connection.
pub struct AsyncPeer {
    stream: AsyncStream,
}

impl AsyncPeer {
    /// Writes raw bytes to the client.
    pub async fn send(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.expect("write to client");
    }

    async fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), ReadError> {
        while !buf.is_empty() {
            match self.stream.read(buf).await {
                Ok(0) => return Err(ReadError::Closed),
                Ok(read) => buf = &mut buf[read..],
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if is_closed(&err) => return Err(ReadError::Closed),
                Err(err) => panic!("error reading from client: {err}"),
            }
        }

        Ok(())
    }

    async fn read_packet(&mut self) -> Result<RawPacket, ReadError> {
        let mut header = [0; 1];
        self.read_exact(&mut header).await?;

        let (mut len, mut shift) = (0, 0);
        loop {
            let mut byte = [0; 1];
            self.read_exact(&mut byte).await?;

            if add_length(&mut len, &mut shift, byte[0]) {
                break;
            }
        }

        let mut body = vec![0; len];
        self.read_exact(&mut body).await?;

        Ok(RawPacket {
            header: header[0],
            body,
        })
    }

    async fn read_packet_until(&mut self, deadline: Instant) -> Result<RawPacket, ReadError> {
        timeout_at(deadline, self.read_packet())
            .await
            .unwrap_or(Err(ReadError::Timeout))
    }

    /// Reads the next packet, skipping PINGREQ packets.
    pub async fn next_packet(&mut self, timeout: Duration) -> Option<RawPacket> {
        let deadline = Instant::now() + timeout;

        loop {
            match self.read_packet_until(deadline).await {
                Ok(pkt) if pkt.header == 0xC0 && pkt.body.is_empty() => {}
                Ok(pkt) => return Some(pkt),
                Err(_) => return None,
            }
        }
    }

    /// Reads the next packet, including PINGREQ packets.
    pub async fn next_packet_raw(&mut self, timeout: Duration) -> Option<RawPacket> {
        self.read_packet_until(Instant::now() + timeout).await.ok()
    }

    /// Reads the next packet, panicking if none arrives.
    pub async fn expect_packet(&mut self, what: &str) -> RawPacket {
        self.next_packet(WAIT)
            .await
            .unwrap_or_else(|| panic!("expected {what} from the client, nothing was received"))
    }

    /// Reads the next packet, that must be a PINGREQ for a keep alive of 1 second.
    pub async fn expect_ping(&mut self) {
        let ping = self.next_packet_raw(Duration::from_millis(1500)).await;

        assert_eq!(ping.expect("PINGREQ").header, 0xC0);
    }

    /// Reads the packets until none arrives for the timeout, skipping PINGREQ packets.
    pub async fn remaining_packets(&mut self, timeout: Duration) -> Vec<RawPacket> {
        let mut packets = Vec::new();
        while let Some(packet) = self.next_packet(timeout).await {
            packets.push(packet);
        }

        packets
    }

    /// Reads that many packets with an identifier, returning it for each one.
    pub async fn expect_pkids(&mut self, what: &str, count: usize) -> Vec<u16> {
        let mut pkids = Vec::with_capacity(count);
        for _ in 0..count {
            pkids.push(self.expect_packet(what).await.pkid());
        }

        pkids
    }

    /// Asserts the client doesn't send any (non PINGREQ) packet.
    pub async fn assert_no_packet(&mut self, timeout: Duration) {
        if let Some(pkt) = self.next_packet(timeout).await {
            panic!("expected no packet from the client, got {pkt:?}");
        }
    }

    /// Returns true if the client closed the network connection within the timeout.
    ///
    /// Any packet sent by the client in the meantime is discarded.
    pub async fn is_closed(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        loop {
            match self.read_packet_until(deadline).await {
                Ok(_) => {}
                Err(ReadError::Closed) => return true,
                Err(ReadError::Timeout) => return false,
            }
        }
    }

    /// Asserts the client closed the network connection.
    pub async fn assert_closed(&mut self) {
        assert!(
            self.is_closed(WAIT).await,
            "the client MUST close the network connection"
        );
    }

    /// Asserts the client refused to send a packet: the call failed and nothing was written.
    pub async fn assert_rejected<T, E>(&mut self, res: Result<T, E>, what: impl std::fmt::Display) {
        assert!(res.is_err(), "{what}");

        self.assert_no_packet(SHORT).await;
    }

    /// Sends the bytes from another task after the delay.
    ///
    /// Used to unblock a client waiting in `recv` that correctly didn't surface a packet.
    pub fn send_delayed(&self, bytes: Vec<u8>, delay: Duration) {
        let stream = self.stream.clone();

        tokio::spawn(async move {
            sleep(delay).await;
            let _ = stream.write_all(&bytes).await;
        });
    }

    /// Keeps sending the bytes from another task, until the connection is closed.
    pub fn send_repeatedly(&self, bytes: Vec<u8>, interval: Duration) {
        let stream = self.stream.clone();

        tokio::spawn(async move {
            while stream.write_all(&bytes).await.is_ok() {
                if interval.is_zero() {
                    tokio::task::yield_now().await;
                } else {
                    sleep(interval).await;
                }
            }
        });
    }

    /// Answers every PINGREQ from another task, until the connection is closed.
    ///
    /// It returns how many there were.
    pub fn answer_pings(mut self) -> JoinHandle<usize> {
        tokio::spawn(async move {
            let mut pings = 0;

            while let Some(packet) = self.next_packet_raw(TEST_TIMEOUT).await {
                if packet.header == 0xC0 {
                    pings += 1;
                    self.send(&pingresp()).await;
                }
            }

            pings
        })
    }

    /// Writes some bytes at a time from another task.
    pub fn send_slowly(self, bytes: Vec<u8>, chunk: usize, interval: Duration) -> JoinHandle<Self> {
        let chunks = bytes.chunks(chunk).map(<[u8]>::to_vec).collect();

        self.send_chunks(chunks, interval)
    }

    /// Writes the chunks in order from another task, waiting after each one.
    pub fn send_chunks(mut self, chunks: Vec<Vec<u8>>, interval: Duration) -> JoinHandle<Self> {
        tokio::spawn(async move {
            for chunk in chunks {
                self.send(&chunk).await;
                sleep(interval).await;
            }

            self
        })
    }

    /// Limits the bytes received by the system before they are read.
    ///
    /// By default macOS makes the buffer bigger while receiving, and the client can write again only after
    /// a big part of it is read.
    pub fn limit_receive_buffer(&self, size: usize) {
        self.stream
            .set_receive_buffer(size)
            .expect("set the receive buffer");
    }

    /// Reads and discards some bytes at a time from another task, until they are the total.
    ///
    /// The interval is an average: if a sleep is too long, the next reads don't wait.
    pub fn read_slowly(
        mut self,
        total: usize,
        chunk: usize,
        interval: Duration,
    ) -> JoinHandle<Self> {
        tokio::spawn(async move {
            let mut buf = vec![0; chunk];
            let mut read = 0;
            let mut next = Instant::now();

            while read < total {
                let len = chunk.min(total - read);
                self.read_exact(&mut buf[..len]).await.expect("read bytes");
                read += len;
                next += interval;
                sleep_until(next).await;
            }

            self
        })
    }

    /// Changes the TLS keys, the client must respond.
    pub async fn refresh_keys(&self) {
        self.stream.refresh_keys().await;
    }

    /// Closes the server side of the connection.
    pub fn shutdown(&self) {
        self.stream.shutdown();
    }
}
