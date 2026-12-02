//! The Deactivation-Reactivation Sequence (MS-RDPBCGR 1.3.1.3), which a server runs after a resize.

use std::time::Duration;

use anyhow::{Context as _, bail};
use ironrdp::connector::Sequence as _;
use ironrdp::connector::connection_activation::ConnectionActivationState;
use ironrdp::core::WriteBuf;
use ironrdp::pdu::Action;
use ironrdp::session::ActiveStageOutput;
use tokio::time::Instant;

use super::output::OutputState;
use super::{CLOSED_REASON, Commands, Desktop, Flow, REDIRECT_UNSUPPORTED, Reader, Session};
use crate::session::SessionCommand;
use crate::session::reconnect::Absorbed;
use crate::session::reconnect::net_error;

/// How long the server gets to complete a deactivation-reactivation sequence.
const REACTIVATION_TIMEOUT: Duration = Duration::from_secs(15);

/// Whether a PDU belongs to the activation sequence: X.224 data on the I/O channel (or anything that
/// is not channel data at all, which the sequence must see and reject).
fn is_activation_pdu(action: Action, frame: &[u8], io_channel_id: u16) -> bool {
    action == Action::X224
        && ironrdp::pdu::mcs::decode_send_data_indication(frame)
            .map_or(true, |data| data.channel_id == io_channel_id)
}

impl Session<'_> {
    /// Deactivation-Reactivation Sequence (MS-RDPBCGR 1.3.1.3), typically after a resize.
    ///
    /// A disconnect request during the sequence ends the session at once. Input that arrives
    /// meanwhile is sent once the sequence has finished, so a key released during it does not stay
    /// down on the server.
    pub(super) async fn reactivate(
        &mut self,
        reader: &mut Reader,
        commands: &mut Commands,
    ) -> anyhow::Result<Flow> {
        tracing::debug!("running the deactivation-reactivation sequence");
        // The sequence borrows `self`; commands meanwhile go to a copy written back afterwards.
        let mut desired = self.desired.clone();
        let mut latest_request = None;
        let mut deferred = Vec::new();
        let outcome = {
            let sequence = tokio::time::timeout(REACTIVATION_TIMEOUT, self.run_activation(reader));
            tokio::pin!(sequence);
            loop {
                tokio::select! {
                    done = &mut sequence => break done,
                    command = commands.recv() => match command {
                        None | Some(SessionCommand::Disconnect) => {
                            tracing::info!("disconnect requested during reactivation");
                            return Ok(Flow::End(CLOSED_REASON.to_owned()));
                        }
                        Some(command) => match desired.absorb(&command) {
                            Absorbed::Layout(request) => latest_request = Some(request),
                            Absorbed::Noted => {}
                            Absorbed::Unrelated => deferred.push(command),
                        },
                    },
                }
            }
        };
        // Kept even if the sequence failed: a reconnect then asks for the latest layout.
        *self.desired = desired;
        // A transient kind, so a server that stalls here gets a reconnect.
        outcome.map_err(|_| {
            net_error(
                std::io::ErrorKind::TimedOut,
                "Timed out waiting for the server to finish changing the desktop",
            )
        })??;

        let now = Instant::now();
        if let Some(request) = latest_request {
            self.resizer.request(now, request);
        }
        self.desktop_changed(now);
        // The reactivated server sends graphics again; tell it what the UI wants now. Capture
        // commands received meanwhile were noted in `desired`.
        self.reapply_desired().await?;
        tracing::info!(
            width = self.desktop.size.0,
            height = self.desktop.size.1,
            "desktop resized"
        );
        if !deferred.is_empty() {
            tracing::debug!(
                count = deferred.len(),
                "sending input received during reactivation"
            );
        }
        for command in deferred {
            // Only input commands are deferred; sending input yields no Deactivate All.
            if let Flow::End(reason) = self.on_command(command).await? {
                return Ok(Flow::End(reason));
            }
        }
        Ok(Flow::Continue)
    }

    /// Servers keep sending virtual channel data (audio, clipboard, dynamic channels) while they
    /// reactivate, but IronRDP's activation step decodes every PDU as Share Control data and fails on
    /// them. So each PDU is read here and only I/O-channel PDUs go to the sequence; other channels'
    /// data goes to the active stage, which still owns their processors, and graphics for the old
    /// desktop are dropped (the whole desktop is republished afterwards).
    async fn run_activation(&mut self, reader: &mut Reader) -> anyhow::Result<()> {
        let mut activation = self.factory.create();
        let mut buf = WriteBuf::new();
        loop {
            buf.clear();
            let written = if activation.next_pdu_hint().is_some() {
                let (action, frame) = reader
                    .read_pdu()
                    .await
                    .context("Connection lost while the server was changing the desktop")?;
                if !is_activation_pdu(action, &frame, activation.io_channel_id()) {
                    self.process_during_activation(action, &frame, reader)
                        .await?;
                    continue;
                }
                activation.step(&frame, reader.last_read_at(), &mut buf)
            } else {
                activation.step_no_input(&mut buf)
            }
            .context("Reactivating the session failed")?;
            if written.size().is_some() {
                self.write(buf.filled()).await?;
            }
            match activation.connection_activation_state() {
                ConnectionActivationState::Finalized {
                    desktop_size,
                    share_id,
                    input_flags,
                    static_channel_chunk_size,
                    enable_server_pointer,
                    pointer_software_rendering,
                    window_support_level,
                    suppress_output_support,
                    refresh_rect_support,
                    ..
                } => {
                    let applied = self.stage.reactivate(
                        activation.io_channel_id(),
                        activation.user_channel_id(),
                        share_id,
                        enable_server_pointer,
                        pointer_software_rendering,
                        static_channel_chunk_size,
                    );
                    if !applied {
                        bail!("The server proposed an invalid virtual channel chunk size");
                    }
                    self.stage.set_window_support_level(window_support_level);
                    self.desktop = Desktop::new(desktop_size, input_flags);
                    // A reactivated server starts out sending graphics.
                    self.output = OutputState::new(suppress_output_support, refresh_rect_support);
                    return Ok(());
                }
                ConnectionActivationState::Redirected { .. } => bail!(REDIRECT_UNSUPPORTED),
                _ => {}
            }
        }
    }

    /// Handles a non-activation PDU that arrived during reactivation: channel data is processed (and
    /// its replies sent) so channel state stays in sync; anything else is dropped.
    async fn process_during_activation(
        &mut self,
        action: Action,
        frame: &[u8],
        reader: &Reader,
    ) -> anyhow::Result<()> {
        if action == Action::FastPath {
            tracing::trace!("dropping a graphics update received during reactivation");
            return Ok(());
        }
        let outputs = match self.stage.process(
            &mut self.desktop.image,
            action,
            frame,
            reader.last_read_at(),
        ) {
            Ok(outputs) => outputs,
            Err(error) => {
                tracing::debug!(%error, "dropping channel data received during reactivation");
                return Ok(());
            }
        };
        for output in outputs {
            if let ActiveStageOutput::ResponseFrame(bytes) = output {
                self.write(&bytes).await?;
            }
        }
        Ok(())
    }
}
