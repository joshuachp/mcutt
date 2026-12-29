//! Settings of the CONNECT packet.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Debug;

use mcutt_core::bytes::Error;
use mcutt_packets::v3::Qos;
use mcutt_packets::v3::connect::KeepAlive;
use mcutt_packets::v3::connect::builder::ConnectBuilder;

use crate::BrokerUrl;
use crate::macros::warning;

/// Message published by the Server if the Client is disconnected for an error.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Will {
    topic: String,
    message: Vec<u8>,
    qos: Qos,
    retain: bool,
}

/// Credentials of the client, a password can't be sent without the username.
#[derive(Clone, PartialEq, Eq)]
struct Credentials {
    username: String,
    password: Option<Vec<u8>>,
}

impl Debug for Credentials {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Self { username, password } = self;

        f.debug_struct("Credentials")
            .field("username", username)
            .field("password", &password.as_ref().map(|_| "..."))
            .finish()
    }
}

/// Settings used by a client for each CONNECT it sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectSettings {
    client_id: String,
    clean_session: bool,
    keep_alive: KeepAlive,
    will: Option<Will>,
    credentials: Option<Credentials>,
}

impl ConnectSettings {
    /// Creates the default settings for a client id.
    #[must_use]
    pub fn new(client_id: String) -> Self {
        Self {
            client_id,
            clean_session: false,
            keep_alive: KeepAlive::default(),
            will: None,
            credentials: None,
        }
    }

    /// Sets the clean session flag.
    pub fn set_clean_session(&mut self) {
        self.clean_session = true;
    }

    /// Sets the keep alive.
    pub fn set_keep_alive(&mut self, keep_alive: KeepAlive) {
        self.keep_alive = keep_alive;
    }

    /// Sets the will.
    pub fn set_will(&mut self, topic: String, message: Vec<u8>, qos: Qos, retain: bool) {
        self.will = Some(Will {
            topic,
            message,
            qos,
            retain,
        });
    }

    /// Sets the credentials, replacing the previous ones.
    pub fn set_credentials(&mut self, username: String, password: Option<Vec<u8>>) {
        self.credentials = Some(Credentials { username, password });
    }

    /// Logs a warning if the URL has some credentials, but the client will not send any.
    pub fn warn_unused_credentials(&self, broker: &BrokerUrl) {
        if broker.username().is_some() && self.credentials.is_none() {
            warning!(
                [],
                "the credentials of the URL are not used, set them in the builder of the client",
                ""
            );
        }
    }

    /// Returns the packet to send.
    ///
    /// # Errors
    ///
    /// If the client id is not valid. The other values are validated when the packet is encoded.
    pub fn packet(&self) -> Result<ConnectBuilder<'_>, Error> {
        let mut connect = ConnectBuilder::create(&self.client_id)?.keepalive(self.keep_alive);

        if self.clean_session {
            connect = connect.clean_session();
        }
        if let Some(will) = &self.will {
            connect.will(&will.topic, &will.message, will.qos, will.retain);
        }
        if let Some(Credentials { username, password }) = &self.credentials {
            match password {
                Some(password) => connect.username_password(username, password),
                None => connect.username(username),
            };
        }

        Ok(connect)
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use std::format;

    use super::*;

    #[test]
    fn packet_has_all_the_settings() {
        let mut settings = ConnectSettings::new("id".into());
        assert_eq!(
            settings.packet().unwrap(),
            ConnectBuilder::create("id").unwrap()
        );

        settings.set_clean_session();
        settings.set_keep_alive(KeepAlive::from(5));
        settings.set_will("a/b".into(), b"bye".into(), Qos::ExactlyOnce, true);
        settings.set_credentials("user".into(), Some(b"pass".into()));

        let mut exp = ConnectBuilder::create("id")
            .unwrap()
            .clean_session()
            .keepalive(KeepAlive::from(5));
        exp.will("a/b", b"bye", Qos::ExactlyOnce, true)
            .username_password("user", b"pass");
        assert_eq!(settings.packet().unwrap(), exp);
    }

    #[test]
    fn username_replaces_the_password() {
        let mut settings = ConnectSettings::new("id".into());
        settings.set_credentials("user".into(), Some(b"pass".into()));
        settings.set_credentials("other".into(), None);

        let mut exp = ConnectBuilder::create("id").unwrap();
        exp.username("other");
        assert_eq!(settings.packet().unwrap(), exp);
    }

    #[test]
    fn debug_hides_the_password() {
        let mut settings = ConnectSettings::new("id".into());
        settings.set_credentials("user".into(), Some(b"secret".into()));

        assert!(format!("{settings:?}").contains(r#"password: Some("...")"#));
    }
}
