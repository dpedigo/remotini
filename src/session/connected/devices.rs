//! Keeping the microphone and camera of one connection in line with what the UI asked for, and
//! writing their channels' data. The links themselves are in [`devices::links`].
//!
//! [`devices::links`]: crate::session::devices::links

use ironrdp::svc::SvcMessage;
use tokio::time::Instant;

use super::Session;
use crate::session::DeviceKind;
use crate::session::devices::links::watch_devices;

impl Session<'_> {
    /// Makes the microphone and camera what the UI asked for, as far as this connection offers them.
    /// Nothing here waits for a device: opening and closing happens in the background.
    pub(super) async fn sync_capture(&mut self) -> anyhow::Result<()> {
        self.capture.subscribe(Instant::now(), watch_devices);
        if let Some(microphone) = &self.capture.microphone {
            microphone.apply(self.desired.capture(DeviceKind::Microphone));
        }
        let Some(camera) = &mut self.capture.camera else {
            return Ok(());
        };
        let messages = camera.reconcile(self.desired.capture(DeviceKind::Camera), &mut self.stage);
        self.send_uplink(messages).await
    }

    /// Writes messages for a dynamic channel. Dropped while disconnecting.
    pub(super) async fn send_uplink(&mut self, messages: Vec<SvcMessage>) -> anyhow::Result<()> {
        if messages.is_empty() || self.closing.is_some() {
            return Ok(());
        }
        match self.stage.encode_dvc_messages(messages) {
            Ok(bytes) => self.write(&bytes).await,
            Err(error) => {
                tracing::warn!(%error, "dropping microphone or camera data that could not be encoded");
                Ok(())
            }
        }
    }
}
