//! TCP + TLS + (optional) CredSSP connection sequence.

use ironrdp::pdu::rdp::session_info::ServerAutoReconnect;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use ironrdp::connector::sspi::generator::NetworkRequest;
use ironrdp::connector::{
    AudioPlaybackMode, BitmapConfig, ClientConnector, ConnectionResult, ConnectorError,
    ConnectorErrorKind, ConnectorResult, Credentials, DesktopSize, ServerName,
};
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::dvc::DrdynvcClient;
use ironrdp::pdu::gcc::{ConnectionType, KeyboardType, RdpVersion};
use ironrdp::pdu::nego::FailureCode;
use ironrdp::pdu::rdp::capability_sets::{
    MajorPlatformType, RailSupportLevel, client_codecs_capabilities,
};
use ironrdp::pdu::rdp::client_info::{CompressionType, PerformanceFlags, TimezoneInfo};
use ironrdp_egfx::client::{BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_egfx::decode::H264Decoder;
use ironrdp_egfx::pdu::{
    CacheImportReplyPdu, CacheToSurfacePdu, CapabilitySet, Codec1Type, SolidFillPdu,
    SurfaceToSurfacePdu, WireToSurface2Pdu,
};
use ironrdp_tokio::{
    NetworkClient, TokioFramed, connect_begin, connect_finalize, mark_as_upgraded,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

use super::audio::SharedPlayback;
use super::camera::{Camera, CameraLink};
use super::clipboard::Clipboard;
use super::drives::{self, SharedFolder};
use super::h264::SystemOpenH264;
use super::layout::{self, MonitorPlan};
use super::microphone::Microphone;
use super::reconnect::{self, Carryover};
use super::stats::PipelineCounters;
use super::tile_cache;
use super::trust::{self, Trust};
use super::uplink::{Uplink, UplinkReceiver};
use super::{
    ConnectParams, CredentialsRejected, Effects, SessionCommand, SessionEvent, VisualEffects,
};
use ironrdp::connector::sspi::{self, credssp::NStatusCode};

const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const PER_ADDRESS_TIMEOUT: Duration = Duration::from_secs(3);
/// Negotiation, TLS and sign-in together, once the TCP connection is up.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// Idle time before the first TCP keepalive probe.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
/// Time between TCP keepalive probes.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
/// Unanswered probes before the connection is declared dead.
const KEEPALIVE_PROBES: u32 = 4;
/// How long sent data may stay unacknowledged before the connection is declared dead.
const USER_TIMEOUT: Duration = Duration::from_secs(30);
/// The RDP client name is limited to 15 characters.
const CLIENT_NAME_MAX: usize = 15;

/// Object-safe bundle of the stream traits, so TLS and plain streams can share one type.
pub(super) trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send + Sync {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> AsyncReadWrite for T {}

/// The type-erased transport (TLS over TCP).
pub(super) type Stream = Box<dyn AsyncReadWrite>;

/// The optional redirected channels, each present only if it is enabled and its local backend is usable.
pub(super) struct Channels<'a> {
    pub clipboard: Option<&'a Clipboard>,
    pub audio: Option<SharedPlayback>,
    pub microphone: Option<Microphone>,
    pub camera: Option<Camera>,
}

/// Everything the active session needs once the connection sequence has finished.
pub(super) struct Connected {
    pub framed: TokioFramed<Stream>,
    pub result: ConnectionResult,
    /// The scale factor (percent) that was announced to the server.
    pub scale_factor: u32,
    /// The monitor layout that was advertised to the server, if any.
    pub plan: Option<MonitorPlan>,
    /// What the graphics pipeline applied, when it is offered.
    pub pipeline: Option<Arc<PipelineCounters>>,
    /// The local end of the connection, to notice when the network took its address away.
    pub local_addr: SocketAddr,
    /// See [`ConnectParams::prevent_lock`].
    pub prevent_lock: bool,
    /// What the microphone and camera channels send, for the session loop to write.
    pub uplink: UplinkReceiver,
    pub microphone: Option<Microphone>,
    pub camera: Option<CameraLink>,
}

pub(super) enum Outcome {
    Connected(Box<Connected>),
    /// The user disconnected while connecting; everything was dropped.
    Aborted,
    /// The user declined the server certificate; nothing was sent beyond the TLS handshake.
    CertificateRejected,
}

/// Connects, but gives up immediately (dropping the socket) if the UI asks to disconnect meanwhile.
///
/// `carry` holds what earlier connections of the session learned: layout and visibility requests made meanwhile are
/// added to it (the active session applies the latest one), and a certificate accepted once is
/// remembered in it.
pub(super) async fn connect(
    params: &ConnectParams,
    channels: &Channels<'_>,
    commands: &mut UnboundedReceiver<SessionCommand>,
    events: &async_channel::Sender<SessionEvent>,
    carry: &mut Carryover,
) -> anyhow::Result<Outcome> {
    let Carryover {
        desired,
        accepted_certificate,
        auto_reconnect_cookie,
        missing_folders,
    } = carry;
    let connecting = connect_inner(
        params,
        channels,
        accepted_certificate,
        auto_reconnect_cookie.as_ref(),
        missing_folders,
        events,
    );
    tokio::pin!(connecting);
    loop {
        tokio::select! {
            connected = &mut connecting => return connected,
            command = commands.recv() => match command {
                None | Some(SessionCommand::Disconnect) => {
                    tracing::info!("disconnect requested while connecting");
                    return Ok(Outcome::Aborted);
                }
                Some(command) => {
                    desired.absorb(&command);
                }
            },
        }
    }
}

async fn connect_inner(
    params: &ConnectParams,
    channels: &Channels<'_>,
    accepted_certificate: &mut Option<String>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
    missing_folders: &mut Vec<String>,
    events: &async_channel::Sender<SessionEvent>,
) -> anyhow::Result<Outcome> {
    // Checking the shared folders can take as long as a slow mount allows: meanwhile, not after.
    let (tcp, folders) = tokio::join!(
        connect_tcp(&params.host, params.port),
        drives::existing(&params.shared_folders),
    );
    let tcp = tcp?;
    tracing::info!(host = %params.host, port = params.port, "TCP connected");
    // Told once, and again only when it changes: not at every reconnect.
    if folders.missing != *missing_folders {
        *missing_folders = folders.missing;
        if !missing_folders.is_empty() {
            let _ = events.try_send(SessionEvent::FoldersNotShared {
                names: missing_folders.clone(),
            });
        }
    }

    handshake(
        params,
        channels,
        &folders.found,
        tcp,
        accepted_certificate,
        auto_reconnect_cookie,
        events,
    )
    .await
}

/// Bounds one stage of the handshake. The wait for the user's certificate decision is deliberately outside.
async fn within_handshake_timeout<T>(
    params: &ConnectParams,
    stage: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, stage)
        .await
        .unwrap_or_else(|_| {
            // An `io::Error`, so a reconnect treats it as a network problem.
            Err(net_error(
                io::ErrorKind::TimedOut,
                format!(
                    "Timed out negotiating with {}:{} (the server accepted the connection but did not finish the handshake)",
                    params.host, params.port
                ),
            ))
        })
}

/// A network failure as an error that keeps an [`io::Error`] of `kind` in the chain, so that
/// [`reconnect::is_network_drop`] can recognise it.
pub(super) fn net_error(kind: io::ErrorKind, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(io::Error::new(kind, message.into()))
}

async fn connect_tcp(host: &str, port: u16) -> anyhow::Result<TcpStream> {
    let deadline = Instant::now() + TCP_TIMEOUT;
    let addrs: Vec<SocketAddr> =
        tokio::time::timeout_at(deadline, tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| {
                net_error(
                    io::ErrorKind::TimedOut,
                    format!("Timed out resolving {host}"),
                )
            })?
            .map_err(|error| {
                net_error(
                    io::ErrorKind::HostUnreachable,
                    format!("Could not resolve host {host}: {error}"),
                )
            })?
            .collect();
    if addrs.is_empty() {
        return Err(net_error(
            io::ErrorKind::HostUnreachable,
            format!("Could not resolve host {host}"),
        ));
    }

    // Try the addresses one after another, each with its own cap, so a dead IPv6 address cannot starve IPv4.
    let mut last_error = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining.min(PER_ADDRESS_TIMEOUT), TcpStream::connect(addr))
            .await
        {
            Ok(Ok(tcp)) => {
                // Input latency matters more than packet count.
                if let Err(error) = tcp.set_nodelay(true) {
                    tracing::debug!(%error, "could not set TCP_NODELAY");
                }
                if let Err(error) = enable_keepalive(&tcp) {
                    tracing::debug!(%error, "could not enable TCP keepalive");
                }
                return Ok(tcp);
            }
            Ok(Err(error)) => {
                tracing::debug!(%addr, %error, "TCP connect failed");
                last_error = Some(describe_tcp_error(&error, host, port));
            }
            Err(_) => {
                tracing::debug!(%addr, "TCP connect timed out");
                last_error = Some(describe_tcp_error(
                    &io::Error::from(io::ErrorKind::TimedOut),
                    host,
                    port,
                ));
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        net_error(
            io::ErrorKind::TimedOut,
            format!(
                "Timed out connecting to {host}:{port} after {} s",
                TCP_TIMEOUT.as_secs()
            ),
        )
    }))
}

/// Makes the kernel notice a dead peer (a half-open connection after a network change or a vanished
/// server). Detection is bounded by `TCP_USER_TIMEOUT`: unacknowledged data is given up on after 30 s.
/// The keepalive probes (idle after 10 s, one every 5 s, four unanswered close the socket) keep an idle
/// but healthy connection alive. The read then fails and a reconnect can start.
fn enable_keepalive(tcp: &TcpStream) -> io::Result<()> {
    let socket = socket2::SockRef::from(tcp);
    socket.set_tcp_keepalive(
        &socket2::TcpKeepalive::new()
            .with_time(KEEPALIVE_IDLE)
            .with_interval(KEEPALIVE_INTERVAL)
            .with_retries(KEEPALIVE_PROBES),
    )?;
    socket.set_tcp_user_timeout(Some(USER_TIMEOUT))
}

/// A connect failure as a message a user can act on. The result keeps an [`io::Error`] of the original
/// kind so that [`reconnect::is_network_drop`] can recognise it.
fn describe_tcp_error(error: &io::Error, host: &str, port: u16) -> anyhow::Error {
    let message = match error.kind() {
        io::ErrorKind::ConnectionRefused => format!("Connection refused by {host}:{port}"),
        io::ErrorKind::TimedOut => format!("Timed out connecting to {host}:{port}"),
        io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
            format!("{host}:{port} is unreachable ({error})")
        }
        _ => format!("Could not connect to {host}:{port}: {error}"),
    };
    net_error(error.kind(), message)
}

async fn handshake(
    params: &ConnectParams,
    channels: &Channels<'_>,
    shared_folders: &[SharedFolder],
    tcp: TcpStream,
    accepted_certificate: &mut Option<String>,
    auto_reconnect_cookie: Option<&ServerAutoReconnect>,
    events: &async_channel::Sender<SessionEvent>,
) -> anyhow::Result<Outcome> {
    let host = params.host.as_str();
    let local_addr = tcp
        .local_addr()
        .context("Reading the local socket address")?;

    let plan = initial_plan(params);
    let mut drdynvc = DrdynvcClient::new()
        .with_dynamic_channel(DisplayControlClient::new(|_caps| Ok(Vec::new())));
    let pipeline = params
        .graphics_pipeline
        .then(|| Arc::new(PipelineCounters::default()));
    if let Some(counters) = &pipeline {
        drdynvc = drdynvc.with_dynamic_channel(graphics_pipeline(params, Arc::clone(counters)));
    }
    if let Some(audio) = &channels.audio {
        drdynvc = audio.attach_dynamic(drdynvc);
    }
    let (uplink, uplink_receiver) = Uplink::new();
    if let Some(microphone) = &channels.microphone {
        drdynvc = drdynvc.with_listener(microphone.listener(uplink.clone()));
    }
    let camera = channels.camera.as_ref().map(|camera| camera.link(&uplink));
    if let Some(camera) = &camera {
        drdynvc = camera.register(drdynvc);
    }
    let mut connector = ClientConnector::new(
        build_config(
            params,
            plan.as_ref(),
            channels.audio.is_some(),
            channels.microphone.is_some(),
        ),
        local_addr,
    )
    .with_static_channel(drdynvc);
    if let Some(cookie) = auto_reconnect_cookie {
        tracing::info!("resuming the session with its auto-reconnect cookie");
        connector = connector.with_auto_reconnect_cookie(cookie.clone());
    }
    if let Some(audio) = &channels.audio {
        connector.attach_static_channel(audio.static_channel());
    }
    // Windows only starts audio redirection (RDPSND, AUDIO_INPUT) when the client also offers
    // device redirection (RDPDR), as mstsc, FreeRDP and ironrdp-client do, with or without devices.
    let audio_needs_rdpdr = channels.audio.is_some() || channels.microphone.is_some();
    let rdpdr = drives::channel(shared_folders, client_name()).or_else(|| {
        audio_needs_rdpdr.then(|| {
            ironrdp::rdpdr::Rdpdr::new(Box::new(ironrdp::rdpdr::NoopRdpdrBackend), client_name())
        })
    });
    if let Some(rdpdr) = rdpdr {
        connector.attach_static_channel(rdpdr);
    }
    if let Some(clipboard) = channels.clipboard {
        connector.attach_static_channel(clipboard.channel());
    }

    let mut framed = TokioFramed::new(tcp);
    let recorder = trust::ValidationRecorder::default();
    let (should_upgrade, tls, certificate, leftover) = within_handshake_timeout(params, async {
        let should_upgrade = connect_begin(&mut framed, &mut connector)
            .await
            .map_err(|e| describe_connector_error(&e, params, Stage::Negotiation))?;
        tracing::debug!("security upgrade requested");

        let (tcp, leftover) = framed.into_inner();
        let (tls, certificate) = ironrdp_tls::upgrade_with_certificate_validation_callback(
            tcp,
            host,
            recorder.callback(),
        )
        .await
        .with_context(|| format!("TLS handshake with {host}:{} failed", params.port))?;
        Ok((should_upgrade, tls, certificate, leftover))
    })
    .await?;

    // --- Server certificate trust (TOFU), see `trust.rs`. ---
    // INVARIANT: the TLS handshake above accepted the certificate only to learn it. Nothing secret has
    // been sent yet: CredSSP/NLA and Client Info happen in `connect_finalize` below, so credentials must
    // never be sent before this block returns `Trusted`.
    let prompted = match trust::confirm(
        host,
        params.port,
        &certificate,
        &recorder,
        accepted_certificate,
        events,
    )
    .await?
    {
        Trust::Trusted { prompted } => prompted,
        Trust::Rejected => return Ok(Outcome::CertificateRejected),
    };

    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&certificate)
        .context("The server certificate has no usable public key")?
        .to_vec();
    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);

    let stream: Stream = Box::new(tls);
    let mut framed = TokioFramed::new_with_leftover(stream, leftover);
    let finalize = async {
        let outcome = connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut NoNetwork,
            ServerName::new(host),
            server_public_key,
            None,
        )
        .await
        .map_err(|e| describe_connector_error(&e, params, Stage::SignIn))?;
        outcome
            .into_connected()
            .map_err(|e| describe_connector_error(&e, params, Stage::SignIn))
    };
    let result = within_handshake_timeout(params, finalize)
        .await
        .map_err(|error| {
            if prompted {
                error.context(
                    "The server may have closed the connection while waiting for the certificate decision",
                )
            } else {
                error
            }
        })?;

    tracing::info!(
        width = result.desktop_size.width,
        height = result.desktop_size.height,
        network = ?result.network_characteristics,
        "RDP connection established"
    );
    Ok(Outcome::Connected(Box::new(Connected {
        framed,
        result,
        scale_factor: plan
            .as_ref()
            .map_or(params.scale_factor, MonitorPlan::scale),
        plan,
        pipeline,
        local_addr,
        prevent_lock: params.prevent_lock,
        uplink: uplink_receiver,
        microphone: channels.microphone.clone(),
        camera,
    })))
}

/// The monitor layout to advertise: `None` (single monitor of `desktop_size`) when none was asked for or
/// it cannot be expressed.
fn initial_plan(params: &ConnectParams) -> Option<MonitorPlan> {
    let specs = params
        .monitors
        .as_deref()
        .filter(|specs| !specs.is_empty())?;
    match layout::plan(specs) {
        Ok(plan) => {
            tracing::info!(
                monitors = plan.rects().len(),
                desktop = ?plan.desktop(),
                "advertising a multi-monitor layout"
            );
            Some(plan)
        }
        Err(error) => {
            tracing::warn!(%error, "unusable monitor layout; connecting with a single monitor");
            None
        }
    }
}

/// Network access for CredSSP (Kerberos KDC lookups). NTLM needs none, so any request is refused.
struct NoNetwork;

impl NetworkClient for NoNetwork {
    async fn send(&mut self, _request: &NetworkRequest) -> ConnectorResult<Vec<u8>> {
        Err(
            <ConnectorError as ironrdp::connector::ConnectorErrorExt>::general(
                "network requests (Kerberos) are not supported",
            ),
        )
    }
}

/// How far the connection sequence had got when a connector error happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Before the TLS upgrade: nothing secret has been sent.
    Negotiation,
    /// CredSSP, Client Info and the rest of the sequence: credentials have been (or are being) sent.
    SignIn,
}

/// Turns a connector failure into a message a user can act on.
///
/// A network-looking failure keeps its transient `io::Error` kind during [`Stage::Negotiation`], so a
/// reconnect retries it. During [`Stage::SignIn`] it does not: a server that closes the connection
/// right after receiving credentials is most likely rejecting them, and retrying could lock the account.
fn describe_connector_error(
    error: &ConnectorError,
    params: &ConnectParams,
    stage: Stage,
) -> anyhow::Error {
    let detail = error_chain(error);
    match error.kind() {
        ConnectorErrorKind::Credssp(sspi) if is_wrong_password(sspi) => {
            anyhow::Error::new(CredentialsRejected)
                .context("The user name or password is incorrect")
        }
        ConnectorErrorKind::Credssp(sspi) => match sign_in_refusal(sspi) {
            Some(message) => {
                tracing::info!(%detail, "the server refused the sign-in");
                anyhow!(message)
            }
            None => {
                anyhow!("Authentication failed: check the username, password and domain ({detail})")
            }
        },
        ConnectorErrorKind::AccessDenied => anyhow!(
            "This account isn't allowed to connect to the remote computer. An administrator can add it to the Remote Desktop Users group"
        ),
        ConnectorErrorKind::Negotiation(failure) => {
            match negotiation_refusal(failure.code(), params.login_screen) {
                Some(message) => {
                    tracing::info!(%detail, "the server refused the security settings");
                    anyhow!(message)
                }
                None => anyhow!("The server refused the connection settings: {failure}"),
            }
        }
        _ => {
            let message = format!(
                "Connecting to {}:{} failed: {detail}",
                params.host, params.port
            );
            match (reconnect::transient_kind_in(error), stage) {
                // Keep the network failure's kind so a reconnect can recognise it.
                (Some(kind), Stage::Negotiation) => net_error(kind, message),
                (Some(_), Stage::SignIn) if params.login_screen => anyhow!(
                    "The server closed the connection while the session was being set up ({detail})"
                ),
                (Some(_), Stage::SignIn) => anyhow!(
                    "The server closed the connection during sign-in; the password may have changed or the account may be locked ({detail})"
                ),
                (None, _) => anyhow!(message),
            }
        }
    }
}

/// Whether CredSSP failed because the server said the user name or password is wrong, as opposed to
/// a locked or expired account or an authentication method the server refuses.
fn is_wrong_password(error: &sspi::Error) -> bool {
    matches!(
        error.nstatus,
        Some(NStatusCode::WRONG_PASSWORD | NStatusCode::LOGON_FAILURE)
    )
}

/// `STATUS_ACCOUNT_EXPIRED`, which `sspi` doesn't name.
const STATUS_ACCOUNT_EXPIRED: NStatusCode = NStatusCode(0xc000_0193);

/// A readable message for a CredSSP failure whose status names the reason, other than a wrong
/// password (see [`is_wrong_password`]).
fn sign_in_refusal(error: &sspi::Error) -> Option<&'static str> {
    if let Some(status) = error.nstatus {
        let message = match status {
            NStatusCode::ACCOUNT_LOCKED_OUT => {
                "This account is locked after too many failed sign-ins. Wait, or ask an administrator to unlock it"
            }
            NStatusCode::PASSWORD_EXPIRED | NStatusCode::PASSWORD_MUST_CHANGE => {
                "The password has expired or must be changed. Change it, then connect again"
            }
            NStatusCode::ACCOUNT_DISABLED => {
                "This account is disabled. Ask an administrator to enable it"
            }
            STATUS_ACCOUNT_EXPIRED => "This account has expired. Ask an administrator to extend it",
            NStatusCode::INVALID_LOGON_HOURS => {
                "This account isn't allowed to sign in at this time of day"
            }
            NStatusCode::INVALID_WORKSTATION => {
                "This account isn't allowed to sign in from this computer"
            }
            NStatusCode::ACCOUNT_RESTRICTION => {
                "A restriction on this account prevents signing in, such as an empty password or its allowed hours"
            }
            NStatusCode::LOGON_TYPE_NOT_GRANTED | NStatusCode::LOGON_NOT_GRANTED => {
                "This account isn't allowed to sign in through Remote Desktop. An administrator can add it to the Remote Desktop Users group"
            }
            NStatusCode::TIME_DIFFERENCE_AT_DC => CLOCK_SKEW,
            NStatusCode::SMARTCARD_LOGON_REQUIRED => {
                "This account must sign in with a smart card, which Remotini doesn't support"
            }
            _ => return None,
        };
        return Some(message);
    }
    (error.error_type == sspi::ErrorKind::TimeSkew).then_some(CLOCK_SKEW)
}

const CLOCK_SKEW: &str = "The clocks of this computer and the remote computer or its domain differ too much. Correct the time and connect again";

/// A readable message for a security protocol the server refused during negotiation.
/// `login_screen`: Remotini asked for TLS without network level authentication.
fn negotiation_refusal(code: FailureCode, login_screen: bool) -> Option<&'static str> {
    let message = match code {
        FailureCode::HYBRID_REQUIRED_BY_SERVER if login_screen => {
            "The remote computer requires network level authentication. Choose Password under Sign in with"
        }
        FailureCode::SSL_NOT_ALLOWED_BY_SERVER => {
            "The remote computer only offers the legacy RDP security layer, which Remotini doesn't support. Set its Remote Desktop security layer to Negotiate or SSL (TLS)"
        }
        FailureCode::SSL_CERT_NOT_ON_SERVER => {
            "The remote computer has no certificate for Remote Desktop. An administrator needs to check its Remote Desktop configuration"
        }
        FailureCode::SSL_WITH_USER_AUTH_REQUIRED_BY_SERVER => {
            "The remote computer requires a client certificate, which Remotini doesn't support"
        }
        FailureCode::ENTRA_AUTH_REQUIRED_BY_SERVER => {
            "The remote computer requires Microsoft Entra ID sign-in, which Remotini doesn't support yet"
        }
        _ => return None,
    };
    Some(message)
}

/// Renders a connector error and its sources as one line.
fn error_chain(error: &ConnectorError) -> String {
    anyhow::Chain::new(error)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

fn client_name() -> String {
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let name: String = hostname
        .trim()
        .chars()
        .filter(char::is_ascii_graphic)
        .take(CLIENT_NAME_MAX)
        .collect();
    if name.is_empty() {
        "remotini".to_owned()
    } else {
        name
    }
}

/// The link type reported to the server. Auto-detect hands the choice of effects to the server;
/// any fixed type makes it apply the client's effects. For those, the type only describes the
/// choice (Windows logs it), so each preset reports the link it suits.
fn connection_type(visual_effects: VisualEffects) -> ConnectionType {
    match visual_effects {
        VisualEffects::Automatic => ConnectionType::Autodetect,
        VisualEffects::Full | VisualEffects::Custom(_) => ConnectionType::Lan,
        VisualEffects::Balanced => ConnectionType::BroadbandHigh,
        VisualEffects::Minimal => ConnectionType::Modem,
    }
}

/// The Client Info performance flags that disable (or enable) each visual effect.
fn performance_flags(effects: &Effects) -> PerformanceFlags {
    let mut flags = PerformanceFlags::empty();
    flags.set(PerformanceFlags::DISABLE_WALLPAPER, !effects.wallpaper);
    flags.set(
        PerformanceFlags::DISABLE_FULLWINDOWDRAG,
        !effects.full_window_drag,
    );
    flags.set(
        PerformanceFlags::DISABLE_MENUANIMATIONS,
        !effects.menu_animations,
    );
    flags.set(PerformanceFlags::DISABLE_THEMING, !effects.themes);
    flags.set(
        PerformanceFlags::DISABLE_CURSOR_SHADOW,
        !effects.cursor_shadow,
    );
    flags.set(
        PerformanceFlags::ENABLE_FONT_SMOOTHING,
        effects.font_smoothing,
    );
    flags.set(
        PerformanceFlags::ENABLE_DESKTOP_COMPOSITION,
        effects.desktop_composition,
    );
    flags
}

#[expect(
    deprecated,
    reason = "a `Config` literal must name every field, including the deprecated one"
)]
fn build_config(
    params: &ConnectParams,
    plan: Option<&MonitorPlan>,
    audio: bool,
    microphone: bool,
) -> ironrdp::connector::Config {
    let login_screen = params.login_screen;
    let (username, password) = if login_screen {
        (String::new(), String::new())
    } else {
        (params.username.clone(), params.password.0.clone())
    };
    // 100..=500 percent counts as a real scale factor; anything else means "unspecified".
    let scale_factor = plan.map_or(params.scale_factor, MonitorPlan::scale);
    let desktop_scale_factor = if (100..=500).contains(&scale_factor) {
        scale_factor
    } else {
        0
    };
    let desktop_size = plan.map_or(params.desktop_size, |plan| {
        let (width, height) = plan.desktop();
        // INVARIANT: a plan's desktop is at most 32766 in each dimension.
        (
            layout::saturating_u16(width),
            layout::saturating_u16(height),
        )
    });
    let bitmap = client_codecs_capabilities(&[])
        .ok()
        .map(|codecs| BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs,
        });

    ironrdp::connector::Config {
        credentials: Credentials::UsernamePassword { username, password },
        domain: if login_screen {
            None
        } else {
            params.domain.clone()
        },
        // Login screen: TLS only. Otherwise NLA (CredSSP over TLS).
        enable_tls: true,
        enable_credssp: !login_screen,
        enable_standard_rdp_security: false,
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        // IronRDP always sets VALID_CONNECTION_TYPE and SUPPORT_NET_CHAR_AUTODETECT in the early
        // capability flags, and answers the server's measurements, so auto-detect needs nothing else.
        connection_type: connection_type(params.visual_effects),
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: DesktopSize {
            width: desktop_size.0,
            height: desktop_size.1,
        },
        monitor_layout: plan.map(MonitorPlan::client_monitor_data),
        bitmap,
        client_build: 0,
        client_name: client_name(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        platform: MajorPlatformType::UNIX,
        enable_server_pointer: true,
        request_data: None,
        autologon: !login_screen,
        enable_audio_playback: false,
        // INFO_AUDIOCAPTURE: the server may open AUDIO_INPUT.
        enable_audio_capture: microphone,
        audio_playback_mode: Some(if audio {
            AudioPlaybackMode::Client
        } else {
            AudioPlaybackMode::Disabled
        }),
        compression_type: Some(CompressionType::Rdp61),
        pointer_software_rendering: false,
        multitransport_flags: None,
        // Only with the graphics pipeline channel registered above, or the desktop stays blank.
        support_dyn_vc_gfx_protocol: params.graphics_pipeline,
        rdp_version: RdpVersion::V5_PLUS,
        performance_flags: performance_flags(&params.visual_effects.effects()),
        desktop_scale_factor,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        hardware_id: None,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
    }
}

/// The graphics pipeline (EGFX) channel. IronRDP's client keeps the surfaces and caches and
/// composites each finished frame into the session's image; `ActiveStage` drains it after every PDU.
/// H.264 is advertised only if OpenH264 loads. The bitmap cache is kept for the next connection to
/// the same account ([`tile_cache`]).
fn graphics_pipeline(
    params: &ConnectParams,
    counters: Arc<PipelineCounters>,
) -> GraphicsPipelineClient {
    let handler = Box::new(Counting(counters));
    let client = match SystemOpenH264::load() {
        Ok(decoder) => {
            tracing::info!(
                library = decoder.library(),
                version = decoder.version(),
                "H.264 decoding with the system OpenH264"
            );
            let library = decoder.library();
            GraphicsPipelineClient::new(handler, Some(Box::new(decoder)))
                // A fresh decoder for each new H.264 stream, from the library found above.
                .with_h264_decoder_factory(Box::new(move || {
                    SystemOpenH264::load_from(library)
                        .inspect_err(
                            |tried| tracing::warn!(%tried, "could not start an H.264 decoder"),
                        )
                        .ok()
                        .map(|d| Box::new(d) as Box<dyn H264Decoder>)
                }))
        }
        Err(tried) => {
            tracing::warn!(%tried, "no usable OpenH264 library; H.264 graphics are off (install the openh264 package)");
            GraphicsPipelineClient::new(handler, None)
        }
    };
    let key = tile_cache::StoreKey::new(
        &params.host,
        params.port,
        params.domain.as_deref(),
        &params.username,
    );
    client.with_persistent_cache(Box::new(tile_cache::TileStore::new(key)))
}

/// Counts what the graphics pipeline applies, for the `graphics traffic` log line. The pixels
/// themselves go through IronRDP's compositor, not this handler.
struct Counting(Arc<PipelineCounters>);

impl GraphicsPipelineHandler for Counting {
    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        tracing::info!(?caps, "graphics pipeline active");
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        let c = &self.0;
        PipelineCounters::add(match update.codec_id {
            Codec1Type::Avc420 => &c.avc420,
            Codec1Type::Avc444 | Codec1Type::Avc444v2 => &c.avc444,
            Codec1Type::ClearCodec => &c.clear,
            Codec1Type::Planar => &c.planar,
            Codec1Type::RemoteFx => &c.remotefx,
            Codec1Type::Uncompressed => &c.uncompressed,
            Codec1Type::Alpha => &c.alpha,
        });
    }

    fn on_wire_to_surface2(&mut self, _pdu: &WireToSurface2Pdu) {
        PipelineCounters::add(&self.0.progressive);
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        PipelineCounters::add(&self.0.frames);
    }

    fn on_solid_fill(&mut self, _pdu: &SolidFillPdu) {
        PipelineCounters::add(&self.0.solid_fill);
    }

    fn on_surface_to_surface(&mut self, _pdu: &SurfaceToSurfacePdu) {
        PipelineCounters::add(&self.0.surface_copy);
    }

    fn on_cache_to_surface(&mut self, _pdu: &CacheToSurfacePdu) {
        PipelineCounters::add(&self.0.cache_to_surface);
    }

    fn on_cache_import_reply(&mut self, pdu: &CacheImportReplyPdu) {
        let accepted = pdu.cache_slots.iter().filter(|&&slot| slot != 0).count();
        tracing::info!(
            tiles = accepted,
            "the server accepted graphics cache tiles from the previous connection"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_disables_nothing() {
        let flags = performance_flags(&Effects::FULL);
        assert_eq!(
            flags,
            PerformanceFlags::ENABLE_FONT_SMOOTHING | PerformanceFlags::ENABLE_DESKTOP_COMPOSITION
        );
    }

    #[test]
    fn minimal_disables_everything() {
        let flags = performance_flags(&Effects::MINIMAL);
        assert_eq!(
            flags,
            PerformanceFlags::DISABLE_WALLPAPER
                | PerformanceFlags::DISABLE_FULLWINDOWDRAG
                | PerformanceFlags::DISABLE_MENUANIMATIONS
                | PerformanceFlags::DISABLE_THEMING
                | PerformanceFlags::DISABLE_CURSOR_SHADOW
        );
    }

    #[test]
    fn each_switch_maps_to_its_own_flag() {
        let all_off = Effects::MINIMAL;
        let flags = performance_flags(&all_off);
        assert_eq!(flags.bits().count_ones(), 5);
        let only_wallpaper = Effects {
            wallpaper: true,
            ..all_off
        };
        assert!(!performance_flags(&only_wallpaper).contains(PerformanceFlags::DISABLE_WALLPAPER));
        let only_smoothing = Effects {
            font_smoothing: true,
            ..all_off
        };
        assert!(
            performance_flags(&only_smoothing).contains(PerformanceFlags::ENABLE_FONT_SMOOTHING)
        );
    }

    #[test]
    fn only_automatic_reports_auto_detect() {
        assert_eq!(
            connection_type(VisualEffects::Automatic),
            ConnectionType::Autodetect
        );
        for fixed in [
            VisualEffects::Full,
            VisualEffects::Balanced,
            VisualEffects::Minimal,
            VisualEffects::Custom(Effects::MINIMAL),
        ] {
            assert_ne!(connection_type(fixed), ConnectionType::Autodetect);
        }
    }

    fn dropped(stage: Stage) -> anyhow::Error {
        let error = <ConnectorError as ironrdp::connector::ConnectorErrorExt>::custom(
            "test",
            io::Error::from(io::ErrorKind::ConnectionReset),
        );
        let params = ConnectParams::for_tests();
        describe_connector_error(&error, &params, stage)
    }

    fn credssp_failure(status: NStatusCode) -> anyhow::Error {
        let sspi_error = sspi::Error::new_with_nstatus(
            sspi::ErrorKind::InvalidToken,
            "CredSSP server returned an error status",
            status,
        );
        let error = ConnectorError::new("CredSSP", ConnectorErrorKind::Credssp(sspi_error));
        let params = ConnectParams::for_tests();
        describe_connector_error(&error, &params, Stage::SignIn)
    }

    #[test]
    fn only_a_wrong_password_is_reported_as_rejected() {
        let rejected = |status| {
            credssp_failure(status)
                .chain()
                .any(|cause| cause.is::<CredentialsRejected>())
        };
        assert!(rejected(NStatusCode::WRONG_PASSWORD));
        assert!(rejected(NStatusCode::LOGON_FAILURE));
        assert!(!rejected(NStatusCode::ACCOUNT_LOCKED_OUT));
        assert!(!rejected(NStatusCode::PASSWORD_EXPIRED));
    }

    #[test]
    fn a_named_refusal_gets_its_own_message() {
        let locked = format!("{:#}", credssp_failure(NStatusCode::ACCOUNT_LOCKED_OUT));
        assert!(locked.starts_with("This account is locked"), "{locked}");
        let expired = format!("{:#}", credssp_failure(STATUS_ACCOUNT_EXPIRED));
        assert!(expired.starts_with("This account has expired"), "{expired}");
        let unknown = format!("{:#}", credssp_failure(NStatusCode::IO_TIMEOUT));
        assert!(unknown.starts_with("Authentication failed"), "{unknown}");
    }

    #[test]
    fn requiring_nla_points_at_the_sign_in_choice_only_without_it() {
        let hybrid = FailureCode::HYBRID_REQUIRED_BY_SERVER;
        assert!(negotiation_refusal(hybrid, true).is_some());
        assert!(negotiation_refusal(hybrid, false).is_none());
        assert!(negotiation_refusal(FailureCode::SSL_NOT_ALLOWED_BY_SERVER, false).is_some());
    }

    #[test]
    fn a_drop_before_sign_in_is_retryable() {
        assert!(reconnect::is_network_drop(&dropped(Stage::Negotiation)));
    }

    #[test]
    fn a_drop_during_sign_in_is_not_retried() {
        let error = dropped(Stage::SignIn);
        assert!(!reconnect::is_network_drop(&error));
        assert!(format!("{error:#}").contains("during sign-in"));
    }
}
