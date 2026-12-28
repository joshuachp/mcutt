//! TCP proxy for the broker, to close the connections without stopping it.

use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, PoisonError};

use eyre::WrapErr;

use crate::broker_addr;

/// Sockets of the connections accepted.
type Sockets = Arc<Mutex<Vec<TcpStream>>>;

/// Forwards the connections to the broker, until they are closed by [`Proxy::cut`].
///
/// It accepts new connections until the end of the test.
#[derive(Debug)]
pub struct Proxy {
    addr: SocketAddr,
    sockets: Sockets,
}

impl Proxy {
    /// Starts the proxy on a free port of the loopback.
    pub fn start() -> eyre::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").wrap_err("couldn't bind the proxy")?;
        let addr = listener.local_addr()?;
        let sockets = Sockets::default();

        std::thread::spawn({
            let sockets = Arc::clone(&sockets);
            move || {
                for client in listener.incoming() {
                    // The client gets an error, since the socket is closed
                    if let Err(error) = client.and_then(|client| forward(client, &sockets)) {
                        eprintln!("couldn't forward the connection: {error}");
                    }
                }
            }
        });

        Ok(Self { addr, sockets })
    }

    /// Returns the address to connect to.
    pub(crate) fn addr(&self) -> String {
        self.addr.to_string()
    }

    /// Closes all the connections, for both the client and the broker.
    pub fn cut(&self) {
        let mut sockets = self.sockets.lock().unwrap_or_else(PoisonError::into_inner);

        for socket in sockets.drain(..) {
            // It could already be closed
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

/// Copies the bytes between the client and the broker, in both directions.
fn forward(client: TcpStream, sockets: &Mutex<Vec<TcpStream>>) -> io::Result<()> {
    let broker = TcpStream::connect(broker_addr())?;
    client.set_nodelay(true)?;
    broker.set_nodelay(true)?;

    sockets
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend([client.try_clone()?, broker.try_clone()?]);

    for (mut from, mut to) in [(client.try_clone()?, broker.try_clone()?), (broker, client)] {
        std::thread::spawn(move || {
            let _ = io::copy(&mut from, &mut to);

            // Also when it's closed by one of the sides
            let _ = from.shutdown(Shutdown::Both);
            let _ = to.shutdown(Shutdown::Both);
        });
    }

    Ok(())
}
