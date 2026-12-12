//! The RDP session engine: drives IronRDP's connector and session layers directly.
//!
//! Each session runs on its own thread with a single-threaded tokio runtime.
//! The UI talks to it through [`SessionHandle`] (commands in) and a stream of [`SessionEvent`]s (out).
//! Decoded pixels are shared through [`SharedFrame`] instead of being sent per update, so the UI
//! can coalesce many small damage rectangles into one texture update per displayed frame.

mod audio;
mod clipboard;
mod connect;
mod connected;
mod devices;
mod drives;
mod entra;
mod graphics;
mod layout;
mod reconnect;
mod resize;

pub use drives::{SharedFolder, check_path as check_shared_path};
pub use entra::{
    computer_name as entra_computer_name, deliver as deliver_entra_redirect,
    is_redirect as is_entra_redirect,
};
pub use graphics::frame_memory::{FrameMemory, LINEAR, XB24};
pub use graphics::framebuffer::{FrameDamage, FrameUpdate, Rect, SharedFrame, TakeCost};
pub use graphics::stats::{Reporter, Timing};

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use ironrdp::input::Operation;

use self::devices::camera::Camera;
use self::devices::microphone::Microphone;
use self::graphics::fallback;

pub use crate::capture::{DeviceChoice, DeviceKind};

pub const DEFAULT_RDP_PORT: u16 = 3389;

/// A password that never appears in `Debug` output.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Password(pub String);

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(<redacted>)")
    }
}

/// What the user asked to connect to.
#[derive(Debug, Clone)]
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Password,
    pub domain: Option<String>,
    pub authentication: Authentication,
    /// With [`Authentication::Entra`]: a refresh token kept from an earlier session, renewed
    /// instead of signing in in the browser.
    pub entra_refresh_token: Option<Password>,
    /// With [`Authentication::Entra`]: report each refresh token Entra issues
    /// ([`SessionEvent::EntraSignInKept`]), so the sign-in can be kept.
    pub keep_entra_sign_in: bool,
    /// Initial desktop size in physical pixels.
    pub desktop_size: (u16, u16),
    /// Desktop scale factor in percent (100 = no scaling).
    pub scale_factor: u32,
    pub clipboard: bool,
    pub audio: bool,
    /// Offer a microphone to the server, and which one. `None`: the server gets no microphone.
    /// Offered, it starts off; [`SessionCommand::SetCapture`] turns it on.
    pub microphone: Option<DeviceChoice>,
    /// Offer a camera to the server, and which one. `None`: the server gets no camera.
    /// Offered, the device is present on the remote computer for the whole connection and starts
    /// off; [`SessionCommand::SetCapture`] turns it on.
    pub camera: Option<DeviceChoice>,
    /// Remote monitors to advertise at connect time. `None` means one monitor of `desktop_size`.
    pub monitors: Option<Vec<MonitorSpec>>,
    /// Visual effects, and with them the link type reported to the server.
    pub visual_effects: VisualEffects,
    /// Whether and how often to reconnect after the network drops.
    pub reconnect: Reconnect,
    /// Offer the graphics pipeline (EGFX), which carries H.264 when OpenH264 is installed. Off,
    /// the server sends classic bitmap updates.
    pub graphics_pipeline: bool,
    /// Keep the remote session from locking or going idle: after [`connected::input::IDLE_NUDGE_AFTER`]
    /// without input, send a mouse move to where the pointer already is.
    pub prevent_lock: bool,
    /// Local folders the remote computer sees as drives.
    pub shared_folders: Vec<SharedFolder>,
    /// The local keyboard layout, by its XKB description ("German (Neo 2)"). The server is told
    /// the matching Windows layout; with `None`, or a layout Windows has no equivalent for, the
    /// server picks one.
    pub keyboard_layout: Option<String>,
}

#[cfg(test)]
impl ConnectParams {
    /// Parameters for tests: host "h", user "u", password "p", defaults otherwise.
    pub(crate) fn for_tests() -> Self {
        Self {
            host: "h".into(),
            port: 3389,
            username: "u".into(),
            password: Password("p".into()),
            domain: None,
            authentication: Authentication::Password,
            entra_refresh_token: None,
            keep_entra_sign_in: false,
            desktop_size: (1280, 720),
            scale_factor: 100,
            clipboard: false,
            audio: false,
            microphone: None,
            camera: None,
            monitors: None,
            visual_effects: VisualEffects::default(),
            reconnect: Reconnect::default(),
            graphics_pipeline: true,
            prevent_lock: false,
            shared_folders: Vec::new(),
            keyboard_layout: None,
        }
    }
}

/// How the session signs in on the remote computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authentication {
    /// Network level authentication (CredSSP) with the user name and password.
    Password,
    /// TLS only (no NLA) and empty credentials, so the server shows its own login screen.
    LoginScreen,
    /// Microsoft Entra ID (RDS AAD): signing in in the browser, asked for with
    /// [`SessionEvent::EntraSignIn`]. The user name, if it is a UPN, suggests the account; the
    /// password is not used.
    Entra,
}

/// Which visual effects the remote session uses (the "Visual effects" setting).
///
/// [`Self::Automatic`] reports the link type as auto-detect: Windows then picks the effects itself
/// and ignores the client's, whether or not it measures the network. Every other choice reports a
/// fixed link type, and Windows applies exactly the effects the client asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisualEffects {
    #[default]
    Automatic,
    Full,
    /// Keeps what makes text and windows look right; drops the background and motion.
    Balanced,
    Minimal,
    Custom(Effects),
}

impl VisualEffects {
    /// The effects to ask for. For [`Self::Automatic`] the full set, which Windows ignores while it
    /// decides itself.
    pub fn effects(self) -> Effects {
        match self {
            Self::Automatic | Self::Full => Effects::FULL,
            Self::Balanced => Effects::BALANCED,
            Self::Minimal => Effects::MINIMAL,
            Self::Custom(effects) => effects,
        }
    }
}

/// Individual visual effects. Turning effects off saves bandwidth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effects {
    pub wallpaper: bool,
    pub font_smoothing: bool,
    pub desktop_composition: bool,
    /// Show window contents while dragging.
    pub full_window_drag: bool,
    /// Menu and window animations.
    pub menu_animations: bool,
    pub themes: bool,
    pub cursor_shadow: bool,
}

impl Effects {
    pub const FULL: Self = Self {
        wallpaper: true,
        font_smoothing: true,
        desktop_composition: true,
        full_window_drag: true,
        menu_animations: true,
        themes: true,
        cursor_shadow: true,
    };
    pub const BALANCED: Self = Self {
        wallpaper: false,
        font_smoothing: true,
        desktop_composition: true,
        full_window_drag: false,
        menu_animations: false,
        themes: true,
        cursor_shadow: false,
    };
    pub const MINIMAL: Self = Self {
        wallpaper: false,
        font_smoothing: false,
        desktop_composition: false,
        full_window_drag: false,
        menu_animations: false,
        themes: false,
        cursor_shadow: false,
    };
}

/// Automatic reconnection after a network failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reconnect {
    pub enabled: bool,
    /// How long to keep trying, in minutes, from 1 to [`Self::MAX_MINUTES`]. Time without a
    /// network doesn't count.
    pub minutes: u32,
}

impl Reconnect {
    pub const MAX_MINUTES: u32 = 60;

    fn limit(self) -> Duration {
        Duration::from_secs(u64::from(self.minutes.clamp(1, Self::MAX_MINUTES)) * 60)
    }
}

impl Default for Reconnect {
    fn default() -> Self {
        Self {
            enabled: true,
            minutes: 5,
        }
    }
}

/// One remote monitor the UI wants, in physical pixels.
///
/// Positions are in any common coordinate space (only their relative placement matters). The first
/// entry is the primary monitor. The session normalizes the layout (even widths, sizes within
/// MS-RDPEDISP limits, adjacency kept, primary at the origin) and reports the result in
/// [`SessionEvent::Layout`], in the same order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorSpec {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Desktop scale factor in percent (100 = no scaling).
    pub scale: u32,
}

/// A mouse pointer image sent by the server.
#[derive(Debug, Clone)]
pub struct PointerShape {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    /// Non-premultiplied RGBA, stride = width * 4.
    pub rgba: Vec<u8>,
}

/// Key combinations the UI can send whatever the local desktop would do with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCombo {
    CtrlAltDel,
    /// The Windows key alone: opens Start.
    Windows,
    AltTab,
    /// Opens Task Manager.
    CtrlShiftEsc,
    PrintScreen,
}

/// Commands from the UI to the session.
#[derive(Debug)]
pub enum SessionCommand {
    /// Input operations, applied to the session's input database in order. A press of a key that is
    /// already down is an auto-repeat and goes out as another key-down.
    Input(Vec<Operation>),
    /// Release every key and button the server thinks is held (focus lost).
    ReleaseAll,
    /// Synchronize lock-key state (focus gained).
    SyncLocks { caps: bool, num: bool, scroll: bool },
    /// Press a key combination, then release it.
    SendKeys(KeyCombo),
    /// Press and release Pause, or Break while Ctrl is held.
    Pause,
    /// Ask the server to resize the desktop (physical pixels, scale in percent). The session debounces and
    /// clamps it, keeps at most one resize in flight, and skips a request identical to the last one sent.
    /// While Display Control is not ready it retries for about 10 s, then keeps the request and sends it
    /// once the channel opens (often only after logon). A newer request replaces a waiting one.
    Resize {
        width: u32,
        height: u32,
        scale_factor: u32,
    },
    /// Ask the server for a new monitor layout (same debounce, one-in-flight and retry rules as
    /// `Resize`, which it supersedes while monitors are in use). An empty list is ignored.
    SetMonitors(Vec<MonitorSpec>),
    /// Whether any window shows the desktop. While none does, the server is asked to stop sending
    /// graphics (Suppress Output), if it supports that; it repaints the whole desktop once a window
    /// shows it again. The latest value carries over to a reconnect and is applied as soon as the
    /// new connection is up.
    SetVisible(bool),
    /// The local network changed (an address, a route, a VPN); `available` is false when there is no
    /// network at all. A live connection whose local address is gone is dropped at once instead of
    /// waiting for TCP to time out. While reconnecting, the wait pauses without a network and is cut
    /// short when it changes.
    NetworkChanged { available: bool },
    /// Turn a microphone or camera on or off, or switch its device. Ignored unless
    /// [`ConnectParams::microphone`] or [`ConnectParams::camera`] offered one. The latest value for
    /// each kind carries over to a reconnect.
    ///
    /// Microphone: off, the local device is closed and the server receives silence (Windows keeps
    /// its microphone for the whole session, so it can't be unplugged).
    ///
    /// Camera: the device is present to the remote computer whenever it is offered. On, the local
    /// camera is open while a remote app uses it; off, it stays closed and the remote app gets black
    /// frames. Switching devices replaces the device on the remote computer.
    ///
    /// Opening and closing the local device happens in the background; progress arrives as
    /// [`SessionEvent::Capture`].
    SetCapture {
        kind: DeviceKind,
        on: bool,
        device: DeviceChoice,
    },
    /// Stop waiting and try to reconnect now, also after the session stopped trying
    /// ([`ReconnectStatus::Stopped`]).
    RetryNow,
    /// Disconnect gracefully.
    Disconnect,
}

/// Where a session that lost its connection stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectStatus {
    /// Trying again after this delay, announced when the wait starts.
    Waiting(Duration),
    /// No network; waiting for one. Doesn't count against the time limit.
    Offline,
    Connecting,
    /// Gave up, or reconnecting is off: waits for `RetryNow` or `Disconnect`.
    Stopped,
    /// The remote session locked and Windows disconnected it: waits, as [`Self::Stopped`] does,
    /// for `RetryNow`, which signs in again, or `Disconnect`.
    Locked,
}

/// A server certificate the user has to decide on.
#[derive(Debug, Clone)]
pub struct CertificateInfo {
    pub host: String,
    pub port: u16,
    pub subject: String,
    pub issuer: String,
    pub valid_from: String,
    pub valid_until: String,
    /// Uppercase, colon-separated SHA-256 fingerprint.
    pub sha256: String,
    pub trust: CertificateTrust,
}

/// Why the certificate needs a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertificateTrust {
    /// Not valid for the host and never seen before.
    Unknown,
    /// A different certificate was pinned for this host before.
    Changed { previous_sha256: String },
}

/// The user's answer to a [`SessionEvent::CertificatePrompt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertificateDecision {
    Reject,
    AcceptOnce,
    AcceptAndRemember,
}

/// Events from the session to the UI.
#[derive(Debug)]
pub enum SessionEvent {
    /// The connection is established; the framebuffer has the given size.
    Connected {
        width: u32,
        height: u32,
    },
    /// The desktop size and where each remote monitor sits in the framebuffer, sent after
    /// `Connected`, after every reactivation and after a graphics pipeline reset. `monitors`
    /// follows the order of the last requested [`MonitorSpec`] list (one entry covering the whole
    /// desktop when no monitors were requested, or when the server did not apply the requested
    /// layout).
    Layout {
        desktop: (u32, u32),
        monitors: Vec<Rect>,
    },
    /// [`SharedFrame`] has new damage.
    FrameReady,
    PointerDefault,
    PointerHidden,
    PointerBitmap(Arc<PointerShape>),
    /// The server certificate could not be validated; the connection waits for `reply` before sending
    /// any credentials. A dropped `reply` counts as [`CertificateDecision::Reject`].
    CertificatePrompt {
        info: CertificateInfo,
        reply: async_channel::Sender<CertificateDecision>,
    },
    /// The connection dropped and the session is reconnecting, sent at every change of `status`.
    /// The desktop size and the last frame are kept: after a successful try, `SharedFrame` keeps the
    /// old pixels until the first graphics update of the new connection (or replaces them at once if
    /// the desktop size changed). A successful try is followed by `Connected` and `Layout` as on the
    /// first connection, a `Disconnect` command by `Ended`.
    Reconnecting {
        status: ReconnectStatus,
        /// Why the connection was lost, or why the previous attempt failed.
        reason: String,
    },
    /// Microsoft Entra ID sign-in needs the browser: open `url`, where the user signs in. At the
    /// end the browser hands the address it was sent to back to the session by itself, and
    /// `settled` closes. Where it can't, send `reply` that address, pasted by the user. Sent before
    /// connecting, and before a reconnect when the token can't be renewed. `problem` says why it is
    /// asked again. A dropped `reply` cancels the sign-in, which ends the session. Check a paste
    /// with [`is_entra_redirect`] before replying.
    EntraSignIn {
        url: String,
        problem: Option<String>,
        reply: async_channel::Sender<String>,
        /// Closes when the session no longer waits for this answer: close the dialog then.
        settled: async_channel::Receiver<()>,
    },
    /// Entra issued a refresh token, which keeps the sign-in for a later session. Sent only with
    /// [`ConnectParams::keep_entra_sign_in`], after every browser sign-in and renewal: Entra
    /// replaces the refresh token each time.
    EntraSignInKept {
        refresh_token: Password,
    },
    /// What a microphone or camera is doing, sent whenever that changes.
    Capture(CaptureActivity),
    /// Shared folders that aren't there, or didn't answer in time, so the connection goes without
    /// them. Sent before `Connected`, and on a reconnect only when the list changed.
    FoldersNotShared {
        names: Vec<String>,
    },
    /// The session ended. `error` is true when it ended because of a failure;
    /// `credentials_rejected` when that failure was the server rejecting the user name or password.
    Ended {
        reason: String,
        error: bool,
        credentials_rejected: bool,
    },
}

/// What the remote computer does with a local microphone or camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureActivity {
    pub kind: DeviceKind,
    /// A remote application has the device open (Windows opened the capture stream).
    pub requested: bool,
    /// The local device is open and its data goes to the remote computer.
    pub live: bool,
    /// Why the device is on but not live (missing device, open failure, stream that stopped).
    pub problem: Option<String>,
}

/// The server rejected the user name or password. Sits in the error chain of a failed connection.
#[derive(Debug)]
pub struct CredentialsRejected;

impl fmt::Display for CredentialsRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the server rejected the user name or password")
    }
}

impl std::error::Error for CredentialsRejected {}

/// The UI's handle to a running session.
#[derive(Debug, Clone)]
pub struct SessionHandle {
    commands: tokio::sync::mpsc::UnboundedSender<SessionCommand>,
    pub frame: Arc<SharedFrame>,
}

impl SessionHandle {
    /// Sends a command; silently ignored once the session has ended.
    pub fn send(&self, command: SessionCommand) {
        let _ = self.commands.send(command);
    }
}

/// Starts a session on a new thread.
///
/// Events are delivered on the returned channel; it closes after [`SessionEvent::Ended`].
///
/// # Errors
///
/// Returns the OS error if the session thread cannot be spawned.
pub fn start(
    params: ConnectParams,
) -> std::io::Result<(SessionHandle, async_channel::Receiver<SessionEvent>)> {
    let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
    let (event_tx, event_rx) = async_channel::unbounded();
    let frame = Arc::new(SharedFrame::default());
    let handle = SessionHandle {
        commands: command_tx,
        frame: Arc::clone(&frame),
    };
    std::thread::Builder::new()
        .name("rdp-session".to_owned())
        .spawn(move || run_thread(&params, command_rx, &event_tx, &frame))?;
    Ok((handle, event_rx))
}

/// Runs the session and always finishes with exactly one [`SessionEvent::Ended`], even on a panic.
fn run_thread(
    params: &ConnectParams,
    commands: tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    events: &async_channel::Sender<SessionEvent>,
    frame: &Arc<SharedFrame>,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Opened here, on the session thread and before the runtime: opening can block for seconds and
        // dropping joins the clipboard thread, so neither may happen on the UI thread. It stays alive
        // until the session ends.
        let (clipboard, clipboard_queue) = if params.clipboard {
            clipboard::Clipboard::open().unzip()
        } else {
            (None, None)
        };
        // Wakes the session loop to look at the microphone and camera again.
        let recheck = Arc::new(tokio::sync::Notify::new());
        let channels = connect::Channels {
            clipboard: clipboard.as_ref(),
            audio: params.audio.then(audio::SharedPlayback::new),
            microphone: params
                .microphone
                .is_some()
                .then(|| Microphone::new(events.clone(), Arc::clone(&recheck))),
            camera: params
                .camera
                .is_some()
                .then(|| Camera::new(events.clone(), Arc::clone(&recheck))),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| anyhow::Error::new(e).context("Could not start the session runtime"))?;
        runtime.block_on(run_session(
            params,
            &channels,
            clipboard_queue,
            commands,
            events,
            frame,
        ))
    }));
    let (reason, error, credentials_rejected) = match outcome {
        Ok(Ok(reason)) => (reason, false, false),
        Ok(Err(error)) => (
            format!("{error:#}"),
            true,
            error.chain().any(|cause| cause.is::<CredentialsRejected>()),
        ),
        Err(panic) => (
            format!(
                "The session crashed unexpectedly: {}",
                panic_message(&*panic)
            ),
            true,
            false,
        ),
    };
    let _ = events.send_blocking(SessionEvent::Ended {
        reason,
        error,
        credentials_rejected,
    });
}

/// Connects and runs the session, reconnecting after a network drop.
///
/// The first connection failing is reported as it is. After a session was established, a transport
/// failure (see [`reconnect::is_network_drop`]) starts an outage: attempts with a growing delay,
/// each step announced with [`SessionEvent::Reconnecting`], until the configured time runs out. The
/// outage ends only once a reconnected session stayed up for a while, so a server that accepts and
/// drops at once still runs out of time. Then, or at once with reconnecting off, the session stops
/// trying and waits for [`SessionCommand::RetryNow`] (a new outage) or `Disconnect`. A session
/// that locked ([`reconnect::SessionLocked`]) waits so at once: reconnecting by itself would undo
/// the lock.
///
/// A graphics pipeline failure (see [`fallback`]) gets a new connection at once; a second one within
/// ten minutes gets one with classic graphics, which the session then keeps. The clipboard bridge,
/// audio backend, command channel and [`SharedFrame`] outlive the attempts; the connection-specific
/// channel processors are created again for each connector.
async fn run_session(
    params: &ConnectParams,
    channels: &connect::Channels<'_>,
    mut clipboard_queue: Option<clipboard::ClipboardQueue>,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<SessionCommand>,
    events: &async_channel::Sender<SessionEvent>,
    frame: &Arc<SharedFrame>,
) -> anyhow::Result<String> {
    let limit = params.reconnect.limit();
    let mut carry = reconnect::Carryover {
        desired: reconnect::Desired::offering(params.microphone.as_ref(), params.camera.as_ref()),
        ..reconnect::Carryover::default()
    };
    // Why the connection was lost or the last attempt failed; `Some` while reconnecting.
    let mut lost: Option<String> = None;
    let mut outage: Option<reconnect::Outage> = None;
    // Turned off for the rest of the session once it failed repeatedly.
    let mut graphics_pipeline = params.graphics_pipeline;
    let mut graphics_health = fallback::GraphicsHealth::default();
    // Why the next connection starts at once, after a graphics pipeline failure.
    let mut refresh: Option<&str> = None;
    loop {
        let reason = refresh.take().map(str::to_owned).or_else(|| lost.clone());
        if let Some(reason) = &reason {
            let announce = |status| {
                let _ = events.try_send(SessionEvent::Reconnecting {
                    status,
                    reason: reason.clone(),
                });
            };
            if lost.is_some() {
                let now = tokio::time::Instant::now();
                let current = outage.get_or_insert_with(|| reconnect::Outage::new(now, limit));
                let delay = if params.reconnect.enabled {
                    current.next_delay(now)
                } else {
                    None
                };
                let stopped = current.stopped_status();
                match delay {
                    Some(delay) => tracing::info!(?delay, %reason, "reconnecting"),
                    None if stopped == ReconnectStatus::Locked => {
                        tracing::info!("the remote session locked; reconnecting when asked");
                    }
                    None if params.reconnect.enabled => {
                        tracing::warn!(%reason, "giving up on reconnecting until asked");
                    }
                    None => tracing::info!(%reason, "connection lost; reconnecting is off"),
                }
                match reconnect::wait_to_retry(
                    delay,
                    stopped,
                    &mut commands,
                    &mut carry.desired,
                    announce,
                )
                .await
                {
                    reconnect::Waited::Cancelled => {
                        tracing::info!("disconnect requested while waiting to reconnect");
                        return Ok(connected::CLOSED_REASON.to_owned());
                    }
                    // Asked to try again after stopping: a new outage with the full time.
                    reconnect::Waited::Retry { .. } if delay.is_none() => {
                        outage = Some(reconnect::Outage::new(tokio::time::Instant::now(), limit));
                    }
                    reconnect::Waited::Retry { offline } => {
                        if let Some(current) = &mut outage {
                            current.extend(offline);
                        }
                    }
                }
            }
            announce(ReconnectStatus::Connecting);
            // Whatever the old connection had queued does not belong to the new one.
            if let Some(queue) = &mut clipboard_queue {
                queue.discard_pending();
            }
        }
        let mut attempt_params = carry
            .desired
            .layout
            .as_ref()
            .map_or_else(|| params.clone(), |layout| layout.apply_to(params));
        attempt_params.graphics_pipeline = graphics_pipeline;
        let connected =
            match connect::connect(&attempt_params, channels, &mut commands, events, &mut carry)
                .await
            {
                Ok(connect::Outcome::Connected(connected)) => connected,
                Ok(connect::Outcome::Aborted) => return Ok(connected::CLOSED_REASON.to_owned()),
                Ok(connect::Outcome::CertificateRejected) => {
                    return Ok("Certificate not trusted".to_owned());
                }
                Ok(connect::Outcome::SignInCancelled) => return Ok("Sign-in cancelled".to_owned()),
                // Only a failed *re*connect attempt is retried; the first connection reports as
                // usual.
                Err(error) if reason.is_some() && reconnect::is_network_drop(&error) => {
                    let reason = format!("{error:#}");
                    tracing::warn!(%reason, "reconnect attempt failed");
                    lost = Some(reason);
                    continue;
                }
                Err(error) => return Err(error),
            };
        let started = tokio::time::Instant::now();
        let result = connected::run(
            *connected,
            &mut clipboard_queue,
            &mut commands,
            &mut carry,
            events,
            frame,
        )
        .await;
        if reconnect::is_healthy(started.elapsed()) {
            outage = None;
        }
        lost = None;
        match result {
            Err(error) if fallback::is_graphics_failure(&error) => {
                let reason = format!("{error:#}");
                match graphics_health.on_failure(tokio::time::Instant::now()) {
                    fallback::Recovery::Refresh => {
                        tracing::warn!(%reason, "graphics pipeline failed; connecting again");
                        refresh = Some("Refreshing the picture after a graphics error");
                    }
                    fallback::Recovery::FallBack => {
                        tracing::warn!(
                            %reason,
                            "graphics pipeline failed again; switching to classic graphics for this session"
                        );
                        graphics_pipeline = false;
                        refresh =
                            Some("Switching to classic graphics after repeated graphics errors");
                    }
                }
            }
            Err(error) if reconnect::is_network_drop(&error) => {
                let reason = format!("{error:#}");
                tracing::warn!(%reason, "connection lost");
                lost = Some(reason);
            }
            Err(error) if error.is::<reconnect::SessionLocked>() => {
                lost = Some("Reconnect to sign in again.".to_owned());
                outage
                    .get_or_insert_with(|| {
                        reconnect::Outage::new(tokio::time::Instant::now(), limit)
                    })
                    .lock();
            }
            result => return result,
        }
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown error")
}
