//! State of the Network Connection.

use mcutt_core::bytes::{Error, ErrorKind};

/// State of the MQTT connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum State {
    /// The CONNECT was not sent yet.
    Init,
    /// Waiting for the Server to accept the CONNECT.
    Connecting,
    /// The Server accepted the CONNECT.
    Connected,
    /// The Network Connection was lost, or the Server refused it. The Client can reconnect.
    Lost,
    /// The Network Connection was closed by the application, it's final.
    Closed,
}

impl State {
    /// Checks that the CONNECT was accepted and the connection is still open.
    ///
    /// # Errors
    ///
    /// If a packet can't be sent in this state.
    pub fn ensure_connected(self) -> Result<(), Error> {
        match self {
            State::Connected => Ok(()),
            // The first packet MUST be a CONNECT [MQTT-3.1.0-1]
            State::Init => Err(Error::new(ErrorKind::Invalid, "CONNECT not sent")),
            State::Connecting | State::Lost | State::Closed => Err(closed_error()),
        }
    }

    /// Checks that a PUBLISH with QoS 1 or 2 can be sent, or stored until the Client reconnects.
    ///
    /// # Errors
    ///
    /// If the Client never connected, or the application closed the connection.
    pub fn ensure_can_publish(self) -> Result<(), Error> {
        match self {
            State::Init | State::Closed => self.ensure_connected(),
            State::Connecting | State::Connected | State::Lost => Ok(()),
        }
    }

    /// Checks that the Client can open a new Network Connection.
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::Closed`] if the application closed the connection. Otherwise if the
    /// connection is still open.
    pub fn ensure_can_connect(self) -> Result<(), Error> {
        match self {
            State::Init | State::Lost => Ok(()),
            State::Closed => Err(closed_error()),
            State::Connecting | State::Connected => {
                Err(Error::new(ErrorKind::Invalid, "still connected"))
            }
        }
    }

    /// Returns `true` if the Network Connection is open.
    #[must_use]
    pub fn is_open(self) -> bool {
        matches!(self, State::Connecting | State::Connected)
    }
}

/// Error for an operation on a closed connection.
#[must_use]
pub fn closed_error() -> Error {
    Error::new(ErrorKind::Closed, "connection")
}

/// State of the current Network Connection.
///
/// Each transition returns the new value, the client must replace the current one with it while
/// holding the same lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Status {
    state: State,
    /// Changed by every new Network Connection.
    epoch: u64,
}

impl Status {
    /// Returns the status of a client that never connected.
    #[expect(clippy::new_without_default, reason = "it's only the initial state")]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: State::Init,
            epoch: 0,
        }
    }

    /// Returns the current state.
    #[must_use]
    pub const fn state(self) -> State {
        self.state
    }

    /// Returns the identifier of the Network Connection.
    ///
    /// Who was using the previous one must not use, or close, the new one.
    #[must_use]
    pub const fn epoch(self) -> u64 {
        self.epoch
    }

    /// Checks that the Network Connection is the expected one and it's open.
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::Closed`] if it's not.
    pub fn ensure_open(self, epoch: u64) -> Result<(), Error> {
        if self.epoch == epoch && self.state.is_open() {
            Ok(())
        } else {
            Err(closed_error())
        }
    }

    /// Starts a new Network Connection, with the next epoch.
    ///
    /// # Errors
    ///
    /// See [`State::ensure_can_connect`].
    pub fn start(self) -> Result<Self, Error> {
        self.state.ensure_can_connect()?;

        Ok(Self {
            state: State::Connecting,
            epoch: self.epoch + 1,
        })
    }

    /// The Server accepted the CONNECT.
    ///
    /// # Errors
    ///
    /// With [`ErrorKind::Closed`] if the Network Connection is not waiting for it, or it's another
    /// one.
    pub fn accept(self, epoch: u64) -> Result<Self, Error> {
        if self.epoch != epoch || self.state != State::Connecting {
            return Err(closed_error());
        }

        Ok(self.with_state(State::Connected))
    }

    /// The Network Connection failed, the Client can reconnect.
    ///
    /// It's [`None`] if it's already closed, or replaced by a new one.
    #[must_use]
    pub fn lose(self, epoch: u64) -> Option<Self> {
        self.ensure_open(epoch)
            .is_ok()
            .then(|| self.with_state(State::Lost))
    }

    /// The application closed the connection, the Client can't reconnect.
    ///
    /// It's [`None`] if it's already closed.
    #[must_use]
    pub fn close(self) -> Option<Self> {
        (self.state != State::Closed).then(|| self.with_state(State::Closed))
    }

    const fn with_state(self, state: State) -> Self {
        Self { state, ..self }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    const EPOCH: u64 = 3;

    fn status(state: State) -> Status {
        Status {
            state,
            epoch: EPOCH,
        }
    }

    #[test]
    fn transitions_from_every_state() {
        use State::{Closed, Connected, Connecting, Init, Lost};

        assert_eq!((Status::new().state(), Status::new().epoch()), (Init, 0));

        // State, then the ones after `start`, `accept`, `lose` and `close`
        for (state, start, accept, lose, close) in [
            (Init, Some(Connecting), None, None, Some(Closed)),
            (Connecting, None, Some(Connected), Some(Lost), Some(Closed)),
            (Connected, None, None, Some(Lost), Some(Closed)),
            (Lost, Some(Connecting), None, None, Some(Closed)),
            (Closed, None, None, None, None),
        ] {
            let current = status(state);

            let started = start.map(|state| Status {
                state,
                epoch: EPOCH + 1,
            });
            assert_eq!(current.start().ok(), started, "{state:?}");
            assert_eq!(current.accept(EPOCH).ok(), accept.map(status), "{state:?}");
            assert_eq!(current.lose(EPOCH), lose.map(status), "{state:?}");
            assert_eq!(current.close(), close.map(status), "{state:?}");
        }
    }

    #[test]
    fn other_connections_are_ignored() {
        for epoch in [EPOCH - 1, EPOCH + 1] {
            for state in [State::Connecting, State::Connected] {
                let current = status(state);

                assert_eq!(current.lose(epoch), None);
                let err = current.ensure_open(epoch).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::Closed);
            }

            let err = status(State::Connecting).accept(epoch).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Closed);
        }
    }

    #[test]
    fn checks_of_every_state() {
        use ErrorKind::{Closed, Invalid};

        // Errors to send, to publish and to connect
        for (state, send, publish, connect, open) in [
            (State::Init, Some(Invalid), Some(Invalid), None, false),
            (State::Connecting, Some(Closed), None, Some(Invalid), true),
            (State::Connected, None, None, Some(Invalid), true),
            (State::Lost, Some(Closed), None, None, false),
            (
                State::Closed,
                Some(Closed),
                Some(Closed),
                Some(Closed),
                false,
            ),
        ] {
            let kind = |res: Result<(), Error>| res.err().map(|err| err.kind());

            assert_eq!(kind(state.ensure_connected()), send, "{state:?}");
            assert_eq!(kind(state.ensure_can_publish()), publish, "{state:?}");
            assert_eq!(kind(state.ensure_can_connect()), connect, "{state:?}");
            assert_eq!(state.is_open(), open, "{state:?}");
            assert_eq!(status(state).ensure_open(EPOCH).is_ok(), open, "{state:?}");
        }
    }
}
