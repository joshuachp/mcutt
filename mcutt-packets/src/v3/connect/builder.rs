//! Builder for the [`Connect`](super::Connect) packet.

use core::fmt::Debug;

use crate::v3::Qos;
use mcutt_core::bytes::{Error, Input};

use super::{ClientId, ConnectFlags, KeepAlive};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Will<'a> {
    pub(crate) topic: &'a str,
    pub(crate) message: &'a [u8],
}

/// Only the length of the message is logged.
#[cfg(feature = "defmt")]
impl defmt::Format for Will<'_> {
    fn format(&self, f: defmt::Formatter<'_>) {
        defmt::write!(
            f,
            "Will {{ topic: {=str}, message: {=usize} bytes }}",
            self.topic,
            self.message.len()
        );
    }
}

/// Constructs a connect packet
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ConnectBuilder<'b> {
    pub(crate) client_id: &'b str,
    pub(crate) flags: ConnectFlags,
    pub(crate) keepalive: KeepAlive,
    pub(crate) will: Option<Will<'b>>,
    pub(crate) username: Option<&'b str>,
    pub(crate) password: Option<&'b [u8]>,
}

/// The password is not printed.
impl Debug for ConnectBuilder<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Self {
            client_id,
            flags,
            keepalive,
            will,
            username,
            password,
        } = self;

        f.debug_struct("ConnectBuilder")
            .field("client_id", client_id)
            .field("flags", flags)
            .field("keepalive", keepalive)
            .field("will", will)
            .field("username", username)
            .field("password", &password.map(|_| "..."))
            .finish()
    }
}

/// The password is not logged.
#[cfg(feature = "defmt")]
impl defmt::Format for ConnectBuilder<'_> {
    fn format(&self, f: defmt::Formatter<'_>) {
        let Self {
            client_id,
            flags,
            keepalive,
            will,
            username,
            password,
        } = self;

        defmt::write!(
            f,
            "ConnectBuilder {{ client_id: {}, flags: {}, keepalive: {}, will: {}, username: {}, password: {} }}",
            client_id,
            flags,
            keepalive,
            will,
            username,
            password.map(|_| "...")
        );
    }
}

impl<'b> ConnectBuilder<'b> {
    /// Creates the builder from the given client id.
    pub fn create(client_id: &'b str) -> Result<Self, Error> {
        ClientId::validate_value(client_id)?;

        Ok(Self {
            client_id,
            flags: ConnectFlags::empty(),
            keepalive: KeepAlive::default(),
            will: None,
            username: None,
            password: None,
        })
    }

    /// Creates a builder with an empty client id.
    ///
    /// This will set the clean-session to true
    pub fn with_empty_client_id() -> Self {
        let this = Self {
            client_id: "",
            flags: ConnectFlags::empty(),
            will: None,
            username: None,
            password: None,
            keepalive: KeepAlive::default(),
        };

        this.clean_session()
    }

    /// Create a new builder without checking for a valid client ID.
    pub fn new_unchecked(client_id: &'b str) -> Self {
        Self {
            client_id,
            flags: ConnectFlags::empty(),
            will: None,
            username: None,
            password: None,
            keepalive: KeepAlive::default(),
        }
    }

    /// Returns the client id.
    #[must_use]
    pub fn client_id(&self) -> &'b str {
        self.client_id
    }

    /// Sets the clean session flag for the connection.
    ///
    /// It's used to control the lifetime of the session state in the broker. Calling this function
    /// will set the clean session flag and session must be discarded for the broker.
    pub fn clean_session(mut self) -> Self {
        self.flags |= ConnectFlags::CLEAN_SESSION;

        self
    }

    /// Returns `true` if the clean session flag is set.
    #[must_use]
    pub fn is_clean_session(&self) -> bool {
        self.flags.contains(ConnectFlags::CLEAN_SESSION)
    }

    /// Sets the keep alive for the connection.
    ///
    /// It's the longest interval between two packets sent by the client, that sends a PINGREQ when
    /// needed. The clients also use it to detect a dead connection: it's lost if nothing is received
    /// for a whole keep alive after a PINGREQ, so at most after about twice this value.
    ///
    /// It should be longer than the time to send the data buffered by the operating system, since
    /// the PINGREQ is sent after it. With `0` it's disabled, and a dead connection is not detected.
    pub fn keepalive(mut self, keepalive: KeepAlive) -> Self {
        self.keepalive = keepalive;

        self
    }

    /// Returns the keep alive of the connection
    #[must_use]
    pub fn get_keepalive(&self) -> KeepAlive {
        self.keepalive
    }

    /// Sets the will for the connection.
    ///
    /// If the client is disconnected for a network failure, the keep alive expires, protocol error, or the
    /// connection is closed without a DISCONNECT packet. The Server will publish the will message
    /// on the specified topic.
    pub fn will(&mut self, topic: &'b str, message: &'b [u8], qos: Qos, retain: bool) -> &mut Self {
        self.will = Some(Will { topic, message });

        self.flags |= ConnectFlags::WILL_FLAG;

        self.flags &= ConnectFlags::WILL_QOS_RESET;
        match qos {
            Qos::AtMostOnce => {}
            Qos::AtLeastOnce => self.flags |= ConnectFlags::WILL_QOS_1,
            Qos::ExactlyOnce => self.flags |= ConnectFlags::WILL_QOS_2,
        };

        self.flags.set(ConnectFlags::WILL_RETAIN, retain);

        self
    }

    /// Username to authenticate the connection, without a password.
    pub fn username(&mut self, username: &'b str) -> &mut Self {
        self.flags |= ConnectFlags::USERNAME;
        self.flags.remove(ConnectFlags::PASSWORD);

        self.username = Some(username);
        self.password = None;

        self
    }

    /// Username and password to authenticate the connection.
    pub fn username_password(&mut self, username: &'b str, password: &'b [u8]) -> &mut Self {
        self.flags |= ConnectFlags::USERNAME | ConnectFlags::PASSWORD;

        self.username = Some(username);
        self.password = Some(password);

        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_set_clean_session_on_empty() {
        let conn = ConnectBuilder::with_empty_client_id();

        assert!(conn.flags.contains(ConnectFlags::CLEAN_SESSION));
    }

    #[test]
    fn username_removes_the_password() {
        let mut conn = ConnectBuilder::new_unchecked("id");
        conn.username_password("user", b"secret").username("other");

        let mut exp = ConnectBuilder::new_unchecked("id");
        exp.username("other");

        assert_eq!(conn, exp);
    }

    #[test]
    fn debug_hides_the_password() {
        let mut conn = ConnectBuilder::new_unchecked("id");
        conn.username_password("user", b"secret");

        let debug = std::format!("{conn:?}");

        assert!(debug.contains("user"), "{debug}");
        assert!(debug.contains(r#"password: Some("...")"#), "{debug}");
    }
}
