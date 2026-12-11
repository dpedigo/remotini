//! The connection sequence: TCP, TLS, the certificate decision ([`trust`]), then CredSSP and the
//! rest of the RDP handshake. [`config`] builds what the connector announces; [`errors`] turns
//! failures into messages.

mod config;
mod errors;
mod keyboard;
mod trust;

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use ironrdp::connector::sspi::generator::NetworkRequest;
use ironrdp::connector::{
    ClientConnector, ConnectionResult, ConnectorError, ConnectorResult, ServerName,
};
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::dvc::DrdynvcClient;
use ironrdp::pdu::rdp::session_info::ServerAutoReconnect;
use ironrdp_tokio::{
    NetworkClient, TokioFramed, connect_begin, connect_finalize, mark_as_upgraded,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

use self::config::{build_config, client_name, initial_plan};
use self::errors::{Stage, describe_connector_error, describe_tcp_error};
use self::trust::Trust;
use super::audio::SharedPlayback;
use super::clipboard::Clipboard;
use super::devices::camera::Camera;
use super::devices::links::Links;
use super::devices::microphone::Microphone;
use super::drives::{self, SharedFolder};
use super::graphics::pipeline;
use super::graphics::stats::PipelineCounters;
use super::layout::MonitorPlan;
use super::reconnect::{Carryover, net_error};
use super::{ConnectParams, SessionCommand, SessionEvent};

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
    /// The microphone and camera channels, when offered.
    pub capture: Links,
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
        drdynvc = drdynvc.with_dynamic_channel(pipeline::client(params, Arc::clone(counters)));
    }
    if let Some(audio) = &channels.audio {
        drdynvc = audio.attach_dynamic(drdynvc);
    }
    let (drdynvc, capture) = Links::register(
        drdynvc,
        channels.microphone.as_ref(),
        channels.camera.as_ref(),
    );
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
        capture,
    })))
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
