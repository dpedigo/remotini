//! The active session loop: reads PDUs, decodes into the framebuffer, sends input and resizes.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use ironrdp::cliprdr::backend::ClipboardMessage;
use ironrdp::connector::connection_activation::{
    ConnectionActivationFactory, ConnectionActivationState,
};
use ironrdp::connector::{ConnectionResult, DesktopSize, Sequence as _};
use ironrdp::core::WriteBuf;
use ironrdp::graphics::image_processing::PixelFormat;
use ironrdp::input::{Database, Operation, Scancode, synchronize_event};
use ironrdp::pdu::Action;
use ironrdp::pdu::geometry::InclusiveRectangle;
use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp::pdu::input::mouse::{MousePdu, PointerFlags};
use ironrdp::pdu::rdp::capability_sets::InputFlags;
use ironrdp::pdu::rdp::headers::ShareDataPdu;
use ironrdp::pdu::rdp::session_info::ServerAutoReconnect;
use ironrdp::pdu::rdp::suppress_output::SuppressOutputPdu;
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

use super::camera::CameraLink;
use super::clipboard::{self, ClipboardQueue};
use super::connect::{Connected, Stream, net_error};
use super::drives::{self, DriveCompletions};
use super::fallback::{self, DecodeDrops, DropVerdict, GraphicsFailed};
use super::layout;
use super::microphone::Microphone;
use super::reconnect::{Absorbed, Carryover, Desired, Wanted, sleep_until};
use super::resize::{Request, Resizer};
use super::stats::GraphicsStats;
use super::uplink::UplinkReceiver;
use super::{
    DeviceKind, KeyCombo, PointerShape, Rect, SessionCommand, SessionEvent, SharedFrame,
    framebuffer,
};

type Reader = TokioFramed<ReadHalf<Stream>>;
type Writer = TokioFramed<WriteHalf<Stream>>;
type Commands = UnboundedReceiver<SessionCommand>;

/// The reason reported for a disconnect the user asked for.
pub(super) const CLOSED_REASON: &str = "Disconnected";
const REDIRECT_UNSUPPORTED: &str =
    "The server asked to redirect the connection, which is not supported yet";

/// How long to wait for the server to acknowledge a disconnect before dropping the socket.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
/// How long the server gets to complete a deactivation-reactivation sequence.
const REACTIVATION_TIMEOUT: Duration = Duration::from_secs(15);

/// How long graphics may keep arriving after Suppress Output before it is sent again.
const SUPPRESS_GRACE: Duration = Duration::from_secs(3);

/// How often clipboard locks and transfers are checked for expiry.
const CLIPBOARD_HOUSEKEEPING: Duration = Duration::from_secs(5);
/// How long without input before `prevent_lock` nudges the pointer. Under a minute, the shortest
/// lock and screen-saver timeout Windows offers.
pub(super) const IDLE_NUDGE_AFTER: Duration = Duration::from_secs(50);

const SCANCODE_LCTRL: Scancode = Scancode::from_u8(false, 0x1D);
const SCANCODE_RCTRL: Scancode = Scancode::from_u8(true, 0x1D);
const SCANCODE_LALT: Scancode = Scancode::from_u8(false, 0x38);
const SCANCODE_DELETE: Scancode = Scancode::from_u8(true, 0x53);
const SCANCODE_LSHIFT: Scancode = Scancode::from_u8(false, 0x2A);
const SCANCODE_ESC: Scancode = Scancode::from_u8(false, 0x01);
const SCANCODE_TAB: Scancode = Scancode::from_u8(false, 0x0F);
const SCANCODE_LWIN: Scancode = Scancode::from_u8(true, 0x5B);
const SCANCODE_PRINT_SCREEN: Scancode = Scancode::from_u8(true, 0x37);

/// Runs until the session ends and returns a human-readable reason for a normal end, or the failure.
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
) -> anyhow::Result<String> {
    let Connected {
        framed,
        result,
        scale_factor,
        plan,
        pipeline,
        local_addr,
        prevent_lock,
        uplink,
        microphone,
        camera,
    } = connected;
    let (mut reader, writer) = split_tokio_framed(framed);
    let capture = CaptureLinks::new(uplink, microphone, camera);
    let mut session = Session::new(
        result,
        writer,
        events,
        frame,
        carry,
        Resizer::new(scale_factor, plan),
        capture,
    );
    session.stats = GraphicsStats::new(pipeline);
    session.idle.enabled = prevent_lock;
    session.local_addr = Some(local_addr);
    session.drive_completions = session
        .stage
        .get_svc_processor::<Rdpdr>()
        .and_then(drives::completions);
    session.announce_connected();
    let result = match session.start().await {
        Ok(()) => session.event_loop(&mut reader, commands, clipboard).await,
        Err(error) => Err(error),
    };
    // The microphone and camera are released as `session` goes.
    match result {
        Err(error) if session.closing.is_some() => {
            tracing::debug!(error = %format!("{error:#}"), "connection failed while disconnecting");
            Ok(CLOSED_REASON.to_owned())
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
    End(String),
}

/// One thing the loop woke up for.
enum Step {
    Pdu(std::io::Result<(Action, ironrdp_tokio::bytes::BytesMut)>),
    Command(Option<SessionCommand>),
    ResizeDue,
    /// A message from the OS clipboard; `None` once its queue closed.
    Clipboard(Option<ClipboardMessage>),
    ClipboardHousekeeping,
    /// No input for [`IDLE_NUDGE_AFTER`] with `prevent_lock` on.
    IdleNudge,
    /// Microphone or camera data for a dynamic channel.
    Uplink(Vec<SvcMessage>),
    /// A microphone or camera was plugged in or removed, the camera's formats were read, or it is
    /// time to subscribe to device changes again or to read the camera's formats again.
    DevicesChanged,
    /// Shared folders have answers to send.
    DrivesAnswered,
}

/// The microphone and camera of one connection.
struct CaptureLinks {
    /// What their channels send, for the loop to write.
    uplink: UplinkReceiver,
    microphone: Option<Microphone>,
    camera: Option<CameraLink>,
    /// Changes of the devices present, while a microphone or camera is offered and PipeWire works.
    devices_changed: Option<async_channel::Receiver<()>>,
    /// Woken when the camera's formats were read, so it can be advertised.
    formats_read: Option<Arc<tokio::sync::Notify>>,
    /// When to try subscribing to device changes again, while that failed (PipeWire not running).
    resubscribe_at: Instant,
}

/// How long after a failed subscription to device changes (PipeWire not available) to try again.
const RESUBSCRIBE_AFTER: Duration = Duration::from_secs(5);

impl CaptureLinks {
    fn new(
        uplink: UplinkReceiver,
        microphone: Option<Microphone>,
        camera: Option<CameraLink>,
    ) -> Self {
        let formats_read = camera.as_ref().map(CameraLink::formats_read);
        let mut links = Self {
            uplink,
            microphone,
            camera,
            devices_changed: None,
            formats_read,
            resubscribe_at: Instant::now(),
        };
        links.subscribe(Instant::now(), watch_devices);
        links
    }

    /// Whether a microphone or camera is offered, so device changes matter.
    fn offered(&self) -> bool {
        self.microphone.is_some() || self.camera.is_some()
    }

    /// Subscribes to device changes unless already done. `watch` is `None` while PipeWire isn't
    /// available (it is restarted after a failure, with a delay): then it is tried again at
    /// [`Self::resubscribe_deadline`] and whenever the capture is synced.
    fn subscribe(
        &mut self,
        now: Instant,
        watch: impl FnOnce() -> Option<async_channel::Receiver<()>>,
    ) {
        if !self.offered() || self.devices_changed.is_some() {
            return;
        }
        self.devices_changed = watch();
        if self.devices_changed.is_none() {
            self.resubscribe_at = now + RESUBSCRIBE_AFTER;
        }
    }

    /// When to read the camera's formats again after a failed read.
    fn formats_retry_deadline(&self) -> Option<Instant> {
        let at = self.camera.as_ref()?.formats_retry()?;
        Some(Instant::from_std(at))
    }

    /// When [`Self::subscribe`] should be called again, if the subscription is missing.
    fn resubscribe_deadline(&self) -> Option<Instant> {
        (self.offered() && self.devices_changed.is_none()).then_some(self.resubscribe_at)
    }
}

impl Drop for CaptureLinks {
    fn drop(&mut self) {
        if let Some(microphone) = &self.microphone {
            microphone.release();
        }
        if let Some(camera) = &mut self.camera {
            camera.release();
        }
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
    local_addr: Option<std::net::SocketAddr>,
    capture: CaptureLinks,
    drive_completions: Option<DriveCompletions>,
}

/// Keeps the remote session from locking or going idle (`prevent_lock`).
struct IdleNudge {
    enabled: bool,
    /// When input was last sent, by the user or by a nudge.
    last_input: Instant,
    /// Whether the pointer was ever moved, so its position is where the server's pointer is.
    pointer_placed: bool,
}

impl IdleNudge {
    fn new() -> Self {
        Self {
            enabled: false,
            last_input: Instant::now(),
            pointer_placed: false,
        }
    }

    /// When to nudge next, if nudging is on and the pointer position is known.
    fn deadline(&self) -> Option<Instant> {
        (self.enabled && self.pointer_placed).then(|| self.last_input + IDLE_NUDGE_AFTER)
    }
}

/// Suppress Output: whether the server sends graphics. Whether the UI wants it to is
/// [`Desired::hidden`].
#[derive(Debug, Clone, Copy)]
struct OutputState {
    /// The server accepts Suppress Output PDUs (General Capability Set).
    supported: bool,
    /// The server accepts Refresh Rect PDUs (General Capability Set), the fallback for a redraw.
    refresh_rect: bool,
    /// When the server was last told to stop sending graphics; `None` while it is told to send.
    suppressed_at: Option<Instant>,
}

/// Subscribes to changes of the local devices; `None` while PipeWire isn't available.
fn watch_devices() -> Option<async_channel::Receiver<()>> {
    crate::capture::Capture::shared().map(|capture| capture.watch())
}

impl OutputState {
    fn new(supported: bool, refresh_rect: bool) -> Self {
        Self {
            supported,
            refresh_rect,
            suppressed_at: None,
        }
    }

    /// Whether graphics arriving `now` mean the server ignored the last request to stop: still
    /// arriving [`SUPPRESS_GRACE`] after it. Updates already on the way when it was sent don't count.
    fn ignored(&self, now: Instant) -> bool {
        self.suppressed_at
            .is_some_and(|at| now.duration_since(at) >= SUPPRESS_GRACE)
    }

    fn suppressed(&self) -> bool {
        self.suppressed_at.is_some()
    }

    /// The state to tell the server for `hidden`, if it differs from what it was last told.
    fn change(&self, hidden: bool) -> Option<bool> {
        let suppress = self.supported && hidden;
        (suppress != self.suppressed()).then_some(suppress)
    }
}

impl<'a> Session<'a> {
    fn new(
        result: ConnectionResult,
        writer: Writer,
        events: &'a async_channel::Sender<SessionEvent>,
        frame: &'a Arc<SharedFrame>,
        carry: &'a mut Carryover,
        resizer: Resizer,
        capture: CaptureLinks,
    ) -> Self {
        let desktop = Desktop::new(result.desktop_size, result.input_flags);
        let output = OutputState::new(result.suppress_output_support, result.refresh_rect_support);
        if !output.supported {
            tracing::info!(
                "the server does not support Suppress Output; graphics keep flowing while hidden"
            );
        }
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

        Self {
            stage,
            desktop,
            writer,
            factory: result.activation_factory,
            input: Database::new(),
            events,
            frame,
            resizer,
            closing: None,
            desired: &mut carry.desired,
            auto_reconnect_cookie: &mut carry.auto_reconnect_cookie,
            idle: IdleNudge::new(),
            keep_old_frame: false,
            stats: GraphicsStats::default(),
            output,
            logon_redrawn: false,
            decode_drops: DecodeDrops::default(),
            local_addr: None,
            capture,
            drive_completions: None,
        }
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
    ) -> anyhow::Result<String> {
        let mut commands_open = true;
        let mut housekeeping = tokio::time::interval(CLIPBOARD_HOUSEKEEPING);
        housekeeping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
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
            let formats_retry_at = self.capture.formats_retry_deadline();
            let step = tokio::select! {
                pdu = reader.read_pdu() => Step::Pdu(pdu),
                command = commands.recv(), if commands_open => Step::Command(command),
                () = sleep_until(resize_at) => Step::ResizeDue,
                message = recv_clipboard(clipboard) => Step::Clipboard(message),
                _ = housekeeping.tick(), if clipboard.is_some() => Step::ClipboardHousekeeping,
                () = sleep_until(nudge_at) => Step::IdleNudge,
                messages = self.capture.uplink.recv() => Step::Uplink(messages),
                () = devices_changed(&mut self.capture.devices_changed) => Step::DevicesChanged,
                () = notified(&self.capture.formats_read) => Step::DevicesChanged,
                () = notified(&self.drive_completions) => Step::DrivesAnswered,
                () = sleep_until(resubscribe_at) => Step::DevicesChanged,
                () = sleep_until(formats_retry_at) => Step::DevicesChanged,
                () = sleep_until(closing_at) => {
                    tracing::info!("server did not acknowledge the disconnect in time; closing");
                    return Ok(CLOSED_REASON.to_owned());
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
            };
            match flow {
                Flow::Continue => {}
                Flow::End(reason) => return Ok(reason),
                // After a disconnect request the server may still deactivate; ignore it.
                Flow::Reactivate if self.closing.is_some() => {}
                Flow::Reactivate => {
                    if let Flow::End(reason) = self.reactivate(reader, commands).await? {
                        return Ok(reason);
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
            Err(_) if closing => return Ok(Flow::End(CLOSED_REASON.to_owned())),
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
                self.follow_image_size();
                outputs
            }
            Err(error) if closing => {
                tracing::debug!(%error, "ignoring a protocol error while disconnecting");
                return Ok(Flow::End(CLOSED_REASON.to_owned()));
            }
            Err(error) => {
                let error =
                    anyhow::Error::new(error).context("Processing data from the server failed");
                if fallback::raised_by_graphics_pipeline(&error) {
                    return Err(anyhow::Error::new(GraphicsFailed(format!("{error:#}"))));
                }
                return Err(error);
            }
        };
        let flow = self.handle_outputs(outputs).await?;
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

    /// The graphics pipeline resizes the image itself when the server resets graphics, which is how
    /// a server with the pipeline applies a new desktop size (no deactivation-reactivation). Treated
    /// like a finished reactivation: the UI hears the new size and layout and gets the whole frame.
    fn follow_image_size(&mut self) {
        let image = &self.desktop.image;
        let size = (u32::from(image.width()), u32::from(image.height()));
        if size == self.desktop.size {
            return;
        }
        tracing::info!(width = size.0, height = size.1, "graphics output resized");
        self.desktop.size = size;
        self.desktop_changed(Instant::now());
    }

    /// After a reactivation or a graphics pipeline reset: the UI hears the new size (through the
    /// layout) and gets the whole frame.
    fn desktop_changed(&mut self, now: Instant) {
        self.resizer.reactivated(now);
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
                    return Ok(Flow::End(self.end_reason(&reason)));
                }
                ActiveStageOutput::DeactivateAll => flow = Flow::Reactivate,
                ActiveStageOutput::ServerRedirection(_) => bail!(REDIRECT_UNSUPPORTED),
                ActiveStageOutput::LogonErrors(info) => {
                    tracing::info!(?info, "server reported a logon notice");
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

    fn end_reason(&self, reason: &GracefulDisconnectReason) -> String {
        if self.closing.is_some() {
            return CLOSED_REASON.to_owned();
        }
        match reason {
            GracefulDisconnectReason::UserInitiated => CLOSED_REASON.to_owned(),
            GracefulDisconnectReason::ServerInitiated => {
                "The remote computer ended the session".to_owned()
            }
            GracefulDisconnectReason::Other(description) => {
                tracing::info!(%description, "server ended the session");
                capitalize(description)
            }
        }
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

    /// Makes the microphone and camera what the UI asked for, as far as this connection offers them.
    /// Nothing here waits for a device: opening and closing happens in the background.
    async fn sync_capture(&mut self) -> anyhow::Result<()> {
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

    /// Tells the server what the UI wants now: graphics on or off, and the microphone and camera.
    /// For when a connection becomes active and after a reactivation.
    async fn reapply_desired(&mut self) -> anyhow::Result<()> {
        self.apply_output_state().await?;
        self.sync_capture().await
    }

    /// Writes messages for a dynamic channel. Dropped while disconnecting.
    async fn send_uplink(&mut self, messages: Vec<SvcMessage>) -> anyhow::Result<()> {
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
        let Some(local) = self.local_addr else {
            return Ok(());
        };
        if self.closing.is_some() || address_is_assigned(local) {
            return Ok(());
        }
        tracing::info!(address = %local.ip(), "the network removed this connection's address");
        Err(net_error(
            std::io::ErrorKind::AddrNotAvailable,
            "The network connection changed",
        ))
    }

    /// Tells the server to stop or resume sending graphics if that changed. Resuming names the whole
    /// desktop, which the server then repaints.
    async fn apply_output_state(&mut self) -> anyhow::Result<()> {
        let Some(suppress) = self.output.change(self.desired.hidden) else {
            return Ok(());
        };
        self.send_suppress_output(suppress).await?;
        if suppress {
            tracing::info!(
                "no window shows the desktop; asked the server to stop sending graphics"
            );
        } else {
            tracing::info!("a window shows the desktop again; asked the server to resume graphics");
        }
        Ok(())
    }

    /// Asks the server again to stop sending graphics, if it was asked before.
    ///
    /// Windows ignores Suppress Output sent right after a reconnect with the graphics pipeline,
    /// even once the pipeline finished negotiating, and keeps sending graphics until the desktop
    /// is shown. The same request sent a few seconds later works.
    async fn repeat_suppress_output(&mut self) -> anyhow::Result<()> {
        if !self.output.suppressed() || self.closing.is_some() {
            return Ok(());
        }
        self.send_suppress_output(true).await?;
        tracing::info!(
            "graphics keep arriving while hidden; asked the server again to stop sending graphics"
        );
        Ok(())
    }

    /// Sends Suppress Output: stop sending graphics, or resume and repaint the whole desktop.
    async fn send_suppress_output(&mut self, suppress: bool) -> anyhow::Result<()> {
        let (width, height) = self.desktop.size;
        let desktop_rect = (!suppress).then(|| InclusiveRectangle {
            left: 0,
            top: 0,
            right: layout::saturating_u16(width.saturating_sub(1)),
            bottom: layout::saturating_u16(height.saturating_sub(1)),
        });
        let mut buf = WriteBuf::new();
        self.stage
            .encode_static(
                &mut buf,
                ShareDataPdu::SuppressOutput(SuppressOutputPdu { desktop_rect }),
            )
            .context("Encoding a Suppress Output PDU failed")?;
        self.write(buf.filled()).await?;
        self.output.suppressed_at = suppress.then(Instant::now);
        Ok(())
    }

    /// Asks the server to repaint the whole desktop: Suppress Output off and on, or Refresh Rect.
    /// Skipped while output is suppressed or the session is closing: resuming repaints anyway, and
    /// IronRDP's toggle ends by resuming.
    async fn request_full_redraw(&mut self) -> anyhow::Result<()> {
        if self.output.suppressed() || self.closing.is_some() {
            return Ok(());
        }
        let (width, height) = self.desktop.size;
        let frames = self
            .stage
            .request_full_redraw(
                layout::saturating_u16(width),
                layout::saturating_u16(height),
                self.output.refresh_rect,
                self.output.supported,
            )
            .context("Encoding a redraw request failed")?;
        if frames.is_empty() {
            tracing::debug!("the server supports neither Suppress Output nor Refresh Rect");
        }
        for frame in frames {
            self.write(&frame).await?;
        }
        Ok(())
    }

    async fn send_operations(&mut self, operations: Vec<Operation>) -> anyhow::Result<Flow> {
        if operations
            .iter()
            .any(|operation| matches!(operation, Operation::MouseMove(_)))
        {
            self.idle.pointer_placed = true;
        }
        let events = input_events(&mut self.input, operations);
        self.send_input(&events).await
    }

    /// Moves the pointer to where it already is: Windows counts it as input, so the idle timer
    /// that locks the session or shows the user as away starts over, and nothing visible happens.
    async fn nudge(&mut self) -> anyhow::Result<Flow> {
        tracing::debug!("no input for a while; nudging the pointer to keep the session awake");
        let position = self.input.mouse_position();
        let event = FastPathInputEvent::MouseEvent(MousePdu {
            flags: PointerFlags::MOVE,
            number_of_wheel_rotation_units: 0,
            x_position: position.x,
            y_position: position.y,
        });
        self.send_input(&[event]).await
    }

    async fn apply_sync_locks(
        &mut self,
        caps: bool,
        num: bool,
        scroll: bool,
    ) -> anyhow::Result<Flow> {
        let event = synchronize_event(scroll, num, caps, false);
        self.send_input(&[event]).await
    }

    async fn send_input(&mut self, events: &[FastPathInputEvent]) -> anyhow::Result<Flow> {
        if events.is_empty() {
            return Ok(Flow::Continue);
        }
        self.idle.last_input = Instant::now();
        if !self.desktop.fastpath_input {
            tracing::debug!(
                count = events.len(),
                "dropping input: fast-path input not allowed by the server"
            );
            return Ok(Flow::Continue);
        }
        let outputs = self
            .stage
            .process_fastpath_input(&mut self.desktop.image, events)
            .context("Encoding input failed")?;
        self.handle_outputs(outputs).await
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
                let encoded = match &request {
                    Request::Single(size) => {
                        self.stage
                            .encode_resize(size.width, size.height, Some(size.scale), None)
                    }
                    Request::Monitors(plan) => self
                        .stage
                        .encode_monitor_layout(plan.display_control_layout()),
                };
                match encoded {
                    Some(Ok(bytes)) => {
                        tracing::debug!(?request, "requesting a new desktop layout");
                        self.write(&bytes).await?;
                        self.resizer.sent(now, request);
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

    // ---- reactivation ------------------------------------------------------------------------

    /// Deactivation-Reactivation Sequence (MS-RDPBCGR 1.3.1.3), typically after a resize.
    ///
    /// A disconnect request during the sequence ends the session at once. Input that arrives
    /// meanwhile is sent once the sequence has finished, so a key released during it does not stay
    /// down on the server.
    async fn reactivate(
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

/// Applies `operations` to `input`. A press of a key already down is an auto-repeat: a keyboard
/// repeats the key-down alone, and Windows expects that (repeated `WM_KEYDOWN`, one `WM_KEYUP`).
/// `Database::apply` would send a release before it, so it is sent directly.
fn input_events(input: &mut Database, operations: Vec<Operation>) -> Vec<FastPathInputEvent> {
    let mut events = Vec::new();
    for operation in operations {
        match operation {
            Operation::KeyPressed(scancode) if input.is_key_pressed(scancode) => {
                events.push(key_event(scancode, KeyboardFlags::empty()));
            }
            operation => events.extend(input.apply([operation])),
        }
    }
    events
}

fn key_event(scancode: Scancode, flags: KeyboardFlags) -> FastPathInputEvent {
    let (extended, code) = scancode.as_u8();
    let flags = if extended {
        flags | KeyboardFlags::EXTENDED
    } else {
        flags
    };
    FastPathInputEvent::KeyboardEvent(flags, code)
}

/// Pause as MS-RDPBCGR prescribes: Ctrl (`0x1D`, with `EXTENDED1`) down, NumLock (`0x45`) down,
/// Ctrl up, NumLock up. With Ctrl held, the key is Break (`E0 46`) instead. The sequence leaves
/// nothing pressed, so it bypasses the input database.
fn pause_events(input: &Database) -> Vec<FastPathInputEvent> {
    let ctrl_held = [SCANCODE_LCTRL, SCANCODE_RCTRL]
        .into_iter()
        .any(|ctrl| input.is_key_pressed(ctrl));
    if ctrl_held {
        let brk = Scancode::from_u8(true, 0x46);
        return vec![
            key_event(brk, KeyboardFlags::empty()),
            key_event(brk, KeyboardFlags::RELEASE),
        ];
    }
    vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1, 0x1D),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x45),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE, 0x1D),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x45),
    ]
}

/// `combo` as one batch: its keys pressed in order, then released in reverse.
fn combo_operations(combo: KeyCombo) -> Vec<Operation> {
    let keys: &[Scancode] = match combo {
        KeyCombo::CtrlAltDel => &[SCANCODE_LCTRL, SCANCODE_LALT, SCANCODE_DELETE],
        KeyCombo::Windows => &[SCANCODE_LWIN],
        KeyCombo::AltTab => &[SCANCODE_LALT, SCANCODE_TAB],
        KeyCombo::CtrlShiftEsc => &[SCANCODE_LCTRL, SCANCODE_LSHIFT, SCANCODE_ESC],
        KeyCombo::PrintScreen => &[SCANCODE_PRINT_SCREEN],
    };
    let presses = keys.iter().map(|&key| Operation::KeyPressed(key));
    let releases = keys.iter().rev().map(|&key| Operation::KeyReleased(key));
    presses.chain(releases).collect()
}

/// Tidies a server-supplied reason: drops a leading "[category]" tag and capitalizes it.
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
async fn recv_clipboard(queue: &mut Option<ClipboardQueue>) -> Option<ClipboardMessage> {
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

/// Waits for the devices present to change; pends forever without a subscription. Drops the
/// subscription once its channel closes.
async fn devices_changed(subscription: &mut Option<async_channel::Receiver<()>>) {
    let Some(receiver) = subscription else {
        return std::future::pending().await;
    };
    if receiver.recv().await.is_err() {
        *subscription = None;
        return std::future::pending().await;
    }
    // Several changes arrive in a burst; one look covers them.
    while receiver.try_recv().is_ok() {}
}

/// Whether a PDU belongs to the activation sequence: X.224 data on the I/O channel (or anything that
/// is not channel data at all, which the sequence must see and reject).
fn is_activation_pdu(action: Action, frame: &[u8], io_channel_id: u16) -> bool {
    action == Action::X224
        && ironrdp::pdu::mcs::decode_send_data_indication(frame)
            .map_or(true, |data| data.channel_id == io_channel_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: Scancode = Scancode::from_u8(false, 0x1E);

    fn links(offered: bool) -> CaptureLinks {
        let (events, _) = async_channel::unbounded();
        let (_, receiver) = super::super::uplink::Uplink::new();
        let microphone = offered.then(|| Microphone::new(events));
        // `new` asks PipeWire; the tests set the subscription themselves.
        let mut links = CaptureLinks::new(receiver, microphone, None);
        links.devices_changed = None;
        links
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_subscription_is_tried_again_until_it_works() {
        let mut links = links(true);
        let start = Instant::now();
        links.subscribe(start, || None);
        assert!(links.devices_changed.is_none());
        assert_eq!(
            links.resubscribe_deadline(),
            Some(start + RESUBSCRIBE_AFTER)
        );
        // Called again too early or not, it only tries to get one while there is none.
        let (tx, rx) = async_channel::bounded(1);
        links.subscribe(start + RESUBSCRIBE_AFTER, || Some(rx));
        assert!(links.devices_changed.is_some());
        assert_eq!(links.resubscribe_deadline(), None);
        // A subscription that exists is left alone.
        links.subscribe(start, || unreachable!("already subscribed"));
        drop(tx);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_subscribed_without_a_microphone_or_camera() {
        let mut links = links(false);
        links.subscribe(Instant::now(), || unreachable!("nothing is offered"));
        assert_eq!(links.resubscribe_deadline(), None);
    }

    fn key(flags: KeyboardFlags, code: u8) -> FastPathInputEvent {
        FastPathInputEvent::KeyboardEvent(flags, code)
    }

    #[test]
    fn auto_repeat_sends_key_down_only() {
        let mut input = Database::new();
        let pressed = input_events(&mut input, vec![Operation::KeyPressed(KEY_A)]);
        assert_eq!(pressed, [key(KeyboardFlags::empty(), 0x1E)]);
        let repeated = input_events(&mut input, vec![Operation::KeyPressed(KEY_A)]);
        assert_eq!(repeated, [key(KeyboardFlags::empty(), 0x1E)]);
        let released = input_events(&mut input, vec![Operation::KeyReleased(KEY_A)]);
        assert_eq!(released, [key(KeyboardFlags::RELEASE, 0x1E)]);
    }

    #[test]
    fn repeat_of_an_extended_key_keeps_the_flag() {
        let mut input = Database::new();
        input_events(&mut input, vec![Operation::KeyPressed(SCANCODE_DELETE)]);
        let repeated = input_events(&mut input, vec![Operation::KeyPressed(SCANCODE_DELETE)]);
        assert_eq!(repeated, [key(KeyboardFlags::EXTENDED, 0x53)]);
    }

    #[test]
    fn combos_press_in_order_and_release_in_reverse() {
        let mut input = Database::new();
        let events = input_events(&mut input, combo_operations(KeyCombo::CtrlShiftEsc));
        assert_eq!(
            events,
            [
                key(KeyboardFlags::empty(), 0x1D),
                key(KeyboardFlags::empty(), 0x2A),
                key(KeyboardFlags::empty(), 0x01),
                key(KeyboardFlags::RELEASE, 0x01),
                key(KeyboardFlags::RELEASE, 0x2A),
                key(KeyboardFlags::RELEASE, 0x1D),
            ]
        );
    }

    #[test]
    fn pause_sequence() {
        let input = Database::new();
        assert_eq!(
            pause_events(&input),
            [
                key(KeyboardFlags::EXTENDED1, 0x1D),
                key(KeyboardFlags::empty(), 0x45),
                key(KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE, 0x1D),
                key(KeyboardFlags::RELEASE, 0x45),
            ]
        );
    }

    #[test]
    fn ctrl_pause_is_break() {
        let mut input = Database::new();
        input_events(&mut input, vec![Operation::KeyPressed(SCANCODE_LCTRL)]);
        assert_eq!(
            pause_events(&input),
            [
                key(KeyboardFlags::EXTENDED, 0x46),
                key(KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x46),
            ]
        );
    }

    #[test]
    fn output_state_changes_only_when_supported_and_different() {
        let mut output = OutputState::new(true, true);
        assert_eq!(output.change(false), None, "starts visible and sending");
        assert_eq!(output.change(true), Some(true));
        output.suppressed_at = Some(Instant::now());
        assert_eq!(output.change(true), None);
        assert_eq!(output.change(false), Some(false));

        assert_eq!(OutputState::new(false, false).change(true), None);
    }

    #[test]
    fn only_addresses_of_this_computer_are_assigned() {
        assert!(address_is_assigned("127.0.0.1:3389".parse().unwrap()));
        // TEST-NET-3 (RFC 5737): never configured on a test machine.
        assert!(!address_is_assigned("203.0.113.7:50000".parse().unwrap()));
    }

    #[test]
    fn graphics_after_the_grace_mean_suppress_output_was_ignored() {
        let start = Instant::now();
        let mut output = OutputState::new(true, true);
        assert!(!output.ignored(start + SUPPRESS_GRACE), "not suppressed");
        output.suppressed_at = Some(start);
        assert!(
            !output.ignored(start + Duration::from_millis(500)),
            "still in flight"
        );
        assert!(output.ignored(start + SUPPRESS_GRACE));
    }

    #[test]
    fn old_frame_is_kept_only_for_an_unchanged_desktop() {
        assert!(!keeps_old_frame((0, 0), (0, 0)), "first connection");
        assert!(!keeps_old_frame((0, 0), (1280, 720)), "first connection");
        assert!(keeps_old_frame((1280, 720), (1280, 720)));
        assert!(!keeps_old_frame((1280, 720), (1920, 1080)));
    }
}
