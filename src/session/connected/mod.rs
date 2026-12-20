//! The loop of a live connection: reads PDUs, decodes into the framebuffer, sends input and
//! resizes. It runs what `connect` produced ([`Connected`]) until the connection ends.
//!
//! Its parts: [`input`] (keys, pointer, idle nudge), [`output`] (Suppress Output, redraws),
//! [`reactivation`] (the desktop changing after a resize), [`devices`] (microphone and camera).

mod devices;
pub(super) mod input;
mod output;
mod reactivation;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use ironrdp::connector::connection_activation::ConnectionActivationFactory;
use ironrdp::connector::{DesktopSize, MultitransportResult};
use ironrdp::dvc::pdu::SoftSyncTunnelType;
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::input::Database;
use ironrdp::pdu::Action;
use ironrdp::pdu::rdp::capability_sets::InputFlags;
use ironrdp::pdu::rdp::multitransport::MultitransportResponsePdu;
use ironrdp::pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp::pdu::rdp::session_info::ServerAutoReconnect;
use ironrdp::rdpdr::Rdpdr;
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{
    ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason,
};
use ironrdp::svc::SvcMessage;
use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_tokio::{FramedWrite as _, TokioFramed, split_tokio_framed};
use smallvec::SmallVec;
use tokio::io::{ReadHalf, WriteHalf};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

use self::input::{IdleNudge, combo_operations, pause_events};
use self::output::OutputState;
use super::clipboard::{self, ClipboardQueue, Outgoing};
use super::connect::{Connected, Stream};
use super::devices::links::{Links, devices_changed};
use super::drives::{self, DriveCompletions};
use super::graphics::fallback::{self, DecodeDrops, DropVerdict, GraphicsFailed};
use super::graphics::framebuffer;
use super::graphics::stats::GraphicsStats;
use super::reconnect::{
    Absorbed, Carryover, Desired, SessionLocked, Wanted, error_chain, net_error, sleep_until,
};
use super::resize::{Request, Resizer};
use super::udp::{self, BootstrapDone, UdpState};
use super::{PointerShape, Rect, SessionCommand, SessionEnd, SessionEvent, SharedFrame};

type Reader = TokioFramed<ReadHalf<Stream>>;
type Writer = TokioFramed<WriteHalf<Stream>>;
type Commands = UnboundedReceiver<SessionCommand>;

const REDIRECT_UNSUPPORTED: &str =
    "The server asked to redirect the connection, which is not supported yet";

/// How long to wait for the server to acknowledge a disconnect before dropping the socket.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// How often clipboard locks and transfers are checked for expiry.
const CLIPBOARD_HOUSEKEEPING: Duration = Duration::from_secs(5);

/// Runs until the session ends and returns how it ended, or the failure.
///
/// The clipboard queue, the command channel and `carry` are borrowed so a reconnect can reuse them:
/// the desired layout and visibility are applied once connected and kept up to date with every
/// layout and visibility command, and the server's auto-reconnect cookie is kept for the next
/// connection. A failure after the user asked to disconnect is a normal end, never a reason to
/// reconnect.
pub(super) async fn run(
    connected: Connected,
    clipboard: &mut Option<ClipboardQueue>,
    commands: &mut Commands,
    carry: &mut Carryover,
    events: &async_channel::Sender<SessionEvent>,
    frame: &Arc<SharedFrame>,
) -> anyhow::Result<SessionEnd> {
    let (mut session, mut reader) = Session::new(connected, events, frame, carry);
    session.announce_connected();
    let result = match session.start().await {
        Ok(()) => session.event_loop(&mut reader, commands, clipboard).await,
        Err(error) => Err(error),
    };
    if let Some(transport) = session.udp.transport.take() {
        let _ = tokio::time::timeout(Duration::from_secs(1), transport.shutdown()).await;
    }
    // The microphone and camera are released as `session` goes.
    match result {
        Err(error) if session.closing.is_some() => {
            tracing::debug!(error = %format!("{error:#}"), "connection failed while disconnecting");
            Ok(SessionEnd::Disconnected)
        }
        other => other,
    }
}

/// Whether `local` is still one of this computer's addresses: binding to an address that is gone
/// fails with `AddrNotAvailable`. Any other failure counts as assigned.
fn address_is_assigned(local: std::net::SocketAddr) -> bool {
    let mut probe = local;
    probe.set_port(0);
    match std::net::UdpSocket::bind(probe) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::AddrNotAvailable,
    }
}

/// What to do after handling one step of the loop.
enum Flow {
    Continue,
    /// The server sent Deactivate All; run the reactivation sequence before reading anything else.
    Reactivate,
    End(SessionEnd),
}

/// One thing the loop woke up for.
enum Step {
    Pdu(std::io::Result<(Action, ironrdp_tokio::bytes::BytesMut)>),
    Command(Option<SessionCommand>),
    ResizeDue,
    /// A message from the OS clipboard; `None` once its queue closed.
    Clipboard(Option<Outgoing>),
    ClipboardHousekeeping,
    /// No input for [`input::IDLE_NUDGE_AFTER`] with `prevent_lock` on.
    IdleNudge,
    /// Microphone or camera data for a dynamic channel.
    Uplink(Vec<SvcMessage>),
    /// A microphone or camera was plugged in or removed, the camera's formats were read, or it is
    /// time to subscribe to device changes again or to read the camera's formats again.
    DevicesChanged,
    /// Shared folders have answers to send.
    DrivesAnswered,
    /// Data from the UDP dynamic channel tunnel; `None` once it closed.
    UdpPayload(Option<Vec<u8>>),
    /// The background UDP bootstrap finished.
    UdpBootstrapped(BootstrapDone),
}

/// Lets queued commands go before the next PDU. Decoding a graphics PDU can take tens of
/// milliseconds, and with PDUs always ready, `select!` picks a waiting key press only every other
/// turn or so. While commands are queued, the TCP and UDP reads sit out, for at most
/// [`Self::LIMIT`] turns in a row so graphics keep flowing under continuous input. Measured under
/// a Progressive animation, this halves the slowest 1% of key delays (13 ms to 7 ms).
#[derive(Default)]
struct InputFirst {
    deferred: u8,
}

impl InputFirst {
    const LIMIT: u8 = 8;

    /// Whether this turn skips the transport reads.
    fn defer_reads(&mut self, commands_queued: bool) -> bool {
        if !commands_queued || self.deferred == Self::LIMIT {
            self.deferred = 0;
            return false;
        }
        self.deferred += 1;
        true
    }
}

/// The negotiated desktop: the decoded image and what depends on the server's capabilities for it.
struct Desktop {
    image: DecodedImage,
    size: (u32, u32),
    /// Whether fast-path input may be sent (some servers drop the connection otherwise).
    fastpath_input: bool,
}

impl Desktop {
    fn new(size: DesktopSize, input_flags: InputFlags) -> Self {
        let fastpath_input =
            input_flags.intersects(InputFlags::FASTPATH_INPUT | InputFlags::FASTPATH_INPUT_2);
        if !fastpath_input {
            tracing::warn!(flags = ?input_flags, "server does not allow fast-path input; input will be dropped");
        }
        Self {
            image: DecodedImage::new(PixelFormat::RgbA32, size.width, size.height),
            size: (u32::from(size.width), u32::from(size.height)),
            fastpath_input,
        }
    }
}

struct Session<'a> {
    stage: ActiveStage,
    desktop: Desktop,
    writer: Writer,
    factory: ConnectionActivationFactory,
    input: Database,
    events: &'a async_channel::Sender<SessionEvent>,
    frame: &'a Arc<SharedFrame>,
    resizer: Resizer,
    /// Set once a graceful disconnect was requested; the loop ends at this deadline at the latest.
    closing: Option<Instant>,
    /// The layout and visibility the UI asked for; owned by the caller so it outlives this connection.
    desired: &'a mut Desired,
    /// The server's latest auto-reconnect cookie, kept by the caller for the next connection.
    auto_reconnect_cookie: &'a mut Option<ServerAutoReconnect>,
    idle: IdleNudge,
    /// A reconnect keeps showing the previous connection's pixels until the first graphics update
    /// arrives (the new image is still empty); `publish_damage` then replaces the frame.
    keep_old_frame: bool,
    /// Logged periodically and when the connection ends.
    stats: GraphicsStats,
    output: OutputState,
    /// A full redraw was already requested after the user signed in on this connection.
    logon_redrawn: bool,
    decode_drops: DecodeDrops,
    /// The local end of the connection, to notice when the network took its address away.
    local_addr: std::net::SocketAddr,
    capture: Links,
    drive_completions: Option<DriveCompletions>,
    /// The I/O channel: data on other channels is not logged when it fails to process.
    io_channel_id: u16,
    /// The reliable UDP tunnel and its bootstrap state.
    udp: UdpState,
    /// See [`Carryover::udp_unavailable`].
    udp_unavailable: &'a mut bool,
    /// Whether both peers negotiated Soft-Sync for multitransport.
    soft_sync: bool,
}

impl<'a> Session<'a> {
    /// The session of a new connection, and the reader for its loop.
    fn new(
        connected: Connected,
        events: &'a async_channel::Sender<SessionEvent>,
        frame: &'a Arc<SharedFrame>,
        carry: &'a mut Carryover,
    ) -> (Self, Reader) {
        let Connected {
            framed,
            result,
            scale_factor,
            plan,
            pipeline,
            local_addr,
            prevent_lock,
            capture,
            udp,
        } = connected;
        let (reader, writer) = split_tokio_framed(framed);
        let soft_sync = result.multitransport_soft_sync();
        let desktop = Desktop::new(result.desktop_size, result.input_flags);
        let output = OutputState::new(result.suppress_output_support, result.refresh_rect_support);
        let mut stage = ActiveStageBuilder {
            static_channels: result.static_channels,
            user_channel_id: result.user_channel_id,
            io_channel_id: result.io_channel_id,
            message_channel_id: result.message_channel_id,
            share_id: result.share_id,
            compression_type: result.compression_type,
            enable_server_pointer: result.enable_server_pointer,
            pointer_software_rendering: result.pointer_software_rendering,
        }
        .build();
        stage.set_window_support_level(result.window_support_level);
        let mut udp = udp;
        if udp.transport.is_some()
            && let Err(error) = stage.enable_reliable_udp_dvc_tunnel()
        {
            tracing::warn!(%error, "could not enable the UDP dynamic channel tunnel; falling back to TCP");
            udp.transport = None;
            udp::mark_unavailable(&mut carry.udp_unavailable);
        }
        let drive_completions = stage
            .get_svc_processor::<Rdpdr>()
            .and_then(drives::completions);

        let session = Self {
            io_channel_id: result.io_channel_id,
            stage,
            desktop,
            writer,
            factory: result.activation_factory,
            input: Database::new(),
            events,
            frame,
            resizer: Resizer::new(scale_factor, plan),
            closing: None,
            desired: &mut carry.desired,
            auto_reconnect_cookie: &mut carry.auto_reconnect_cookie,
            idle: IdleNudge::new(prevent_lock),
            keep_old_frame: false,
            stats: GraphicsStats::new(pipeline),
            output,
            logon_redrawn: false,
            decode_drops: DecodeDrops::default(),
            local_addr,
            capture,
            drive_completions,
            udp,
            udp_unavailable: &mut carry.udp_unavailable,
            soft_sync,
        };
        (session, reader)
    }

    /// What a new connection starts with: all locks off, as the server's lock state is unknown, and
    /// what the UI asked for. A window hidden while connecting is honoured at once.
    async fn start(&mut self) -> anyhow::Result<()> {
        self.apply_sync_locks(false, false, false).await?;
        self.reapply_desired().await
    }

    /// Tells the UI about the new connection and initializes the shared frame.
    ///
    /// On the first connection the frame is replaced at once (full damage, so the first paint has
    /// content). On a reconnect to a desktop of the same size, the old pixels stay until the first
    /// graphics update, so the UI does not flash black while the server repaints.
    fn announce_connected(&mut self) {
        self.emit(SessionEvent::Connected {
            width: self.desktop.size.0,
            height: self.desktop.size.1,
        });
        self.announce_layout();
        if keeps_old_frame(self.frame.size(), self.desktop.size) {
            self.keep_old_frame = true;
        } else {
            self.publish_full_frame();
        }
        if let Some(request) = self.desired.layout.as_ref().and_then(Wanted::to_request) {
            self.resizer.request(Instant::now(), request);
        }
    }

    /// Tells the UI where each monitor sits in the framebuffer: the active plan if the server's desktop
    /// is exactly its bounding box, otherwise one rectangle covering the whole desktop.
    fn announce_layout(&self) {
        let desktop = self.desktop.size;
        let monitors = match self.resizer.applied_plan() {
            Some(plan) if plan.desktop() == desktop => plan.rects().to_vec(),
            Some(plan) => {
                tracing::warn!(
                    requested = ?plan.desktop(),
                    actual = ?desktop,
                    "the server did not apply the requested monitor layout; reporting one monitor"
                );
                vec![whole_desktop(desktop)]
            }
            None => {
                tracing::info!(
                    ?desktop,
                    "no monitor layout in effect; reporting one monitor"
                );
                vec![whole_desktop(desktop)]
            }
        };
        self.emit(SessionEvent::Layout { desktop, monitors });
    }

    async fn event_loop(
        &mut self,
        reader: &mut Reader,
        commands: &mut Commands,
        clipboard: &mut Option<ClipboardQueue>,
    ) -> anyhow::Result<SessionEnd> {
        let mut commands_open = true;
        let mut housekeeping = tokio::time::interval(CLIPBOARD_HOUSEKEEPING);
        housekeeping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut input_first = InputFirst::default();
        loop {
            // No resizes once a disconnect is under way.
            let resize_at = self
                .closing
                .is_none()
                .then(|| self.resizer.deadline())
                .flatten();
            let closing_at = self.closing;
            let nudge_at = self
                .closing
                .is_none()
                .then(|| self.idle.deadline())
                .flatten();
            let resubscribe_at = self.capture.resubscribe_deadline();
            let recheck_at = self.capture.recheck_deadline();
            let pending_udp = if self.udp.pending_payload.is_some()
                && self.stage.reliable_udp_dvc_tunnel_in_use()
            {
                self.udp.pending_payload.take()
            } else {
                None
            };
            let step = if let Some(payload) = pending_udp {
                Step::UdpPayload(Some(payload))
            } else {
                let udp_ready = self.udp.pending_payload.is_none();
                let udp_transport = &mut self.udp.transport;
                let udp_bootstrap = &mut self.udp.pending_bootstrap;
                // While a disconnect is under way, commands are ignored and only the server's
                // answer matters.
                let read = !input_first.defer_reads(self.closing.is_none() && !commands.is_empty());
                tokio::select! {
                    pdu = reader.read_pdu(), if read => Step::Pdu(pdu),
                    command = commands.recv(), if commands_open => Step::Command(command),
                    () = sleep_until(resize_at) => Step::ResizeDue,
                    message = recv_clipboard(clipboard) => Step::Clipboard(message),
                    _ = housekeeping.tick(), if clipboard.is_some() => Step::ClipboardHousekeeping,
                    () = sleep_until(nudge_at) => Step::IdleNudge,
                    messages = self.capture.uplink.recv() => Step::Uplink(messages),
                    () = devices_changed(&mut self.capture.devices_changed) => Step::DevicesChanged,
                    () = notified(&self.capture.recheck) => Step::DevicesChanged,
                    () = notified(&self.drive_completions) => Step::DrivesAnswered,
                    () = sleep_until(resubscribe_at) => Step::DevicesChanged,
                    () = sleep_until(recheck_at) => Step::DevicesChanged,
                    payload = udp::recv(udp_transport, udp_ready), if read => Step::UdpPayload(payload),
                    done = udp::wait_bootstrap(udp_bootstrap) => Step::UdpBootstrapped(done),
                    () = sleep_until(closing_at) => {
                        tracing::info!("server did not acknowledge the disconnect in time; closing");
                        return Ok(SessionEnd::Disconnected);
                    }
                }
            };
            let flow = match step {
                Step::Pdu(pdu) => self.on_pdu(reader, pdu).await?,
                Step::Command(Some(command)) => self.on_command(command).await?,
                Step::Command(None) => {
                    // The UI dropped its handle: treat it as a disconnect request.
                    commands_open = false;
                    self.begin_shutdown().await?
                }
                Step::ResizeDue => self.service_resize().await?,
                Step::Clipboard(Some(message)) if self.closing.is_none() => {
                    let bytes = clipboard::process_message(&mut self.stage, message);
                    self.write(&bytes).await?;
                    Flow::Continue
                }
                Step::Clipboard(Some(_)) => Flow::Continue,
                Step::Clipboard(None) => {
                    tracing::warn!("the clipboard bridge stopped; continuing without clipboard");
                    *clipboard = None;
                    Flow::Continue
                }
                Step::ClipboardHousekeeping => {
                    let bytes = clipboard::drive_timeouts(&mut self.stage);
                    self.write(&bytes).await?;
                    Flow::Continue
                }
                Step::IdleNudge => self.nudge().await?,
                Step::Uplink(messages) => {
                    self.send_uplink(messages).await?;
                    Flow::Continue
                }
                Step::DevicesChanged => {
                    self.sync_capture().await?;
                    Flow::Continue
                }
                Step::DrivesAnswered => {
                    self.send_drive_answers().await?;
                    Flow::Continue
                }
                Step::UdpPayload(payload) => self.on_udp_payload(payload).await?,
                Step::UdpBootstrapped(done) => self.on_udp_bootstrapped(done).await?,
            };
            match flow {
                Flow::Continue => {}
                Flow::End(end) => return Ok(end),
                // After a disconnect request the server may still deactivate; ignore it.
                Flow::Reactivate if self.closing.is_some() => {}
                Flow::Reactivate => {
                    if let Flow::End(end) = self.reactivate(reader, commands).await? {
                        return Ok(end);
                    }
                }
            }
        }
    }

    // ---- server PDUs -------------------------------------------------------------------------

    async fn on_pdu(
        &mut self,
        reader: &Reader,
        pdu: std::io::Result<(Action, ironrdp_tokio::bytes::BytesMut)>,
    ) -> anyhow::Result<Flow> {
        let closing = self.closing.is_some();
        let (action, payload) = match pdu {
            Ok(pdu) => pdu,
            Err(_) if closing => return Ok(Flow::End(SessionEnd::Disconnected)),
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                // Keep the `io::Error` (with a readable message) so a reconnect can recognise the drop.
                return Err(net_error(
                    std::io::ErrorKind::UnexpectedEof,
                    "The remote computer closed the connection unexpectedly",
                ));
            }
            Err(error) => {
                return Err(
                    anyhow::Error::new(error).context("Connection to the remote computer lost")
                );
            }
        };
        let started = std::time::Instant::now();
        let processed = self.stage.process(
            &mut self.desktop.image,
            action,
            &payload,
            reader.last_read_at(),
        );
        let elapsed = started.elapsed();
        let graphics = processed.as_ref().is_ok_and(|outputs| {
            outputs
                .iter()
                .any(|o| matches!(o, ActiveStageOutput::GraphicsUpdate(_)))
        });
        if action == Action::FastPath {
            self.stats.record_fastpath(&payload, elapsed);
        } else {
            self.stats.record_channel(&payload, elapsed, graphics);
        }
        let outputs = match processed {
            Ok(outputs) => {
                self.follow_graphics_reset();
                outputs
            }
            Err(error) if closing => {
                tracing::debug!(%error, "ignoring a protocol error while disconnecting");
                return Ok(Flow::End(SessionEnd::Disconnected));
            }
            Err(error) => {
                // IronRDP's error names the field, not its value: the PDU's start shows what the
                // server sent. Not for virtual channels, whose data can be the user's clipboard
                // or files.
                match virtual_channel_of(action, &payload, self.io_channel_id) {
                    Some(channel) => tracing::warn!(
                        channel,
                        len = payload.len(),
                        "channel data from the server failed to process"
                    ),
                    None => tracing::warn!(
                        ?action,
                        len = payload.len(),
                        start = %hex_prefix(&payload, FAILED_PDU_LOGGED),
                        "data from the server failed to process"
                    ),
                }
                let error =
                    anyhow::Error::new(error).context("Processing data from the server failed");
                if fallback::raised_by_graphics_pipeline(&error) {
                    return Err(anyhow::Error::new(GraphicsFailed(format!("{error:#}"))));
                }
                return Err(error);
            }
        };
        let flow = self.handle_outputs(outputs).await?;
        self.sync_transport_stats();
        if action == Action::X224 && !closing {
            self.check_decode_drops().await?;
        }
        if graphics && self.output.ignored(Instant::now()) {
            self.repeat_suppress_output().await?;
        }
        if self.stage.take_bitmap_recovery_request() {
            tracing::info!("the server sent a bitmap that failed to decode; requesting a redraw");
            self.request_full_redraw().await?;
        }
        self.stats.report_if_due();
        if self.resizer.has_parked() && self.stage.display_control_ready() == Some(true) {
            tracing::debug!("Display Control opened; sending the pending resize");
            self.resizer.display_control_opened(Instant::now());
        }
        Ok(flow)
    }

    fn sync_transport_stats(&mut self) {
        self.stats
            .set_udp(self.stage.reliable_udp_dvc_tunnel_in_use());
    }

    /// Handles one frame from the reliable UDP tunnel, or its close.
    async fn on_udp_payload(&mut self, payload: Option<Vec<u8>>) -> anyhow::Result<Flow> {
        let Some(payload) = payload else {
            self.on_udp_loss("the UDP tunnel closed".to_owned()).await?;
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
        let graphics = processed.as_ref().is_ok_and(|(_, outputs)| {
            outputs
                .iter()
                .any(|o| matches!(o, ActiveStageOutput::GraphicsUpdate(_)))
        });
        self.stats.record_channel(&payload, elapsed, graphics);
        let (batch, outputs) = match processed {
            Ok(ok) => ok,
            Err(error) => {
                let error =
                    anyhow::Error::new(error).context("Processing data from the UDP tunnel failed");
                if fallback::raised_by_graphics_pipeline(&error) {
                    return Err(anyhow::Error::new(GraphicsFailed(format!("{error:#}"))));
                }
                return Err(error);
            }
        };
        self.follow_graphics_reset();
        self.stats.set_udp(true);
        self.send_udp_messages(batch.into_messages()).await?;
        let flow = self.handle_outputs(outputs).await?;
        if self.closing.is_none() {
            self.check_decode_drops().await?;
        }
        if graphics && self.output.ignored(Instant::now()) {
            self.repeat_suppress_output().await?;
        }
        if self.stage.take_bitmap_recovery_request() {
            tracing::info!("the server sent a bitmap that failed to decode; requesting a redraw");
            self.request_full_redraw().await?;
        }
        self.stats.report_if_due();
        if self.resizer.has_parked() && self.stage.display_control_ready() == Some(true) {
            tracing::debug!("Display Control opened; sending the pending resize");
            self.resizer.display_control_opened(Instant::now());
        }
        Ok(flow)
    }

    /// Finishes a background UDP bootstrap and answers its multitransport request.
    async fn on_udp_bootstrapped(&mut self, done: BootstrapDone) -> anyhow::Result<Flow> {
        match done.result {
            Ok(transport) => {
                self.send_multitransport_response(done.request_id, MultitransportResult::Success)
                    .await?;
                if self.closing.is_some() {
                    drop(transport);
                    return Ok(Flow::Continue);
                }
                if let Err(error) = self.stage.enable_reliable_udp_dvc_tunnel() {
                    tracing::warn!(%error, "could not enable the UDP dynamic channel tunnel; falling back to TCP");
                    drop(transport);
                    udp::mark_unavailable(self.udp_unavailable);
                    return Ok(Flow::Continue);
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
        Ok(Flow::Continue)
    }

    /// Answers one Initiate Multitransport Request that arrives after the connection is live.
    async fn on_multitransport_request(
        &mut self,
        request: ironrdp::pdu::rdp::multitransport::MultitransportRequestPdu,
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

    /// Drops a dead UDP tunnel: the connection keeps running on TCP before Soft-Sync, or fails with
    /// [`udp::UdpFailed`] so it is re-established on TCP after Soft-Sync moved channels to UDP.
    async fn on_udp_loss(&mut self, reason: String) -> anyhow::Result<()> {
        if self.closing.is_some() {
            self.udp.transport.take();
            self.stats.set_udp(false);
            return Ok(());
        }
        let Some(transport) = self.udp.transport.take() else {
            return if self.stage.reliable_udp_dvc_tunnel_in_use() {
                Err(anyhow::Error::new(udp::UdpFailed(reason)))
            } else {
                Ok(())
            };
        };
        drop(transport);
        self.stats.set_udp(false);
        self.udp.pending_payload = None;
        if self.stage.reliable_udp_dvc_tunnel_in_use() {
            // Soft-Sync moved channels to UDP: re-establish the connection on TCP.
            return Err(anyhow::Error::new(udp::UdpFailed(reason)));
        }
        tracing::warn!(%reason, "UDP transport closed; falling back to TCP");
        udp::mark_unavailable(self.udp_unavailable);
        if let Err(error) = self.stage.disable_reliable_udp_dvc_tunnel() {
            tracing::debug!(%error, "could not disable the UDP dynamic channel tunnel");
        }
        Ok(())
    }

    /// Sends already-encoded dynamic channel messages over the UDP tunnel.
    pub(super) async fn send_udp_messages(
        &mut self,
        messages: Vec<SvcMessage>,
    ) -> anyhow::Result<()> {
        for message in messages {
            let payload = message
                .encode_unframed_pdu()
                .context("Encoding a tunneled dynamic channel message failed")?;
            self.send_udp(payload).await?;
        }
        Ok(())
    }

    /// Sends one higher-layer frame over the UDP tunnel.
    pub(super) async fn send_udp(&mut self, payload: Vec<u8>) -> anyhow::Result<()> {
        let sent = match self.udp.transport.as_ref() {
            Some(transport) => Some(transport.send(payload).await),
            None => None,
        };
        match sent {
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => {
                let reason = format!("sending over UDP failed: {}", error_chain(&error));
                self.on_udp_loss(reason).await
            }
            None => {
                self.on_udp_loss("the UDP tunnel is unavailable".to_owned())
                    .await
            }
        }
    }

    /// A server with the graphics pipeline applies a Display Control layout by resetting graphics,
    /// without a deactivation-reactivation (MS-RDPEDISP 1.3), and the pipeline resizes the image
    /// itself. Treated like a finished reactivation, even when the size stays the same (a new scale
    /// or monitor layout): the UI hears the new size and layout and gets the whole frame.
    fn follow_graphics_reset(&mut self) {
        let Some((width, height)) = self.stage.take_graphics_output_reset() else {
            return;
        };
        let size = (u32::from(width), u32::from(height));
        if size != self.desktop.size {
            tracing::info!(width = size.0, height = size.1, "graphics output resized");
            self.desktop.size = size;
        }
        self.desktop_changed(Instant::now());
    }

    /// After a reactivation or a graphics pipeline reset: the UI hears the new size (through the
    /// layout) and gets the whole frame.
    fn desktop_changed(&mut self, now: Instant) {
        self.resizer.reactivated(now, self.desktop.size);
        self.announce_layout();
        self.publish_full_frame();
    }

    /// Notices graphics pipeline updates that failed to decode (the pipeline client drops them):
    /// a few get a redraw, many end the connection with [`GraphicsFailed`] so a new one can start
    /// afresh.
    async fn check_decode_drops(&mut self) -> anyhow::Result<()> {
        let Some(total) = self
            .stage
            .get_dvc::<GraphicsPipelineClient>()
            .map(|gfx| gfx.processor().dropped_updates())
        else {
            return Ok(());
        };
        match self.decode_drops.observe(total, Instant::now()) {
            DropVerdict::Ignore => Ok(()),
            DropVerdict::Redraw => {
                tracing::info!(
                    dropped = total,
                    "graphics updates failed to decode; requesting a redraw"
                );
                self.request_full_redraw().await
            }
            DropVerdict::Failed => Err(anyhow::Error::new(GraphicsFailed(format!(
                "graphics updates keep failing to decode ({total} so far)"
            )))),
        }
    }

    /// Acts on everything the stage produced for one PDU (or input batch), in order.
    async fn handle_outputs(&mut self, outputs: Vec<ActiveStageOutput>) -> anyhow::Result<Flow> {
        let mut damage: SmallVec<[Rect; 16]> = SmallVec::new();
        // The exact changed rectangles, taken from the stage at the first graphics update. Each
        // update only carries a union, which for the graphics pipeline (many small regions, often far
        // apart) can be most of the desktop. `None`: not taken yet; `Some(false)`: there were none,
        // use the unions.
        let mut exact: Option<bool> = None;
        let mut flow = Flow::Continue;
        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(bytes) => self.write(&bytes).await?,
                ActiveStageOutput::GraphicsUpdate(region) => {
                    let exact = *exact.get_or_insert_with(|| {
                        let before = damage.len();
                        damage.extend(
                            self.stage
                                .take_damage_regions()
                                .iter()
                                .map(framebuffer::rect_from_inclusive),
                        );
                        damage.len() > before
                    });
                    if !exact {
                        damage.push(framebuffer::rect_from_inclusive(&region));
                    }
                }
                ActiveStageOutput::PointerDefault => self.emit(SessionEvent::PointerDefault),
                ActiveStageOutput::PointerHidden => self.emit(SessionEvent::PointerHidden),
                ActiveStageOutput::PointerBitmap(pointer) => {
                    let (width, height) = (pointer.width, pointer.height);
                    let (hotspot_x, hotspot_y) = (pointer.hotspot_x, pointer.hotspot_y);
                    // The stage usually holds the only reference, so the pixels move, not copy.
                    let rgba = Arc::try_unwrap(pointer)
                        .map_or_else(|shared| shared.bitmap_data.clone(), |p| p.bitmap_data);
                    self.emit(SessionEvent::PointerBitmap(Arc::new(PointerShape {
                        width,
                        height,
                        hotspot_x,
                        hotspot_y,
                        rgba,
                    })));
                }
                ActiveStageOutput::Terminate(reason) => {
                    self.publish_damage(&damage);
                    return self.end_reason(&reason).map(Flow::End);
                }
                ActiveStageOutput::DeactivateAll => flow = Flow::Reactivate,
                ActiveStageOutput::ServerRedirection(_) => bail!(REDIRECT_UNSUPPORTED),
                ActiveStageOutput::LogonErrors(info) => {
                    tracing::info!(?info, "server reported a logon notice");
                }
                ActiveStageOutput::ServerStatus(status) => {
                    tracing::info!(?status, "server reported its status");
                }
                ActiveStageOutput::MultitransportRequest(request) => {
                    self.on_multitransport_request(request).await?;
                }
                ActiveStageOutput::AutoDetect(request) => {
                    tracing::info!(?request, "server reported network characteristics");
                }
                ActiveStageOutput::AutoReconnectCookie(cookie) => {
                    tracing::debug!(?cookie, "received an auto-reconnect cookie");
                    *self.auto_reconnect_cookie = Some(cookie);
                }
                ActiveStageOutput::AutoReconnectFailed => {
                    tracing::info!("the server did not resume the session from its cookie");
                    *self.auto_reconnect_cookie = None;
                }
                ActiveStageOutput::MonitorLayout(monitors) => {
                    tracing::debug!(?monitors, "server reported its monitor layout");
                }
                ActiveStageOutput::SaveSessionInfo {
                    logon_complete: true,
                } if !self.logon_redrawn => {
                    // As mstsc does: the switch from the sign-in screen can leave stale areas.
                    self.logon_redrawn = true;
                    tracing::debug!("the user signed in; requesting a redraw");
                    self.request_full_redraw().await?;
                }
                other => tracing::debug!(output = ?other, "ignoring server output"),
            }
        }
        self.publish_damage(&damage);
        Ok(flow)
    }

    /// How the session ended, or `SessionLocked` when Windows disconnected it because it locked.
    fn end_reason(&mut self, reason: &GracefulDisconnectReason) -> anyhow::Result<SessionEnd> {
        let error_info = self.stage.take_server_error_info();
        if self.closing.is_some() {
            return Ok(SessionEnd::Disconnected);
        }
        Ok(match reason {
            GracefulDisconnectReason::UserInitiated => SessionEnd::Disconnected,
            GracefulDisconnectReason::ServerInitiated => SessionEnd::ServerEnded(None),
            GracefulDisconnectReason::Other(description) => {
                tracing::info!(
                    code = ?error_info.map(|info| format!("{:#010x}", info.as_u32())),
                    %description,
                    "server ended the session"
                );
                match error_info {
                    // Windows' disconnect-on-lock policy (MS-RDPBCGR doesn't list the code): on by
                    // default for Microsoft Entra ID sign-ins, whose lock screen can't be unlocked
                    // over RDP.
                    Some(ErrorInfo::ProtocolIndependentCode(
                        ProtocolIndependentCode::SessionLocked,
                    )) => return Err(anyhow::Error::new(SessionLocked)),
                    Some(ErrorInfo::Unknown(code)) => SessionEnd::ServerEndedWithCode(code),
                    _ => SessionEnd::ServerEnded(Some(capitalize(description))),
                }
            }
        })
    }

    // ---- commands ----------------------------------------------------------------------------

    async fn on_command(&mut self, command: SessionCommand) -> anyhow::Result<Flow> {
        if self.closing.is_some() {
            return Ok(Flow::Continue);
        }
        match command {
            SessionCommand::Input(operations) => self.send_operations(operations).await,
            SessionCommand::ReleaseAll => {
                let events = self.input.release_all();
                self.send_input(&events).await
            }
            SessionCommand::SyncLocks { caps, num, scroll } => {
                self.apply_sync_locks(caps, num, scroll).await
            }
            SessionCommand::SendKeys(combo) => self.send_operations(combo_operations(combo)).await,
            SessionCommand::Pause => {
                let events = pause_events(&self.input);
                self.send_input(&events).await
            }
            SessionCommand::Resize { .. } | SessionCommand::SetMonitors(_) => {
                if let Absorbed::Layout(request) = self.desired.absorb(&command) {
                    self.resizer.request(Instant::now(), request);
                }
                Ok(Flow::Continue)
            }
            SessionCommand::SetVisible(_) => {
                self.desired.absorb(&command);
                self.apply_output_state().await?;
                Ok(Flow::Continue)
            }
            SessionCommand::NetworkChanged { .. } => {
                self.desired.absorb(&command);
                self.check_local_address()?;
                Ok(Flow::Continue)
            }
            // Only means something while reconnecting.
            SessionCommand::RetryNow => Ok(Flow::Continue),
            SessionCommand::SetCapture { .. } => {
                self.desired.absorb(&command);
                self.sync_capture().await?;
                Ok(Flow::Continue)
            }
            SessionCommand::Disconnect => self.begin_shutdown().await,
        }
    }

    /// Tells the server what the UI wants now: graphics on or off, and the microphone and camera.
    /// For when a connection becomes active and after a reactivation.
    async fn reapply_desired(&mut self) -> anyhow::Result<()> {
        self.apply_output_state().await?;
        self.sync_capture().await
    }

    /// Sends what the shared folders answered. Dropped while disconnecting.
    async fn send_drive_answers(&mut self) -> anyhow::Result<()> {
        let Some(rdpdr) = self.stage.get_svc_processor_mut::<Rdpdr>() else {
            return Ok(());
        };
        let answers = match rdpdr.poll_deferred_messages() {
            Ok(answers) => answers,
            Err(error) => {
                tracing::warn!(%error, "could not take the shared folders' answers");
                return Ok(());
            }
        };
        if answers.is_empty() || self.closing.is_some() {
            return Ok(());
        }
        match self
            .stage
            .process_svc_messages_by_name(&Rdpdr::NAME, answers)
        {
            Ok(bytes) => self.write(&bytes).await,
            Err(error) => {
                tracing::warn!(%error, "dropping shared folder answers that could not be encoded");
                Ok(())
            }
        }
    }

    /// Ends the connection at once if the network took its local address away (Wi-Fi to wired, a
    /// VPN going down): it can't carry data any more, and TCP would only notice after
    /// `TCP_USER_TIMEOUT`.
    fn check_local_address(&self) -> anyhow::Result<()> {
        let local = self.local_addr;
        if self.closing.is_some() || address_is_assigned(local) {
            return Ok(());
        }
        tracing::info!(address = %local.ip(), "the network removed this connection's address");
        Err(net_error(
            std::io::ErrorKind::AddrNotAvailable,
            "The network connection changed",
        ))
    }

    /// Graceful shutdown (MS-RDPBCGR 1.3.1.4): ask the server, then keep reading until it terminates.
    async fn begin_shutdown(&mut self) -> anyhow::Result<Flow> {
        if self.closing.is_some() {
            return Ok(Flow::Continue);
        }
        tracing::info!("disconnecting");
        self.closing = Some(Instant::now() + SHUTDOWN_GRACE);
        let outputs = self
            .stage
            .graceful_shutdown()
            .context("Encoding the disconnect request failed")?;
        self.handle_outputs(outputs).await
    }

    // ---- resize ------------------------------------------------------------------------------

    async fn service_resize(&mut self) -> anyhow::Result<Flow> {
        let now = Instant::now();
        let Some(request) = self.resizer.take_due(now, self.desktop.size) else {
            return Ok(Flow::Continue);
        };
        match self.stage.display_control_ready() {
            None => tracing::debug!(
                "dynamic resize unavailable (no Display Control channel); dropping request"
            ),
            Some(false) => self.retry_resize(now, request),
            Some(true) => {
                let prepared = match &request {
                    Request::Single(size) => {
                        self.stage
                            .prepare_resize(size.width, size.height, Some(size.scale), None)
                    }
                    Request::Monitors(plan) => self
                        .stage
                        .prepare_monitor_layout(plan.display_control_layout()),
                };
                match prepared {
                    Some(Ok(batch)) => {
                        if self.stage.dvc_tunnel_for_channel(batch.channel_id())
                            == Some(SoftSyncTunnelType::RELIABLE_UDP)
                        {
                            tracing::debug!(?request, "requesting a new desktop layout over UDP");
                            self.send_udp_messages(batch.into_messages()).await?;
                            self.resizer.sent(now, request, self.desktop.size);
                        } else {
                            match self.stage.encode_dvc_messages(batch.into_messages()) {
                                Ok(bytes) => {
                                    tracing::debug!(?request, "requesting a new desktop layout");
                                    self.write(&bytes).await?;
                                    self.resizer.sent(now, request, self.desktop.size);
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "could not encode the resize request; dropping it");
                                }
                            }
                        }
                    }
                    Some(Err(error)) => {
                        tracing::warn!(%error, "could not encode the resize request; dropping it");
                    }
                    None => self.retry_resize(now, request),
                }
            }
        }
        Ok(Flow::Continue)
    }

    fn retry_resize(&mut self, now: Instant, request: Request) {
        if self.resizer.retry_later(now, request) {
            tracing::debug!("Display Control not ready yet; will retry the resize");
        } else {
            tracing::info!("Display Control is not open; the resize waits until it opens");
        }
    }

    // ---- plumbing ----------------------------------------------------------------------------

    async fn write(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.writer
            .write_all(bytes)
            .await
            .context("Sending data to the remote computer failed")
    }

    fn emit(&self, event: SessionEvent) {
        // The channel is unbounded, so this never blocks; it only fails once the UI is gone.
        let _ = self.events.try_send(event);
    }

    /// Copies damaged pixels into the shared frame (one lock) and wakes the UI if it is not already woken.
    fn publish_damage(&mut self, damage: &[Rect]) {
        if self.keep_old_frame && !damage.is_empty() {
            // The first real update after a reconnect: switch from the old pixels to the new image.
            self.publish_full_frame();
            return;
        }
        if damage.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        let woke = self.frame.update(&self.desktop.image, damage);
        self.stats.record_publish(damage, started.elapsed(), woke);
        if woke {
            self.emit(SessionEvent::FrameReady);
        }
    }

    /// Replaces the shared frame with the current image (new generation, full damage) and wakes the UI.
    fn publish_full_frame(&mut self) {
        self.keep_old_frame = false;
        let started = std::time::Instant::now();
        let woke = self.frame.replace(&self.desktop.image);
        self.stats
            .record_publish(&[whole_desktop(self.desktop.size)], started.elapsed(), woke);
        if woke {
            self.emit(SessionEvent::FrameReady);
        }
    }
}

/// Whether a reconnect should keep showing the old pixels: only when the frame has content and the
/// desktop did not change size (otherwise the old pixels would not fit anyway).
fn keeps_old_frame(frame: (u32, u32), desktop: (u32, u32)) -> bool {
    frame != (0, 0) && frame == desktop
}

fn whole_desktop((width, height): (u32, u32)) -> Rect {
    Rect {
        x: 0,
        y: 0,
        width,
        height,
    }
}

/// Tidies a server-supplied reason: drops a leading `[category]` tag and capitalizes it.
fn capitalize(text: &str) -> String {
    let text = text.trim();
    let text = match text.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        Some((_, rest)) => rest.trim_start(),
        None => text,
    };
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Waits for the next OS clipboard message; pends forever without a clipboard.
async fn recv_clipboard(queue: &mut Option<ClipboardQueue>) -> Option<Outgoing> {
    match queue {
        Some(queue) => queue.recv().await,
        None => std::future::pending().await,
    }
}

/// Waits until `notify` is notified; pends forever without one.
async fn notified(notify: &Option<Arc<tokio::sync::Notify>>) {
    match notify {
        Some(notify) => notify.notified().await,
        None => std::future::pending().await,
    }
}

/// The virtual channel `frame` carries data for, if any: X.224 data on a channel other than the
/// I/O channel.
fn virtual_channel_of(action: Action, frame: &[u8], io_channel_id: u16) -> Option<u16> {
    if action != Action::X224 {
        return None;
    }
    let data = ironrdp::pdu::mcs::decode_send_data_indication(frame).ok()?;
    (data.channel_id != io_channel_id).then_some(data.channel_id)
}

/// How many bytes of a PDU that failed to process are logged.
const FAILED_PDU_LOGGED: usize = 64;

/// The first `max` bytes of `bytes` in hex, with `…` when there are more.
fn hex_prefix(bytes: &[u8], max: usize) -> String {
    let mut text = bytes
        .iter()
        .take(max)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    if bytes.len() > max {
        text.push_str(" …");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Set Error Info PDU Windows sent when an Entra session locked, as Remotini logged it.
    const LOCKED: &str = "03 00 00 24 02 f0 80 68 00 01 03 eb 30 16 16 00 17 00 00 00 ea 03 01 00 00 01 16 00 2f 00 00 00 1c 00 00 00";

    #[test]
    fn queued_commands_defer_reads_for_a_bounded_number_of_turns() {
        let mut input_first = InputFirst::default();
        assert!(!input_first.defer_reads(false));
        for _ in 0..InputFirst::LIMIT {
            assert!(input_first.defer_reads(true));
        }
        assert!(!input_first.defer_reads(true), "reads run after the limit");
        assert!(input_first.defer_reads(true), "and the count starts again");
        assert!(
            !input_first.defer_reads(false),
            "an empty queue reads at once"
        );
        assert!(input_first.defer_reads(true));
    }

    fn hex(text: &str) -> Vec<u8> {
        text.split(' ')
            .map(|byte| u8::from_str_radix(byte, 16).unwrap())
            .collect()
    }

    #[test]
    fn windows_session_locked_pdu_decodes() {
        use ironrdp::pdu::rdp::headers::{ShareControlPdu, ShareDataPdu};
        use ironrdp::pdu::rdp::server_error_info::ServerSetErrorInfoPdu;
        let frame = hex(LOCKED);
        let data = ironrdp::pdu::mcs::decode_send_data_indication(&frame).unwrap();
        let header =
            ironrdp::core::decode::<ironrdp::pdu::rdp::headers::ShareControlHeader>(data.user_data)
                .unwrap();
        let ShareControlPdu::Data(data) = header.share_control_pdu else {
            panic!("not a data PDU");
        };
        assert!(matches!(
            data.share_data_pdu,
            ShareDataPdu::ServerSetErrorInfo(ServerSetErrorInfoPdu(
                ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::SessionLocked)
            ))
        ));
    }

    #[test]
    fn channel_data_is_told_from_the_io_channel() {
        let frame = |channel_id| {
            let data = ironrdp::pdu::mcs::SendDataIndication {
                initiator_id: 1002,
                channel_id,
                user_data: std::borrow::Cow::Borrowed(&[1, 2, 3]),
            };
            ironrdp::core::encode_vec(&ironrdp::pdu::x224::X224(data)).unwrap()
        };
        assert_eq!(
            virtual_channel_of(Action::X224, &frame(1004), 1003),
            Some(1004)
        );
        assert_eq!(virtual_channel_of(Action::X224, &frame(1003), 1003), None);
        assert_eq!(
            virtual_channel_of(Action::FastPath, &frame(1004), 1003),
            None
        );
        assert_eq!(virtual_channel_of(Action::X224, &[0x03, 0x00], 1003), None);
    }

    #[test]
    fn a_failed_pdu_is_logged_in_hex() {
        assert_eq!(hex_prefix(&[0x00, 0xab, 0x10], 4), "00 ab 10");
        assert_eq!(hex_prefix(&[1, 2, 3], 2), "01 02 …");
        assert_eq!(hex_prefix(&[], 2), "");
    }

    #[test]
    fn only_addresses_of_this_computer_are_assigned() {
        assert!(address_is_assigned("127.0.0.1:3389".parse().unwrap()));
        // TEST-NET-3 (RFC 5737): never configured on a test machine.
        assert!(!address_is_assigned("203.0.113.7:50000".parse().unwrap()));
    }

    #[test]
    fn old_frame_is_kept_only_for_an_unchanged_desktop() {
        assert!(!keeps_old_frame((0, 0), (0, 0)), "first connection");
        assert!(!keeps_old_frame((0, 0), (1280, 720)), "first connection");
        assert!(keeps_old_frame((1280, 720), (1280, 720)));
        assert!(!keeps_old_frame((1280, 720), (1920, 1080)));
    }
}
