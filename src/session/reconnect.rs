//! Automatic reconnect: which failures are worth retrying, the backoff, and what a new connection
//! inherits from the one that dropped.
//!
//! The decisions here are pure so they can be unit tested: [`Reconnector`] decides what follows a
//! connection that ended or failed, and `run_session` in `mod.rs` does the waiting and connecting.

use ironrdp::pdu::rdp::session_info::ServerAutoReconnect;
use std::io;
use std::ops::ControlFlow;
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

use super::devices::CaptureWish;
use super::entra::Entra;
use super::graphics::fallback::{self, GraphicsHealth, Recovery};
use super::layout;
use super::resize::Request;
use super::{
    ConnectParams, DeviceChoice, DeviceKind, MonitorSpec, Reconnect, ReconnectStatus,
    SessionCommand, SessionEnd,
};
use crate::capture::PerKind;

/// Delays before attempts 1, 2, 3, ...; the last one repeats.
const BACKOFF: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(15),
];

/// How long to wait before reconnect attempt number `attempt` (counting from 1).
pub(super) fn backoff(attempt: u32) -> Duration {
    let index = usize::try_from(attempt.saturating_sub(1)).unwrap_or(usize::MAX);
    BACKOFF[index.min(BACKOFF.len() - 1)]
}

/// Whether an I/O failure means the network (not the server's decision) ended the connection.
fn is_transient(kind: io::ErrorKind) -> bool {
    use io::ErrorKind::{
        AddrNotAvailable, BrokenPipe, ConnectionAborted, ConnectionRefused, ConnectionReset,
        HostUnreachable, NetworkDown, NetworkUnreachable, NotConnected, TimedOut, UnexpectedEof,
    };
    matches!(
        kind,
        UnexpectedEof
            | ConnectionReset
            | ConnectionAborted
            | BrokenPipe
            | TimedOut
            | ConnectionRefused
            | NotConnected
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
            | AddrNotAvailable
    )
}

/// Whether `error` is a transport failure that a new connection may get past.
///
/// This is typed, not textual: the error chain must contain an [`io::Error`] of a transient kind. The
/// engine keeps that `io::Error` in the chain (or builds one with the right kind, for resolve and
/// connect failures and handshake timeouts) wherever a network problem is reported. Authentication
/// failures, rejected certificates, negotiation refusals, protocol errors and graceful server
/// disconnects (which are not errors at all) never contain one. A connection that dies during sign-in
/// is deliberately reported without one: it usually means the credentials were rejected.
pub(super) fn is_network_drop(error: &anyhow::Error) -> bool {
    transient_kind_in(error.as_ref()).is_some()
}

/// A network failure as an error that keeps an [`io::Error`] of `kind` in the chain, so that
/// [`is_network_drop`] can recognise it.
pub(super) fn net_error(kind: io::ErrorKind, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(io::Error::new(kind, message.into()))
}

/// The kind of the first transient [`io::Error`] in a `source()` chain, if any.
pub(super) fn transient_kind_in(
    error: &(dyn std::error::Error + 'static),
) -> Option<io::ErrorKind> {
    anyhow::Chain::new(error).find_map(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .map(io::Error::kind)
            .filter(|&kind| is_transient(kind))
    })
}

/// Renders an error and its sources as one line.
pub(super) fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    anyhow::Chain::new(error)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// How long a re-established session must stay up to end the outage.
const HEALTHY_UPTIME: Duration = Duration::from_secs(10);

/// How long after the network changes to try again: addresses, routes and DNS arrive in a burst.
const NETWORK_SETTLE: Duration = Duration::from_secs(1);

/// The connection ended because the remote session locked. Sits in the error chain: the session
/// then waits for the user to reconnect ([`Outage::lock`]), which signs in again. Reconnecting by
/// itself would undo the lock.
#[derive(Debug)]
pub(super) struct SessionLocked;

impl std::fmt::Display for SessionLocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The remote session locked")
    }
}

impl std::error::Error for SessionLocked {}

/// Whether a session that lasted `uptime` ended the outage before it. A server that accepts the
/// connection and drops it again at once must not, or the backoff would never grow and the time
/// limit would never run out.
fn is_healthy(uptime: Duration) -> bool {
    uptime >= HEALTHY_UPTIME
}

/// One stretch without a working connection: from the drop until a reconnected session proves
/// healthy. It counts the attempts for the backoff and ends at a deadline, pushed back by any time
/// spent without a network. A locked outage ([`SessionLocked`]) waits for the user from the start.
#[derive(Debug)]
struct Outage {
    deadline: Instant,
    attempts: u32,
    locked: bool,
}

impl Outage {
    fn new(now: Instant, limit: Duration) -> Self {
        Self {
            deadline: now + limit,
            attempts: 0,
            locked: false,
        }
    }

    /// Counts the next attempt and returns how long to wait before it, or `None` once the time
    /// limit has run out or the outage is locked.
    fn next_delay(&mut self, now: Instant) -> Option<Duration> {
        if self.locked || now >= self.deadline {
            return None;
        }
        self.attempts += 1;
        Some(backoff(self.attempts))
    }

    /// The remote session locked: no more attempts until the user asks for one, which starts a new
    /// outage.
    fn lock(&mut self) {
        self.locked = true;
    }

    /// What the session shows while it waits for the user.
    fn stopped_status(&self) -> ReconnectStatus {
        if self.locked {
            ReconnectStatus::Locked
        } else {
            ReconnectStatus::Stopped
        }
    }

    /// Time spent without a network doesn't count against the limit.
    fn extend(&mut self, offline: Duration) {
        self.deadline += offline;
    }
}

/// What the session does before its next connection.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    /// Connect now. `reason` says why a connection starts again at once (after a graphics pipeline
    /// failure); `None` for the first connection.
    Connect { reason: Option<String> },
    /// Wait, then connect: `reason` is why the connection was lost or the last attempt failed.
    /// `delay` is the backoff; `None` waits for the user, announced as `stopped`.
    Wait {
        reason: String,
        delay: Option<Duration>,
        stopped: ReconnectStatus,
    },
}

/// Why the next connection replaces an earlier one.
#[derive(Debug)]
enum Pending {
    /// A graphics pipeline failure: connect again at once, for this reason.
    Refresh(&'static str),
    /// The connection was lost or the last attempt failed, for this reason: wait first.
    Lost(String),
}

/// What follows each connection of a session: another one at once, one after a wait, or the end.
///
/// The first connection failing is reported as it is. After a session was established, a transport
/// failure (see [`is_network_drop`]) starts an [`Outage`]: attempts with a growing delay until the
/// configured time runs out. The outage ends only once a reconnected session stayed up for a
/// while, so a server that accepts and drops at once still runs out of time. Then, or at once with
/// reconnecting off, the session stops trying and waits for the user, which starts a new outage. A
/// session that locked ([`SessionLocked`]) waits so at once: reconnecting by itself would undo the
/// lock.
///
/// A graphics pipeline failure (see [`fallback`]) gets a new connection at once; a second one within
/// ten minutes gets one with classic graphics, which the session then keeps.
#[derive(Debug)]
pub(super) struct Reconnector {
    policy: Reconnect,
    /// Why the next connection replaces an earlier one: set when a connection ends or an attempt
    /// fails, taken by `next`.
    pending: Option<Pending>,
    outage: Option<Outage>,
    /// The last [`Next::Wait`] waited for the user: the retry that ends it starts a new outage.
    stopped: bool,
    /// Turned off for the rest of the session once it failed repeatedly.
    graphics_pipeline: bool,
    /// Whether the next connection offers UDP. Turned off for the rest of the session when the
    /// UDP transport dies after Soft-Sync moved channels to it.
    udp: bool,
    graphics_health: GraphicsHealth,
    /// A session was established, so failed attempts on the network are retried.
    established: bool,
}

impl Reconnector {
    pub(super) fn new(policy: Reconnect, graphics_pipeline: bool, udp: bool) -> Self {
        Self {
            policy,
            pending: None,
            outage: None,
            stopped: false,
            graphics_pipeline,
            udp,
            graphics_health: GraphicsHealth::default(),
            established: false,
        }
    }

    /// Whether the next connection offers the graphics pipeline.
    pub(super) fn graphics_pipeline(&self) -> bool {
        self.graphics_pipeline
    }

    /// Whether the next connection offers the UDP transport.
    pub(super) fn udp(&self) -> bool {
        self.udp
    }

    /// UDP is unavailable for the rest of this session; later connections announce no UDP.
    pub(super) fn udp_unavailable(&mut self) {
        self.udp = false;
    }

    /// The current outage, starting one at `now` if there is none.
    fn outage(&mut self, now: Instant) -> &mut Outage {
        let limit = self.policy.limit();
        self.outage.get_or_insert_with(|| Outage::new(now, limit))
    }

    /// What to do before the next connection, counting an attempt of the outage if it waits.
    pub(super) fn next(&mut self, now: Instant) -> Next {
        let reason = match self.pending.take() {
            None => return Next::Connect { reason: None },
            Some(Pending::Refresh(reason)) => {
                return Next::Connect {
                    reason: Some(reason.to_owned()),
                };
            }
            Some(Pending::Lost(reason)) => reason,
        };
        let enabled = self.policy.enabled;
        let outage = self.outage(now);
        let delay = if enabled {
            outage.next_delay(now)
        } else {
            None
        };
        let stopped = outage.stopped_status();
        self.stopped = delay.is_none();
        match delay {
            Some(delay) => tracing::info!(?delay, %reason, "reconnecting"),
            None if stopped == ReconnectStatus::Locked => {
                tracing::info!("the remote session locked; reconnecting when asked");
            }
            None if enabled => tracing::warn!(%reason, "giving up on reconnecting until asked"),
            None => tracing::info!(%reason, "connection lost; reconnecting is off"),
        }
        Next::Wait {
            reason,
            delay,
            stopped,
        }
    }

    /// The wait of [`Next::Wait`] ended in a retry, `offline` of it without a network. A retry
    /// the user asked for after the session stopped trying starts a new outage with the full time;
    /// otherwise time offline doesn't count against the limit.
    pub(super) fn waited(&mut self, offline: Duration, now: Instant) {
        if self.stopped {
            self.outage = None;
            self.outage(now);
        } else if let Some(outage) = &mut self.outage {
            outage.extend(offline);
        }
    }

    /// A connection attempt failed with `error`. A reconnect that failed on the network is tried
    /// again; any other failure ends the session, the first connection's included.
    pub(super) fn attempt_failed(&mut self, error: anyhow::Error) -> ControlFlow<anyhow::Error> {
        if !self.established || !is_network_drop(&error) {
            return ControlFlow::Break(error);
        }
        let reason = format!("{error:#}");
        tracing::warn!(%reason, "reconnect attempt failed");
        self.pending = Some(Pending::Lost(reason));
        ControlFlow::Continue(())
    }

    /// A connected session ended with `result` after `uptime`. A graphics pipeline failure, a
    /// network drop and a locked session lead to another connection; anything else is the end.
    pub(super) fn session_ended(
        &mut self,
        result: anyhow::Result<SessionEnd>,
        uptime: Duration,
        now: Instant,
    ) -> ControlFlow<anyhow::Result<SessionEnd>> {
        self.established = true;
        if is_healthy(uptime) {
            self.outage = None;
        }
        let error = match result {
            Ok(end) => return ControlFlow::Break(Ok(end)),
            Err(error) => error,
        };
        let pending = if super::udp::is_udp_failure(&error) {
            let reason = format!("{error:#}");
            tracing::warn!(%reason, "UDP transport failed; falling back to TCP");
            self.udp_unavailable();
            Pending::Refresh("Reconnecting over TCP after the UDP transport failed")
        } else if fallback::is_graphics_failure(&error) {
            let reason = format!("{error:#}");
            match self.graphics_health.on_failure(now) {
                Recovery::Refresh => {
                    tracing::warn!(%reason, "graphics pipeline failed; connecting again");
                    Pending::Refresh("Refreshing the picture after a graphics error")
                }
                Recovery::FallBack => {
                    tracing::warn!(
                        %reason,
                        "graphics pipeline failed again; switching to classic graphics for this session"
                    );
                    self.graphics_pipeline = false;
                    Pending::Refresh("Switching to classic graphics after repeated graphics errors")
                }
            }
        } else if is_network_drop(&error) {
            let reason = format!("{error:#}");
            tracing::warn!(%reason, "connection lost");
            Pending::Lost(reason)
        } else if error.is::<SessionLocked>() {
            self.outage(now).lock();
            Pending::Lost("Reconnect to sign in again.".to_owned())
        } else {
            return ControlFlow::Break(Err(error));
        };
        self.pending = Some(pending);
        ControlFlow::Continue(())
    }
}

/// The latest window layout the UI asked for, as it was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Wanted {
    Single {
        width: u32,
        height: u32,
        scale_factor: u32,
    },
    Monitors(Vec<MonitorSpec>),
}

impl Wanted {
    /// The normalized request to hand the resizer.
    pub fn to_request(&self) -> Option<Request> {
        match self {
            Self::Single {
                width,
                height,
                scale_factor,
            } => Some(Request::single(*width, *height, *scale_factor)),
            Self::Monitors(specs) => Request::monitors(specs),
        }
    }

    /// `base` with the connect-time layout replaced by this one.
    pub fn apply_to(&self, base: &ConnectParams) -> ConnectParams {
        let mut params = base.clone();
        match self {
            Self::Single {
                width,
                height,
                scale_factor,
            } => {
                if let Request::Single(size) = Request::single(*width, *height, *scale_factor) {
                    params.desktop_size = (
                        layout::saturating_u16(size.width),
                        layout::saturating_u16(size.height),
                    );
                    params.scale_factor = size.scale;
                    params.monitors = None;
                }
            }
            Self::Monitors(specs) => params.monitors = Some(specs.clone()),
        }
        params
    }
}

/// What the UI last asked for that outlives a connection: applied when a connection becomes active
/// and again after a reactivation.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct Desired {
    /// The latest layout (resize or monitor list).
    pub layout: Option<Wanted>,
    /// No window shows the desktop (`SessionCommand::SetVisible(false)`).
    pub hidden: bool,
    /// The computer has no network (`SessionCommand::NetworkChanged`).
    pub offline: bool,
    /// The microphone and the camera, off until the UI turns them on (`SessionCommand::SetCapture`),
    /// by [`Desired::capture`].
    capture: PerKind<CaptureWish>,
}

/// What [`Desired::absorb`] made of a command.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Absorbed {
    /// A layout command: the normalized request to hand the resizer.
    Layout(Request),
    /// A command `Desired` tracks, noted with nothing to send (visibility, network, or a monitor list
    /// that cannot be used, which keeps the previous layout).
    Noted,
    /// A command `Desired` doesn't track.
    Unrelated,
}

impl Desired {
    /// The state before the UI has said anything: layout unknown, microphone and camera off, on the
    /// device the connection parameters chose (so the camera advertised at connect is the one
    /// the user will turn on).
    pub(super) fn offering(
        microphone: Option<&DeviceChoice>,
        camera: Option<&DeviceChoice>,
    ) -> Self {
        let wish = |choice: Option<&DeviceChoice>| CaptureWish {
            on: false,
            device: choice.cloned().unwrap_or_default(),
        };
        Self {
            capture: PerKind::new(|kind| match kind {
                DeviceKind::Microphone => wish(microphone),
                DeviceKind::Camera => wish(camera),
            }),
            ..Self::default()
        }
    }

    /// What the UI last asked of the microphone or camera.
    pub(super) fn capture(&self, kind: DeviceKind) -> &CaptureWish {
        &self.capture[kind]
    }

    /// Notes a layout, visibility, network, microphone or camera command.
    pub(super) fn absorb(&mut self, command: &SessionCommand) -> Absorbed {
        let wanted = match command {
            SessionCommand::Resize {
                width,
                height,
                scale_factor,
            } => Wanted::Single {
                width: *width,
                height: *height,
                scale_factor: *scale_factor,
            },
            SessionCommand::SetMonitors(specs) => Wanted::Monitors(specs.clone()),
            SessionCommand::SetVisible(visible) => {
                self.hidden = !visible;
                return Absorbed::Noted;
            }
            SessionCommand::NetworkChanged { available } => {
                self.offline = !available;
                return Absorbed::Noted;
            }
            SessionCommand::SetCapture { kind, on, device } => {
                self.capture[*kind] = CaptureWish {
                    on: *on,
                    device: device.clone(),
                };
                return Absorbed::Noted;
            }
            _ => return Absorbed::Unrelated,
        };
        let Some(request) = wanted.to_request() else {
            return Absorbed::Noted;
        };
        self.layout = Some(wanted);
        Absorbed::Layout(request)
    }
}

/// What a new connection inherits from the previous ones.
#[derive(Debug, Default)]
pub(super) struct Carryover {
    /// The latest layout and visibility the UI asked for.
    pub desired: Desired,
    /// SHA-256 of a certificate the user accepted for this session only.
    pub accepted_certificate: Option<String>,
    /// The server's latest auto-reconnect cookie (MS-RDPBCGR 1.3.1.5), sent in the Client Info of a
    /// reconnect so the server reattaches the session without a new logon. The server replaces it
    /// on every connection and hourly, and a stale cookie only means a normal logon. Its `Debug`
    /// hides the secret.
    pub auto_reconnect_cookie: Option<ServerAutoReconnect>,
    /// The shared folders last reported missing ([`super::SessionEvent::FoldersNotShared`]).
    pub missing_folders: Vec<String>,
    /// The Microsoft Entra ID key and token, once made: a reconnect reuses or renews the token.
    pub entra: Option<Entra>,
    /// UDP failed during this session (a bootstrap, or the tunnel before Soft-Sync moved channels
    /// to it): reconnects announce no UDP.
    pub udp_unavailable: bool,
}

/// How waiting for the next attempt ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Waited {
    /// Try now. `offline` is how long the computer had no network meanwhile.
    Retry { offline: Duration },
    /// The user disconnected, or the UI went away.
    Cancelled,
}

/// Waits before the next attempt, remembering layout, visibility and network commands and dropping
/// input. `delay` is the backoff; `None` means the session stopped trying and waits for
/// `RetryNow`, announced as `stopped`. `announce` hears every change of status.
///
/// While the computer has no network the backoff pauses. A network change (coming back, a new
/// address, a VPN) shortens the wait to [`NETWORK_SETTLE`], and `RetryNow` ends it.
pub(super) async fn wait_to_retry(
    delay: Option<Duration>,
    stopped: ReconnectStatus,
    commands: &mut UnboundedReceiver<SessionCommand>,
    desired: &mut Desired,
    mut announce: impl FnMut(ReconnectStatus),
) -> Waited {
    let mut deadline = delay.map(|delay| Instant::now() + delay);
    let mut offline = Duration::ZERO;
    let mut offline_since = None;
    // Set by a network change: try again this soon after it.
    let mut settle_at = None;
    let mut announced = None;
    loop {
        let now = Instant::now();
        let waiting_offline = deadline.is_some() && desired.offline;
        match (waiting_offline, offline_since) {
            (true, None) => offline_since = Some(now),
            (false, Some(since)) => {
                // The backoff was paused meanwhile.
                let paused = now.duration_since(since);
                offline += paused;
                deadline = deadline.map(|at| at + paused);
                offline_since = None;
            }
            _ => {}
        }
        if let Some(settled) = settle_at.take() {
            deadline = deadline.map(|at: Instant| at.min(settled));
        }
        let status = match deadline {
            None => stopped,
            Some(_) if waiting_offline => ReconnectStatus::Offline,
            Some(at) => ReconnectStatus::Waiting(at.saturating_duration_since(now)),
        };
        // Announced again only when the status or the deadline changed, not as time passes.
        let key = (std::mem::discriminant(&status), deadline);
        if announced != Some(key) {
            announced = Some(key);
            announce(status);
        }
        let timer = deadline.filter(|_| !waiting_offline);
        tokio::select! {
            () = sleep_until(timer) => break,
            command = commands.recv() => match command {
                None | Some(SessionCommand::Disconnect) => return Waited::Cancelled,
                Some(SessionCommand::RetryNow) => break,
                Some(command) => {
                    let network = matches!(command, SessionCommand::NetworkChanged { .. });
                    desired.absorb(&command);
                    if network && !desired.offline {
                        settle_at = Some(Instant::now() + NETWORK_SETTLE);
                    }
                }
            },
        }
    }
    if let Some(since) = offline_since {
        offline += Instant::now().duration_since(since);
    }
    Waited::Retry { offline }
}

/// Sleeps until `at`, or forever without one.
pub(super) async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    fn io_error(kind: io::ErrorKind) -> anyhow::Error {
        anyhow::Error::new(io::Error::new(kind, "boom"))
    }

    fn params() -> ConnectParams {
        ConnectParams::for_tests()
    }

    fn spec(x: i32, width: u32) -> MonitorSpec {
        MonitorSpec {
            x,
            y: 0,
            width,
            height: 1080,
            scale: 100,
        }
    }

    #[test]
    fn backoff_grows_then_caps() {
        let secs: Vec<u64> = (1..=8).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 15, 15, 15, 15]);
        assert_eq!(backoff(0).as_secs(), 1);
        assert_eq!(backoff(u32::MAX).as_secs(), 15);
    }

    #[test]
    fn transport_failures_are_network_drops() {
        for kind in [
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::TimedOut,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::HostUnreachable,
            io::ErrorKind::NetworkUnreachable,
        ] {
            assert!(is_network_drop(&io_error(kind)), "{kind:?}");
        }
    }

    #[test]
    fn context_does_not_hide_the_cause() {
        let error = Err::<(), _>(io::Error::from(io::ErrorKind::BrokenPipe))
            .context("Sending data failed")
            .context("outer")
            .unwrap_err();
        assert!(is_network_drop(&error));
    }

    #[test]
    fn other_failures_are_final() {
        assert!(!is_network_drop(&anyhow::anyhow!(
            "Authentication failed: check the username"
        )));
        assert!(!is_network_drop(&io_error(io::ErrorKind::InvalidData)));
        assert!(!is_network_drop(&io_error(io::ErrorKind::PermissionDenied)));
        assert!(!is_network_drop(&io_error(io::ErrorKind::Other)));
        let wrapped = io_error(io::ErrorKind::InvalidData).context("TLS handshake failed");
        assert!(!is_network_drop(&wrapped));
    }

    #[test]
    fn finds_transient_kind_in_a_source_chain() {
        #[derive(Debug)]
        struct Outer(io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("outer")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let reset = Outer(io::Error::from(io::ErrorKind::ConnectionReset));
        assert_eq!(
            transient_kind_in(&reset),
            Some(io::ErrorKind::ConnectionReset)
        );
        let invalid = Outer(io::Error::from(io::ErrorKind::InvalidData));
        assert_eq!(transient_kind_in(&invalid), None);
    }

    #[test]
    fn only_a_session_that_stays_up_ends_the_outage() {
        assert!(!is_healthy(Duration::from_millis(200)));
        assert!(!is_healthy(Duration::from_secs(9)));
        assert!(is_healthy(HEALTHY_UPTIME));
    }

    #[test]
    fn an_outage_backs_off_until_its_time_runs_out() {
        let start = Instant::now();
        let mut outage = Outage::new(start, Duration::from_secs(60));
        let delays: Vec<u64> = (0..6)
            .map(|_| outage.next_delay(start).unwrap().as_secs())
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 15, 15]);
        assert!(outage.next_delay(start + Duration::from_secs(59)).is_some());
        assert_eq!(outage.next_delay(start + Duration::from_secs(60)), None);
        outage.extend(Duration::from_secs(30));
        assert!(outage.next_delay(start + Duration::from_secs(80)).is_some());
        assert_eq!(outage.next_delay(start + Duration::from_secs(90)), None);
    }

    #[test]
    fn a_locked_outage_waits_for_the_user() {
        let start = Instant::now();
        let mut outage = Outage::new(start, Duration::from_secs(60));
        assert_eq!(outage.stopped_status(), ReconnectStatus::Stopped);
        outage.lock();
        assert_eq!(outage.next_delay(start), None);
        assert_eq!(outage.stopped_status(), ReconnectStatus::Locked);
    }

    const POLICY: Reconnect = Reconnect {
        enabled: true,
        minutes: 1,
    };

    fn dropped() -> anyhow::Error {
        io_error(io::ErrorKind::ConnectionReset)
    }

    fn graphics_failed() -> anyhow::Error {
        anyhow::Error::new(fallback::GraphicsFailed("decode".to_owned()))
    }

    /// A reconnector whose first session was established and ended after a while with `error`.
    fn ended_with(policy: Reconnect, error: anyhow::Error, now: Instant) -> Reconnector {
        let mut reconnector = Reconnector::new(policy, true, true);
        reconnector.next(now);
        assert!(ends_again(&mut reconnector, error, HEALTHY_UPTIME, now));
        reconnector
    }

    /// Whether a session that failed with `error` after `uptime` leads to another connection.
    fn ends_again(
        reconnector: &mut Reconnector,
        error: anyhow::Error,
        uptime: Duration,
        now: Instant,
    ) -> bool {
        reconnector
            .session_ended(Err(error), uptime, now)
            .is_continue()
    }

    /// The delay and status of the wait `next` asks for; panics on a connect.
    fn wait(reconnector: &mut Reconnector, now: Instant) -> (Option<Duration>, ReconnectStatus) {
        match reconnector.next(now) {
            Next::Wait { delay, stopped, .. } => (delay, stopped),
            next @ Next::Connect { .. } => panic!("expected a wait, got {next:?}"),
        }
    }

    #[test]
    fn the_first_connection_failing_ends_the_session() {
        let mut reconnector = Reconnector::new(POLICY, true, true);
        assert_eq!(
            reconnector.next(Instant::now()),
            Next::Connect { reason: None }
        );
        assert!(reconnector.attempt_failed(dropped()).is_break());
    }

    #[test]
    fn a_normal_end_or_a_final_failure_ends_the_session() {
        let mut reconnector = Reconnector::new(POLICY, true, true);
        let now = Instant::now();
        let ended = reconnector.session_ended(Ok(SessionEnd::Disconnected), Duration::ZERO, now);
        assert!(matches!(
            ended,
            ControlFlow::Break(Ok(SessionEnd::Disconnected))
        ));
        let failed = reconnector.session_ended(Err(anyhow::anyhow!("bad")), Duration::ZERO, now);
        assert!(matches!(failed, ControlFlow::Break(Err(_))));
    }

    #[test]
    fn a_dropped_connection_backs_off_and_retries_network_failures() {
        let now = Instant::now();
        let mut reconnector = ended_with(POLICY, dropped(), now);
        assert_eq!(
            wait(&mut reconnector, now),
            (Some(backoff(1)), ReconnectStatus::Stopped)
        );
        reconnector.waited(Duration::ZERO, now);
        assert!(reconnector.attempt_failed(dropped()).is_continue());
        assert_eq!(wait(&mut reconnector, now).0, Some(backoff(2)));
        // A reconnect that fails for another reason is final.
        assert!(
            reconnector
                .attempt_failed(anyhow::anyhow!("refused"))
                .is_break()
        );
    }

    #[test]
    fn the_outage_ends_only_after_a_healthy_session() {
        let now = Instant::now();
        let mut reconnector = ended_with(POLICY, dropped(), now);
        assert_eq!(wait(&mut reconnector, now).0, Some(backoff(1)));
        // Dropped again at once: the backoff keeps growing.
        assert!(ends_again(
            &mut reconnector,
            dropped(),
            Duration::from_secs(1),
            now
        ));
        assert_eq!(wait(&mut reconnector, now).0, Some(backoff(2)));
        assert!(ends_again(&mut reconnector, dropped(), HEALTHY_UPTIME, now));
        assert_eq!(wait(&mut reconnector, now).0, Some(backoff(1)));
    }

    #[test]
    fn after_the_time_runs_out_a_retry_starts_a_new_outage() {
        let start = Instant::now();
        let mut reconnector = ended_with(POLICY, dropped(), start);
        wait(&mut reconnector, start);
        assert!(reconnector.attempt_failed(dropped()).is_continue());
        let late = start + POLICY.limit();
        assert_eq!(
            wait(&mut reconnector, late),
            (None, ReconnectStatus::Stopped)
        );
        reconnector.waited(Duration::ZERO, late);
        assert!(reconnector.attempt_failed(dropped()).is_continue());
        assert_eq!(wait(&mut reconnector, late).0, Some(backoff(1)));
    }

    #[test]
    fn with_reconnecting_off_a_drop_waits_for_the_user() {
        let policy = Reconnect {
            enabled: false,
            ..POLICY
        };
        let now = Instant::now();
        let mut reconnector = ended_with(policy, dropped(), now);
        assert_eq!(
            wait(&mut reconnector, now),
            (None, ReconnectStatus::Stopped)
        );
    }

    #[test]
    fn a_locked_session_waits_for_the_user() {
        let now = Instant::now();
        let mut reconnector = ended_with(POLICY, anyhow::Error::new(SessionLocked), now);
        assert_eq!(wait(&mut reconnector, now), (None, ReconnectStatus::Locked));
    }

    #[test]
    fn graphics_failures_refresh_then_fall_back_to_classic_graphics() {
        let now = Instant::now();
        let mut reconnector = ended_with(POLICY, graphics_failed(), now);
        assert!(matches!(
            reconnector.next(now),
            Next::Connect { reason: Some(_) }
        ));
        assert!(reconnector.graphics_pipeline());
        // A failed refresh on the network is retried like any reconnect.
        assert!(reconnector.attempt_failed(dropped()).is_continue());
        assert_eq!(wait(&mut reconnector, now).0, Some(backoff(1)));
        assert!(ends_again(
            &mut reconnector,
            graphics_failed(),
            HEALTHY_UPTIME,
            now
        ));
        assert!(matches!(
            reconnector.next(now),
            Next::Connect { reason: Some(_) }
        ));
        assert!(!reconnector.graphics_pipeline());
    }

    #[test]
    fn a_udp_failure_reconnects_over_tcp_at_once() {
        let now = Instant::now();
        let mut reconnector = Reconnector::new(POLICY, true, true);
        reconnector.next(now);
        assert!(ends_again(
            &mut reconnector,
            anyhow::Error::new(super::super::udp::UdpFailed("closed".to_owned())),
            HEALTHY_UPTIME,
            now
        ));
        assert!(matches!(
            reconnector.next(now),
            Next::Connect { reason: Some(_) }
        ));
        assert!(!reconnector.udp());
        assert!(reconnector.graphics_pipeline());
    }

    #[test]
    fn a_bootstrap_failure_keeps_udp_off_across_reconnects_and_user_retries() {
        let now = Instant::now();
        let mut reconnector = Reconnector::new(POLICY, true, true);
        reconnector.next(now);
        reconnector.udp_unavailable();
        assert!(!reconnector.udp());

        // An ordinary network drop reconnects without UDP.
        assert!(ends_again(&mut reconnector, dropped(), HEALTHY_UPTIME, now));
        assert_eq!(
            wait(&mut reconnector, now),
            (Some(backoff(1)), ReconnectStatus::Stopped)
        );
        reconnector.waited(Duration::ZERO, now);
        assert!(matches!(reconnector.next(now), Next::Connect { .. }));
        assert!(!reconnector.udp());

        // A locked session waits for the user; RetryNow does not bring UDP back.
        let mut locked = Reconnector::new(POLICY, true, true);
        locked.next(now);
        locked.udp_unavailable();
        assert!(ends_again(
            &mut locked,
            anyhow::Error::new(SessionLocked),
            HEALTHY_UPTIME,
            now
        ));
        assert_eq!(wait(&mut locked, now), (None, ReconnectStatus::Locked));
        locked.waited(Duration::ZERO, now);
        assert!(matches!(locked.next(now), Next::Connect { .. }));
        assert!(!locked.udp());

        // RetryNow after giving up with reconnecting off also keeps UDP off.
        let off = Reconnect {
            enabled: false,
            ..POLICY
        };
        let mut stopped = Reconnector::new(off, true, true);
        stopped.next(now);
        stopped.udp_unavailable();
        assert!(ends_again(&mut stopped, dropped(), HEALTHY_UPTIME, now));
        assert_eq!(wait(&mut stopped, now), (None, ReconnectStatus::Stopped));
        stopped.waited(Duration::ZERO, now);
        assert!(matches!(stopped.next(now), Next::Connect { .. }));
        assert!(!stopped.udp());
    }

    #[test]
    fn layout_and_visibility_commands_are_remembered_newest_wins() {
        let mut desired = Desired::default();
        assert_eq!(
            desired.absorb(&SessionCommand::SendKeys(
                crate::session::KeyCombo::CtrlAltDel
            )),
            Absorbed::Unrelated
        );
        assert_eq!(desired, Desired::default());
        let resize = desired.absorb(&SessionCommand::Resize {
            width: 1001,
            height: 600,
            scale_factor: 100,
        });
        assert!(matches!(resize, Absorbed::Layout(Request::Single(size)) if size.width % 2 == 0));
        let monitors = desired.absorb(&SessionCommand::SetMonitors(vec![spec(0, 800)]));
        assert!(matches!(monitors, Absorbed::Layout(Request::Monitors(_))));
        assert_eq!(desired.layout, Some(Wanted::Monitors(vec![spec(0, 800)])));
        // An empty monitor list is ignored and keeps the previous layout.
        assert_eq!(
            desired.absorb(&SessionCommand::SetMonitors(Vec::new())),
            Absorbed::Noted
        );
        assert_eq!(desired.layout, Some(Wanted::Monitors(vec![spec(0, 800)])));

        assert_eq!(
            desired.absorb(&SessionCommand::SetVisible(false)),
            Absorbed::Noted
        );
        assert!(desired.hidden);
        desired.absorb(&SessionCommand::SetVisible(true));
        assert!(!desired.hidden);
    }

    #[test]
    fn the_first_connection_offers_the_device_the_parameters_chose() {
        let (mic, cam) = (DeviceKind::Microphone, DeviceKind::Camera);
        let chosen = DeviceChoice::Device("cam.a".into());
        let desired = Desired::offering(None, Some(&chosen));
        assert_eq!(desired.capture(mic), &CaptureWish::default());
        assert_eq!(
            desired.capture(cam),
            &CaptureWish {
                on: false,
                device: chosen,
            }
        );
    }

    #[test]
    fn microphone_and_camera_start_off_and_the_latest_command_wins() {
        let mut desired = Desired::default();
        let (mic, cam) = (DeviceKind::Microphone, DeviceKind::Camera);
        assert!(!desired.capture(mic).on && !desired.capture(cam).on);
        let choice = DeviceChoice::Device("mic.a".into());
        assert_eq!(
            desired.absorb(&SessionCommand::SetCapture {
                kind: mic,
                on: true,
                device: choice.clone(),
            }),
            Absorbed::Noted
        );
        assert_eq!(
            desired.absorb(&SessionCommand::SetCapture {
                kind: cam,
                on: true,
                device: DeviceChoice::Default,
            }),
            Absorbed::Noted
        );
        assert!(desired.capture(mic).on && desired.capture(cam).on);
        assert_eq!(desired.capture(mic).device, choice);
        desired.absorb(&SessionCommand::SetCapture {
            kind: mic,
            on: false,
            device: DeviceChoice::Default,
        });
        assert!(!desired.capture(mic).on);
        assert_eq!(desired.capture(mic).device, DeviceChoice::Default);
        assert!(desired.capture(cam).on, "the camera is independent");
    }

    #[tokio::test(start_paused = true)]
    async fn capture_commands_are_remembered_while_waiting_to_reconnect() {
        use crate::session::DeviceChoice;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut desired = Desired::default();
        tx.send(SessionCommand::SetCapture {
            kind: DeviceKind::Camera,
            on: true,
            device: DeviceChoice::Device("cam.a".into()),
        })
        .unwrap();
        tx.send(SessionCommand::RetryNow).unwrap();
        wait_to_retry(
            None,
            ReconnectStatus::Stopped,
            &mut rx,
            &mut desired,
            |_| {},
        )
        .await;
        let wish = desired.capture(DeviceKind::Camera);
        assert!(wish.on);
        assert_eq!(wish.device, DeviceChoice::Device("cam.a".into()));
    }

    #[test]
    fn reconnect_params_follow_the_latest_layout() {
        let mut base = params();
        base.monitors = Some(vec![spec(0, 1920), spec(1920, 1920)]);

        let single = Wanted::Single {
            width: 1001,
            height: 601,
            scale_factor: 150,
        };
        let adjusted = single.apply_to(&base);
        assert_eq!(adjusted.monitors, None);
        assert_eq!(adjusted.scale_factor, 150);
        assert_eq!(adjusted.desktop_size.0 % 2, 0, "width is made even");

        let monitors = Wanted::Monitors(vec![spec(0, 800)]);
        let adjusted = monitors.apply_to(&params());
        assert_eq!(adjusted.monitors, Some(vec![spec(0, 800)]));
        assert_eq!(adjusted.host, "h");
    }

    type Statuses = std::rc::Rc<std::cell::RefCell<Vec<ReconnectStatus>>>;

    fn recorder() -> (Statuses, impl FnMut(ReconnectStatus)) {
        let statuses = Statuses::default();
        let sink = std::rc::Rc::clone(&statuses);
        (statuses, move |status| sink.borrow_mut().push(status))
    }

    fn retried(offline: u64) -> Waited {
        Waited::Retry {
            offline: Duration::from_secs(offline),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_stops_on_disconnect_and_keeps_the_layout() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut latest = Desired::default();
        tx.send(SessionCommand::Resize {
            width: 1000,
            height: 600,
            scale_factor: 100,
        })
        .unwrap();
        let (statuses, announce) = recorder();
        let delay = Some(Duration::from_secs(4));
        assert_eq!(
            wait_to_retry(
                delay,
                ReconnectStatus::Stopped,
                &mut rx,
                &mut latest,
                announce
            )
            .await,
            retried(0)
        );
        assert!(latest.layout.is_some());
        assert_eq!(
            *statuses.borrow(),
            [ReconnectStatus::Waiting(Duration::from_secs(4))]
        );
        tx.send(SessionCommand::Disconnect).unwrap();
        assert_eq!(
            wait_to_retry(
                delay,
                ReconnectStatus::Stopped,
                &mut rx,
                &mut latest,
                |_| {}
            )
            .await,
            Waited::Cancelled
        );
        drop(tx);
        assert_eq!(
            wait_to_retry(None, ReconnectStatus::Stopped, &mut rx, &mut latest, |_| {}).await,
            Waited::Cancelled
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retry_now_ends_any_wait() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut desired = Desired::default();
        let start = Instant::now();
        tx.send(SessionCommand::RetryNow).unwrap();
        let (statuses, announce) = recorder();
        assert_eq!(
            wait_to_retry(
                None,
                ReconnectStatus::Stopped,
                &mut rx,
                &mut desired,
                announce
            )
            .await,
            retried(0)
        );
        assert_eq!(*statuses.borrow(), [ReconnectStatus::Stopped]);
        tx.send(SessionCommand::RetryNow).unwrap();
        let delay = Some(Duration::from_secs(15));
        assert_eq!(
            wait_to_retry(
                delay,
                ReconnectStatus::Stopped,
                &mut rx,
                &mut desired,
                |_| {}
            )
            .await,
            retried(0)
        );
        assert_eq!(Instant::now(), start, "no time passed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_network_change_shortens_the_backoff() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut desired = Desired::default();
        let start = Instant::now();
        tx.send(SessionCommand::NetworkChanged { available: true })
            .unwrap();
        let delay = Some(Duration::from_secs(15));
        assert_eq!(
            wait_to_retry(
                delay,
                ReconnectStatus::Stopped,
                &mut rx,
                &mut desired,
                |_| {}
            )
            .await,
            retried(0)
        );
        assert_eq!(Instant::now() - start, NETWORK_SETTLE);
    }

    #[tokio::test(start_paused = true)]
    async fn the_backoff_pauses_while_offline() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut desired = Desired {
            offline: true,
            ..Desired::default()
        };
        let (statuses, announce) = recorder();
        let network = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(100)).await;
            tx.send(SessionCommand::NetworkChanged { available: true })
                .unwrap();
            tx
        });
        let delay = Some(Duration::from_secs(8));
        let waited = wait_to_retry(
            delay,
            ReconnectStatus::Stopped,
            &mut rx,
            &mut desired,
            announce,
        )
        .await;
        assert_eq!(waited, retried(100));
        assert!(!desired.offline);
        assert_eq!(
            *statuses.borrow(),
            [
                ReconnectStatus::Offline,
                ReconnectStatus::Waiting(NETWORK_SETTLE)
            ]
        );
        drop(network.await.unwrap());
    }
}
