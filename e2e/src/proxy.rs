//! TCP proxy for the broker, to break the connections without stopping it.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use eyre::WrapErr;

use crate::{broker_addr, broker_tls_addr};

/// Connection accepted by the proxy.
#[derive(Debug)]
struct Link {
    client: TcpStream,
    broker: TcpStream,
    /// The bytes are discarded.
    frozen: Arc<AtomicBool>,
}

type Links = Arc<Mutex<Vec<Link>>>;

/// Forwards the connections to the broker, until they are broken by [`Proxy::cut`] or
/// [`Proxy::freeze`].
///
/// It accepts new connections until the end of the test.
#[derive(Debug)]
pub struct Proxy {
    addr: SocketAddr,
    links: Links,
}

impl Proxy {
    /// Starts the proxy on a free port of the loopback.
    pub fn start() -> eyre::Result<Self> {
        Self::start_with(broker_addr())
    }

    /// Starts the proxy for the broker using TLS, the bytes are forwarded without decrypting them.
    pub fn start_tls() -> eyre::Result<Self> {
        Self::start_with(broker_tls_addr())
    }

    fn start_with(broker: String) -> eyre::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").wrap_err("couldn't bind the proxy")?;
        let addr = listener.local_addr()?;
        let links = Links::default();

        std::thread::spawn({
            let links = Arc::clone(&links);
            move || {
                for client in listener.incoming() {
                    // The client gets an error, since the socket is closed
                    if let Err(error) = client.and_then(|client| forward(client, &broker, &links)) {
                        eprintln!("couldn't forward the connection: {error}");
                    }
                }
            }
        });

        Ok(Self { addr, links })
    }

    /// Returns the address to connect to, with the name in the certificate of the broker.
    pub(crate) fn addr(&self) -> String {
        format!("localhost:{}", self.addr.port())
    }

    /// Closes all the connections, for both the client and the broker.
    pub fn cut(&self) {
        let mut links = self.links.lock().unwrap_or_else(PoisonError::into_inner);

        for link in links.drain(..) {
            // It could already be closed
            let _ = link.client.shutdown(Shutdown::Both);
            let _ = link.broker.shutdown(Shutdown::Both);
        }
    }

    /// Discards the bytes of all the connections, without closing them.
    ///
    /// It's like losing the network. The new connections are not frozen.
    pub fn freeze(&self) {
        let links = self.links.lock().unwrap_or_else(PoisonError::into_inner);

        for link in links.iter() {
            link.frozen.store(true, Ordering::Release);
        }
    }
}

/// Copies the bytes between the client and the broker, in both directions.
fn forward(client: TcpStream, broker: &str, links: &Mutex<Vec<Link>>) -> io::Result<()> {
    let broker = TcpStream::connect(broker)?;
    client.set_nodelay(true)?;
    broker.set_nodelay(true)?;

    let frozen = Arc::new(AtomicBool::new(false));

    links
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Link {
            client: client.try_clone()?,
            broker: broker.try_clone()?,
            frozen: Arc::clone(&frozen),
        });

    for (from, to) in [(client.try_clone()?, broker.try_clone()?), (broker, client)] {
        let frozen = Arc::clone(&frozen);

        std::thread::spawn(move || {
            let _ = copy(&from, &to, &frozen);

            // Also when it's closed by one of the sides, but it's not known if the network is lost
            if !frozen.load(Ordering::Acquire) {
                let _ = from.shutdown(Shutdown::Both);
                let _ = to.shutdown(Shutdown::Both);
            }
        });
    }

    Ok(())
}

/// Copies the bytes until the end, discarding them while it's frozen.
fn copy(mut from: &TcpStream, mut to: &TcpStream, frozen: &AtomicBool) -> io::Result<()> {
    let mut buf = [0; 8 * 1024];

    loop {
        let read = from.read(&mut buf)?;

        if read == 0 {
            return Ok(());
        }

        if !frozen.load(Ordering::Acquire) {
            to.write_all(&buf[..read])?;
        }
    }
}
