//! PUBLISH packets received from the Server.

use mcutt_core::bytes::{Error, ErrorKind};
use mcutt_packets::v3::publish::PublishAck;

/// Acknowledgement for the last PUBLISH received, to be sent by the application.
///
/// There is only one, so the acknowledgements are sent in the order the PUBLISH packets were
/// received [MQTT-4.6.0-2] [MQTT-4.6.0-3].
#[derive(Debug, Default)]
pub(crate) struct PendingAck(Option<PublishAck>);

impl PendingAck {
    pub(crate) fn set(&mut self, ack: PublishAck) {
        self.0 = Some(ack);
    }

    /// Checks that another packet can be received.
    ///
    /// # Errors
    ///
    /// If the last PUBLISH was not acknowledged.
    pub(crate) fn ensure_acked(&self) -> Result<(), Error> {
        if self.0.is_some() {
            return Err(Error::new(
                ErrorKind::Invalid,
                "the PUBLISH received must be acknowledged first",
            ));
        }

        Ok(())
    }

    /// Checks that the acknowledgement is for the last PUBLISH.
    ///
    /// # Errors
    ///
    /// If it's for another packet, or it was already sent.
    pub(crate) fn ensure_matches(&self, ack: PublishAck) -> Result<(), Error> {
        if self.0 != Some(ack) {
            return Err(Error::new(
                ErrorKind::Invalid,
                "acknowledgement doesn't match the PUBLISH received",
            ));
        }

        Ok(())
    }

    /// Marks the PUBLISH as acknowledged.
    pub(crate) fn clear(&mut self) {
        self.0 = None;
    }
}
