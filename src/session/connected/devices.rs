//! Keeping the microphone and camera of one connection in line with what the UI asked for. The
//! links themselves are in [`devices::links`].
//!
//! [`devices::links`]: crate::session::devices::links

use ironrdp::svc::SvcMessage;
use ironrdp_rdpecam::EnumerationClient;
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
        // Without an open enumeration channel there is nothing to send.
        let Some(enumeration) = self.stage.get_dvc_mut::<EnumerationClient>() else {
            return Ok(());
        };
        let channel_id = enumeration.channel_id();
        self.send_uplink(channel_id, messages).await
    }

    /// Writes what the microphone or camera sends on dynamic channel `channel_id`. Dropped while
    /// disconnecting.
    pub(super) async fn send_uplink(
        &mut self,
        channel_id: u32,
        messages: Vec<SvcMessage>,
    ) -> anyhow::Result<()> {
        if !messages.is_empty() && self.closing.is_none() {
            self.send_dvc(channel_id, messages).await?;
        }
        Ok(())
    }
}
