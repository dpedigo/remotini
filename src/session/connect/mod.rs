//! The connection sequence: the Entra token if signing in with Microsoft Entra ID
//! ([`super::entra`]), TCP, TLS, the certificate decision ([`trust`]), then CredSSP or the Entra
//! assertion, and the rest of the RDP handshake. [`config`] builds what the connector announces;
//! [`errors`] turns failures into messages.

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
    ClientConnector, ConnectionResult, ConnectorError, ConnectorResult, MultitransportResult,
    ServerName,
};
use ironrdp::core::WriteBuf;
use ironrdp::displaycontrol::client::DisplayControlClient;
use ironrdp::dvc::DrdynvcClient;
use ironrdp::pdu::rdp::multitransport::{MultitransportRequestPdu, MultitransportResponsePdu};
use ironrdp::pdu::rdp::session_info::ServerAutoReconnect;
use ironrdp_rdpeudp_tokio::UdpTlsConfig;
use ironrdp_tokio::{
    FramedWrite as _, NetworkClient, TokioFramed, connect_begin, connect_finalize,
    connect_finalize_with_multitransport_data, mark_as_upgraded, single_sequence_step,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Instant;

use self::config::{build_config, client_cluster_data, client_name, initial_plan};
use self::errors::{Stage, describe_connector_error, describe_tcp_error};
use self::trust::Trust;
use super::audio::SharedPlayback;
use super::clipboard::Clipboard;
use super::devices::camera::Camera;
use super::devices::links::Links;
use super::devices::microphone::Microphone;
use super::drives::{self, SharedFolder};
use super::entra::{Entra, SignedIn};
use super::graphics::pipeline;
use super::graphics::stats::PipelineCounters;
use super::layout::MonitorPlan;
use super::reconnect::{Carryover, net_error};
use super::udp::{self, BootstrapConfig, UdpState};
use super::{Authentication, ConnectParams, SessionCommand, SessionEnd, SessionEvent};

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
    /// The UDP transport negotiated during the handshake, and what a later request needs.
    pub udp: UdpState,
}

#[cfg(test)]
impl Connected {
    /// The I/O channel of [`Self::for_tests`].
    pub(super) const TEST_IO_CHANNEL: u16 = 1003;
    /// The static channel `drdynvc` has in [`Self::for_tests`].
    pub(super) const TEST_DRDYNVC_CHANNEL: u16 = 1004;

    /// A connection over `stream` as the handshake would leave it, with only the dynamic channels
    /// of `drdynvc`.
    pub(super) fn for_tests(stream: Stream, drdynvc: DrdynvcClient, udp: UdpState) -> Self {
        use ironrdp::connector::connection_activation::ConnectionActivationFactory;
        use ironrdp::pdu::rdp::capability_sets::InputFlags;

        const USER_CHANNEL: u16 = 1002;
        let params = ConnectParams::for_tests();
        let config = build_config(&params, None, false, false);
        let (drdynvc, capture) = Links::register(drdynvc, None, None);
        let mut static_channels = ironrdp::svc::StaticChannelSet::new();
        static_channels.insert(drdynvc);
        static_channels.attach_channel_id(
            std::any::TypeId::of::<DrdynvcClient>(),
            Self::TEST_DRDYNVC_CHANNEL,
        );
        Self {
            framed: TokioFramed::new(stream),
            result: ConnectionResult {
                selected_protocol: ironrdp::pdu::nego::SecurityProtocol::HYBRID,
                kerberos_authenticated: false,
                io_channel_id: Self::TEST_IO_CHANNEL,
                user_channel_id: USER_CHANNEL,
                message_channel_id: None,
                share_id: 1,
                static_channels,
                desktop_size: config.desktop_size,
                input_flags: InputFlags::FASTPATH_INPUT_2,
                enable_server_pointer: true,
                pointer_software_rendering: false,
                refresh_rect_support: true,
                suppress_output_support: true,
                window_support_level: None,
                rail_support_level: None,
                drawing_orders_color_depth: None,
                monitor_layout: None,
                network_characteristics: None,
                activation_factory: ConnectionActivationFactory::new(
                    config,
                    Self::TEST_IO_CHANNEL,
                    USER_CHANNEL,
                ),
                compression_type: None,
                server_rdp_version: ironrdp::pdu::gcc::RdpVersion::V10_12,
            },
            scale_factor: params.scale_factor,
            plan: None,
            pipeline: None,
            local_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            prevent_lock: false,
            capture,
            udp,
        }
    }
}

pub(super) enum Outcome {
    Connected(Box<Connected>),
    /// The session ended before connecting, by the user's choice: a disconnect (everything was
    /// dropped), a declined certificate (nothing was sent beyond the TLS handshake) or a cancelled
    /// Microsoft Entra ID sign-in (nothing was sent).
    Ended(SessionEnd),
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
        entra,
        udp_unavailable,
    } = carry;
    let earlier = Earlier {
        accepted_certificate,
        auto_reconnect_cookie: auto_reconnect_cookie.as_ref(),
        udp_unavailable,
    };
    let connecting = connect_inner(params, channels, earlier, missing_folders, entra, events);
    tokio::pin!(connecting);
    loop {
        tokio::select! {
            connected = &mut connecting => return connected,
            command = commands.recv() => match command {
                None | Some(SessionCommand::Disconnect) => {
                    tracing::info!("disconnect requested while connecting");
                    return Ok(Outcome::Ended(SessionEnd::Disconnected));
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
    earlier: Earlier<'_>,
    missing_folders: &mut Vec<String>,
    entra: &mut Option<Entra>,
    events: &async_channel::Sender<SessionEvent>,
) -> anyhow::Result<Outcome> {
    // The browser sign-in can take minutes, so it comes before the connection, not during it.
    let entra = if let Authentication::Entra {
        refresh_token,
        keep,
    } = &params.authentication
    {
        let entra = match entra {
            Some(entra) => entra,
            None => entra.insert(Entra::new(params, refresh_token.as_ref(), *keep).await?),
        };
        match entra.sign_in(events).await? {
            SignedIn::Yes => Some(&*entra),
            SignedIn::Cancelled => return Ok(Outcome::Ended(SessionEnd::SignInCancelled)),
        }
    } else {
        None
    };
    // Checking the shared folders can take as long as a slow mount allows: meanwhile, not after.
    // Entra's nonce for the assertion doesn't depend on the connection either.
    let entra_nonce = async {
        match entra {
            Some(entra) => entra.nonce().await.map(Some),
            None => Ok(None),
        }
    };
    // A failed connection or nonce ends the wait for the other at once.
    let (connected, folders) = tokio::join!(
        async { tokio::try_join!(connect_tcp(&params.host, params.port), entra_nonce) },
        drives::existing(&params.shared_folders),
    );
    let (tcp, entra_nonce) = connected?;
    let entra = entra.zip(entra_nonce);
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
        earlier,
        entra,
        events,
    )
    .await
}

/// What earlier connections of the session left for this one.
struct Earlier<'a> {
    /// See [`Carryover::accepted_certificate`]; a certificate accepted now is added.
    accepted_certificate: &'a mut Option<String>,
    auto_reconnect_cookie: Option<&'a ServerAutoReconnect>,
    /// See [`Carryover::udp_unavailable`]; set when the UDP bootstrap fails during this handshake.
    udp_unavailable: &'a mut bool,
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
    earlier: Earlier<'_>,
    // Signed in with Microsoft Entra ID, when that is how the session signs in, and a nonce from
    // Entra fetched for this connection.
    entra: Option<(&Entra, String)>,
    events: &async_channel::Sender<SessionEvent>,
) -> anyhow::Result<Outcome> {
    let Earlier {
        accepted_certificate,
        auto_reconnect_cookie,
        udp_unavailable,
    } = earlier;
    let host = params.host.as_str();
    let local_addr = tcp
        .local_addr()
        .context("Reading the local socket address")?;
    let udp_peer = if params.udp {
        match tcp.peer_addr() {
            Ok(peer) => Some(peer),
            Err(error) => {
                tracing::warn!(%error, "could not read the server address for UDP; falling back to TCP");
                None
            }
        }
    } else {
        None
    };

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
    connector = connector.with_cluster_data(client_cluster_data(params.udp));
    if params.authentication.is_entra() {
        connector = connector.with_entra_auth();
    }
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
    // been sent yet: the Entra assertion, CredSSP/NLA and Client Info happen below, so credentials
    // must never be sent before this block returns `Trusted`.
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
        Trust::Rejected => return Ok(Outcome::Ended(SessionEnd::CertificateRejected)),
    };

    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&certificate)
        .context("The server certificate has no usable public key")?
        .to_vec();
    let udp_bootstrap = udp_peer.and_then(|peer| match trust::udp_callback(&certificate) {
        Ok(callback) => Some(BootstrapConfig {
            peer,
            server_name: host.to_owned(),
            tls: UdpTlsConfig {
                certificate_validation: ironrdp_tls::CertificateValidation::Strict,
                certificate_validation_callback: Some(callback),
                certificate_validation_endpoint: format!("{}:{}", host, params.port),
            },
        }),
        Err(error) => {
            tracing::warn!(
                error = %format!("{error:#}"),
                "could not prepare the UDP certificate check; falling back to TCP"
            );
            None
        }
    });
    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);

    // The nonce ages while the user decides about the certificate: after a prompt, a fresh one.
    let entra = match entra {
        Some((entra, _)) if prompted => Some((entra, entra.nonce().await?)),
        entra => entra,
    };

    let stage = if prompted {
        Stage::SignInAfterPrompt
    } else {
        Stage::SignIn
    };
    let stream: Stream = Box::new(tls);
    let mut framed = TokioFramed::new_with_leftover(stream, leftover);
    let mut udp = UdpState::new(udp_bootstrap);
    let finalize = async {
        if let Some((entra, nonce)) = &entra {
            prove_entra_sign_in(&mut framed, &mut connector, entra, nonce, params, stage).await?;
        }
        let outcome =
            if udp.bootstrap.is_some() {
                connect_finalize_with_multitransport_data(
                    upgraded,
                    connector,
                    &mut framed,
                    &mut NoNetwork,
                    ServerName::new(host),
                    server_public_key,
                    None,
                    async |request, _request_data, soft_sync| {
                        Ok(handle_multitransport_request(
                            request,
                            soft_sync,
                            &mut udp,
                            udp_unavailable,
                        )
                        .await)
                    },
                )
                .await
                .map_err(|e| describe_connector_error(&e, params, stage))?
            } else {
                connect_finalize(
                    upgraded,
                    connector,
                    &mut framed,
                    &mut NoNetwork,
                    ServerName::new(host),
                    server_public_key,
                    None,
                )
                .await
                .map_err(|e| describe_connector_error(&e, params, stage))?
            };
        outcome
            .into_connected()
            .map_err(|e| describe_connector_error(&e, params, stage))
    };
    let result = within_handshake_timeout(params, finalize).await?;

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
        udp,
    })))
}

/// Answers one Initiate Multitransport Request during the connection sequence. A UDP failure is
/// reported to the server as `E_ABORT`, turns UDP off for the session (`udp_unavailable`, kept
/// even if this connection fails later) and the connection continues over TCP.
async fn handle_multitransport_request(
    request: MultitransportRequestPdu,
    soft_sync: bool,
    udp: &mut UdpState,
    udp_unavailable: &mut bool,
) -> MultitransportResult {
    let Some(config) = udp.triage(&request, soft_sync) else {
        return MultitransportResult::Failure(MultitransportResponsePdu::E_ABORT);
    };
    let protocol = udp::protocol_name(request.requested_protocol);
    match udp::bootstrap(request, &config).await {
        Ok(transport) => {
            tracing::info!(protocol, "UDP transport active");
            udp.transport = Some(transport);
            MultitransportResult::Success
        }
        Err(error) => {
            tracing::warn!(protocol, %error, "UDP transport failed; falling back to TCP");
            udp::mark_unavailable(udp_unavailable);
            MultitransportResult::Failure(MultitransportResponsePdu::E_ABORT)
        }
    }
}

/// The RDS AAD exchange (MS-RDPBCGR 5.4.5.4.1): the server's nonce in, the signed assertion out
/// (with `entra_nonce`, from [`Entra::nonce`]), the server's result in. Leaves the connector at the
/// basic settings exchange.
async fn prove_entra_sign_in(
    framed: &mut TokioFramed<Stream>,
    connector: &mut ClientConnector,
    entra: &Entra,
    entra_nonce: &str,
    params: &ConnectParams,
    stage: Stage,
) -> anyhow::Result<()> {
    let mut output = WriteBuf::new();
    while connector.should_perform_entra_auth() {
        let step = match connector.entra_server_nonce().map(str::to_owned) {
            Some(server_nonce) => {
                let assertion = entra.assertion(&server_nonce, entra_nonce)?;
                let written = connector
                    .submit_entra_assertion(&assertion, &mut output)
                    .map_err(|e| describe_connector_error(&e, params, stage))?;
                if written.size().is_some() {
                    framed
                        .write_all(output.filled())
                        .await
                        .context("Sending the Microsoft Entra ID sign-in")
                } else {
                    Ok(())
                }
            }
            // Reads the server's nonce or result; writes nothing.
            None => single_sequence_step(framed, connector, &mut output)
                .await
                .map_err(|e| describe_connector_error(&e, params, stage)),
        };
        zeroize::Zeroize::zeroize(output.filled_mut());
        output.clear();
        step?;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use ironrdp::pdu::rdp::headers::{BasicSecurityHeader, BasicSecurityHeaderFlags};
    use ironrdp::pdu::rdp::multitransport::RequestedProtocol;

    use super::*;

    #[tokio::test]
    async fn a_failed_bootstrap_turns_udp_off_for_the_session_at_once() {
        // A port nobody listens on: the UDP handshake gets no answer.
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = socket.local_addr().unwrap();
        drop(socket);
        let mut udp = UdpState::new(Some(BootstrapConfig {
            peer,
            server_name: "localhost".to_owned(),
            tls: UdpTlsConfig::new("localhost:3389".to_owned()),
        }));
        let request = MultitransportRequestPdu {
            security_header: BasicSecurityHeader {
                flags: BasicSecurityHeaderFlags::TRANSPORT_REQ,
            },
            request_id: 1,
            requested_protocol: RequestedProtocol::UdpFecR,
            security_cookie: [0; 16],
        };
        let mut unavailable = false;
        let result = handle_multitransport_request(request, true, &mut udp, &mut unavailable).await;
        assert!(matches!(result, MultitransportResult::Failure(_)));
        assert!(udp.transport.is_none());
        // Recorded in the session's carry-over now, not when the connection comes up.
        assert!(unavailable);
    }
}
