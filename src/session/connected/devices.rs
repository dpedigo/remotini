//! Keeping the microphone and camera of one connection in line with what the UI asked for, and
//! writing their channels' data. The links themselves are in [`devices::links`].
//!
//! [`devices::links`]: crate::session::devices::links

use ironrdp::core::decode;
use ironrdp::dvc::pdu::{DrdynvcClientPdu, SoftSyncTunnelType};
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
        if !self.stage.reliable_udp_dvc_tunnel_in_use() {
            return self.write_uplink_tcp(messages).await;
        }
        let mut tcp = Vec::new();
        for message in messages {
            let payload = match message.encode_unframed_pdu() {
                Ok(payload) => payload,
                Err(error) => {
                    tracing::warn!(%error, "dropping microphone or camera data that could not be encoded");
                    continue;
                }
            };
            let tunneled = dvc_channel(&payload).is_some_and(|channel| {
                self.stage.dvc_tunnel_for_channel(channel) == Some(SoftSyncTunnelType::RELIABLE_UDP)
            });
            if tunneled {
                if !tcp.is_empty() {
                    let tcp = std::mem::take(&mut tcp);
                    self.write_uplink_tcp(tcp).await?;
                }
                self.send_udp(payload).await?;
            } else {
                tcp.push(message);
            }
        }
        if !tcp.is_empty() {
            self.write_uplink_tcp(tcp).await?;
        }
        Ok(())
    }

    async fn write_uplink_tcp(&mut self, messages: Vec<SvcMessage>) -> anyhow::Result<()> {
        match self.stage.encode_dvc_messages(messages) {
            Ok(bytes) => self.write(&bytes).await,
            Err(error) => {
                tracing::warn!(%error, "dropping microphone or camera data that could not be encoded");
                Ok(())
            }
        }
    }
}

/// The dynamic channel an encoded message is addressed to, when it is a DVC data PDU.
fn dvc_channel(payload: &[u8]) -> Option<u32> {
    match decode::<DrdynvcClientPdu>(payload).ok()? {
        DrdynvcClientPdu::Data(data) => Some(data.channel_id()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp::dvc::pdu::DrdynvcDataPdu;

    #[test]
    fn finds_the_dvc_channel_of_a_data_message() {
        let message = SvcMessage::from(DrdynvcDataPdu::Data(ironrdp::dvc::pdu::DataPdu::new(
            7,
            vec![1, 2, 3],
        )));
        let payload = message.encode_unframed_pdu().unwrap();
        assert_eq!(dvc_channel(&payload), Some(7));
        assert_eq!(dvc_channel(&[0u8; 4]), None);
    }
}
