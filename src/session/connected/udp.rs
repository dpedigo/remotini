//! The reliable UDP tunnel of a live connection: its data, requests to open it, and its loss. The
//! bootstrap and the tunnel's state are in [`session::udp`].
//!
//! [`session::udp`]: crate::session::udp

use anyhow::Context as _;
use ironrdp::connector::MultitransportResult;
use ironrdp::dvc::pdu::SoftSyncTunnelType;
use ironrdp::pdu::rdp::multitransport::{MultitransportRequestPdu, MultitransportResponsePdu};
use ironrdp::svc::SvcMessage;

use super::{Flow, Session, processing_failed, updates_graphics};
use crate::session::reconnect::error_chain;
use crate::session::udp::{self, BootstrapDone};

impl Session<'_> {
    /// Handles one frame from the reliable UDP tunnel, or its close.
    pub(super) async fn on_udp_payload(
        &mut self,
        payload: Option<Vec<u8>>,
    ) -> anyhow::Result<Flow> {
        let Some(payload) = payload else {
            self.on_udp_loss("the UDP tunnel closed".to_owned())?;
            return Ok(Flow::Continue);
        };
        if payload.is_empty() {
            return Ok(Flow::Continue);
        }
        if !self.stage.reliable_udp_dvc_tunnel_in_use() {
            // The server can send on UDP right after its Soft-Sync request, before that request
            // arrives over TCP. Keep this frame and stop reading the tunnel until the switch.
            self.udp.pending_payload = Some(payload);
            return Ok(Flow::Continue);
        }
        let started = std::time::Instant::now();
        let processed = self.stage.process_dvc_tunnel(
            &mut self.desktop.image,
            SoftSyncTunnelType::RELIABLE_UDP,
            &payload,
        );
        let elapsed = started.elapsed();
        let graphics = processed
            .as_ref()
            .is_ok_and(|(_, outputs)| updates_graphics(outputs));
        self.stats.record_channel(&payload, elapsed, graphics);
        let (batch, outputs) = processed.map_err(|error| {
            processing_failed(
                anyhow::Error::new(error).context("Processing data from the UDP tunnel failed"),
            )
        })?;
        self.follow_graphics_reset();
        self.send_udp_messages(batch.into_messages()).await?;
        self.finish_processing(outputs, graphics, true).await
    }

    /// Finishes a background UDP bootstrap and answers its multitransport request.
    pub(super) async fn on_udp_bootstrapped(&mut self, done: BootstrapDone) -> anyhow::Result<()> {
        match done.result {
            Ok(transport) => {
                self.send_multitransport_response(done.request_id, MultitransportResult::Success)
                    .await?;
                if self.closing.is_some() {
                    return Ok(());
                }
                if let Err(error) = self.stage.enable_reliable_udp_dvc_tunnel() {
                    tracing::warn!(%error, "could not enable the UDP dynamic channel tunnel; falling back to TCP");
                    udp::mark_unavailable(self.udp_unavailable);
                    return Ok(());
                }
                self.udp.transport = Some(transport);
                tracing::info!(
                    protocol = udp::protocol_name(done.protocol),
                    "UDP transport active"
                );
            }
            Err(error) => {
                tracing::warn!(
                    protocol = udp::protocol_name(done.protocol),
                    %error,
                    "UDP transport failed; falling back to TCP"
                );
                udp::mark_unavailable(self.udp_unavailable);
                self.send_multitransport_response(
                    done.request_id,
                    MultitransportResult::Failure(MultitransportResponsePdu::E_ABORT),
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Answers one Initiate Multitransport Request that arrives after the connection is live.
    pub(super) async fn on_multitransport_request(
        &mut self,
        request: MultitransportRequestPdu,
    ) -> anyhow::Result<()> {
        match self.udp.triage(&request, self.soft_sync) {
            Some(config) if self.udp.pending_bootstrap.is_none() => {
                self.udp.pending_bootstrap = Some(udp::PendingBootstrap::spawn(request, config));
                return Ok(());
            }
            Some(_) => {
                tracing::debug!(
                    "a UDP bootstrap is already in progress; declining another request"
                );
            }
            None => {}
        }
        self.send_multitransport_response(
            request.request_id,
            MultitransportResult::Failure(MultitransportResponsePdu::E_ABORT),
        )
        .await
    }

    async fn send_multitransport_response(
        &mut self,
        request_id: u32,
        result: MultitransportResult,
    ) -> anyhow::Result<()> {
        let Some(response) = result.response_pdu(request_id, self.soft_sync) else {
            return Ok(());
        };
        let frame = self
            .stage
            .encode_multitransport_response(&response)
            .context("Encoding the multitransport response failed")?;
        self.write(&frame).await
    }

    /// Drops a dead UDP tunnel and turns UDP off for the session. Before Soft-Sync the connection
    /// keeps running on TCP; after Soft-Sync moved channels to UDP it fails with [`udp::UdpFailed`],
    /// so it is re-established on TCP.
    fn on_udp_loss(&mut self, reason: String) -> anyhow::Result<()> {
        let had_transport = self.udp.transport.take().is_some();
        if self.closing.is_some() {
            self.stats.set_udp(false);
            return Ok(());
        }
        let moved = self.stage.reliable_udp_dvc_tunnel_in_use();
        if !had_transport && !moved {
            return Ok(());
        }
        self.stats.set_udp(false);
        self.udp.pending_payload = None;
        udp::mark_unavailable(self.udp_unavailable);
        if moved {
            return Err(anyhow::Error::new(udp::UdpFailed(reason)));
        }
        tracing::warn!(%reason, "UDP transport closed; falling back to TCP");
        if let Err(error) = self.stage.disable_reliable_udp_dvc_tunnel() {
            tracing::debug!(%error, "could not disable the UDP dynamic channel tunnel");
        }
        Ok(())
    }

    /// Writes messages of dynamic channel `channel_id` over the transport Soft-Sync selected for
    /// it. Returns false if they could not be encoded, which drops them all.
    pub(super) async fn send_dvc(
        &mut self,
        channel_id: u32,
        messages: Vec<SvcMessage>,
    ) -> anyhow::Result<bool> {
        if self.stage.dvc_tunnel_for_channel(channel_id) == Some(SoftSyncTunnelType::RELIABLE_UDP) {
            let payloads: Result<Vec<_>, _> = messages
                .iter()
                .map(SvcMessage::encode_unframed_pdu)
                .collect();
            match payloads {
                Ok(payloads) => {
                    for payload in payloads {
                        self.send_udp(payload).await?;
                    }
                    return Ok(true);
                }
                Err(error) => {
                    tracing::warn!(%error, channel_id, "dropping dynamic channel data that could not be encoded");
                }
            }
        } else {
            match self.stage.encode_dvc_messages(messages) {
                Ok(bytes) => {
                    self.write(&bytes).await?;
                    return Ok(true);
                }
                Err(error) => {
                    tracing::warn!(%error, channel_id, "dropping dynamic channel data that could not be encoded");
                }
            }
        }
        Ok(false)
    }

    /// Sends the answers to data from the UDP tunnel back over it.
    async fn send_udp_messages(&mut self, messages: Vec<SvcMessage>) -> anyhow::Result<()> {
        for message in messages {
            let payload = message
                .encode_unframed_pdu()
                .context("Encoding a tunneled dynamic channel message failed")?;
            self.send_udp(payload).await?;
        }
        Ok(())
    }

    /// Sends one higher-layer frame over the UDP tunnel.
    async fn send_udp(&mut self, payload: Vec<u8>) -> anyhow::Result<()> {
        let reason = match self.udp.transport.as_ref() {
            Some(transport) => match transport.send(payload).await {
                Ok(()) => return Ok(()),
                Err(error) => format!("sending over UDP failed: {}", error_chain(&error)),
            },
            None => "the UDP tunnel is unavailable".to_owned(),
        };
        self.on_udp_loss(reason)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use ironrdp::core::encode_vec;
    use ironrdp::dvc::DrdynvcClient;
    use ironrdp::dvc::pdu::{
        DataPdu, DrdynvcDataPdu, DrdynvcServerPdu, SoftSyncChannelList, SoftSyncRequestPdu,
    };
    use ironrdp::pdu::mcs::SendDataIndication;
    use ironrdp::pdu::x224::X224;
    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::session::connect::Connected;
    use crate::session::reconnect::Carryover;
    use crate::session::udp::UdpState;
    use crate::session::{SessionCommand, SessionEnd, SharedFrame};

    /// A dynamic channel the client never opened: data for it fails to process.
    const UNKNOWN_CHANNEL: u32 = 7;

    /// The server's Soft-Sync request to move to reliable UDP, framed for TCP.
    fn soft_sync_request() -> Vec<u8> {
        let request = DrdynvcServerPdu::SoftSyncRequest(SoftSyncRequestPdu::new(vec![
            SoftSyncChannelList::new(SoftSyncTunnelType::RELIABLE_UDP, vec![UNKNOWN_CHANNEL]),
        ]));
        let request = encode_vec(&request).unwrap();
        // CHANNEL_PDU_HEADER (MS-RDPBCGR 2.2.6.1.1): the length, then CHANNEL_FLAG_FIRST | LAST.
        let mut user_data = u32::try_from(request.len()).unwrap().to_le_bytes().to_vec();
        user_data.extend(3u32.to_le_bytes());
        user_data.extend(request);
        encode_vec(&X224(SendDataIndication {
            initiator_id: 1002,
            channel_id: Connected::TEST_DRDYNVC_CHANNEL,
            user_data: user_data.into(),
        }))
        .unwrap()
    }

    /// Runs a session that receives a bad frame over UDP once Soft-Sync moved to it, with
    /// `commands` queued. `None`: the frame did not end it.
    async fn run_with_a_bad_frame(
        commands: Vec<SessionCommand>,
    ) -> Option<anyhow::Result<SessionEnd>> {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        server.write_all(&soft_sync_request()).await.unwrap();
        let mut drdynvc = DrdynvcClient::new();
        drdynvc.enable_soft_sync_tunnel(SoftSyncTunnelType::RELIABLE_UDP);
        let mut udp = UdpState::new(None);
        udp.pending_payload = Some(
            encode_vec(&DrdynvcServerPdu::Data(DrdynvcDataPdu::Data(DataPdu::new(
                UNKNOWN_CHANNEL,
                vec![1, 2, 3],
            ))))
            .unwrap(),
        );
        let connected = Connected::for_tests(Box::new(client), drdynvc, udp);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        for command in commands {
            sender.send(command).unwrap();
        }
        let (events, _events) = async_channel::unbounded();
        let frame = Arc::new(SharedFrame::default());
        let mut carry = Carryover::default();
        // Shorter than `SHUTDOWN_GRACE`, which would end the session without the frame.
        tokio::time::timeout(
            Duration::from_secs(1),
            super::super::run(
                connected,
                &mut None,
                &mut receiver,
                &mut carry,
                &events,
                &frame,
            ),
        )
        .await
        .ok()
    }

    #[tokio::test]
    async fn a_bad_udp_frame_fails_the_session() {
        let error = run_with_a_bad_frame(vec![]).await.unwrap().unwrap_err();
        assert!(format!("{error:#}").contains("Processing data from the UDP tunnel failed"));
    }

    #[tokio::test]
    async fn a_bad_udp_frame_while_disconnecting_is_a_normal_end() {
        let end = run_with_a_bad_frame(vec![SessionCommand::Disconnect]).await;
        assert!(matches!(end, Some(Ok(SessionEnd::Disconnected))), "{end:?}");
    }
}
