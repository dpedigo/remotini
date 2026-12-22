//! Reliable UDP transport (MS-RDPEUDP / MS-RDPEMT): the multitransport request decisions,
//! the UDP/TLS/RDPEMT bootstrap, and the state of one connection's tunnel.
//!
//! The connector announces `TRANSPORT_TYPE_UDP_FECR` with `SOFT_SYNC_TCP_TO_UDP` and asks
//! [`decide`] for each Initiate Multitransport Request. A successful bootstrap leaves a
//! [`UdpTransport`] that the session loop reads from and writes dynamic channel messages to. If
//! the tunnel is lost before Soft-Sync moves channels, the connection continues on TCP; after
//! Soft-Sync it must be re-established on TCP ([`UdpFailed`]).

use std::fmt;
use std::net::SocketAddr;
use std::time::Duration;

use ironrdp::pdu::rdp::multitransport::{MultitransportRequestPdu, RequestedProtocol};
use ironrdp_rdpeudp::ConnectionConfig;
use ironrdp_rdpeudp::pdu::UdpVersion;
use ironrdp_rdpeudp_tokio::{
    TunnelConfig, UdpTlsConfig, UdpTransport, UdpTransportConfig, connect_udp,
};
use tokio::sync::oneshot;

use super::reconnect;

/// What the connector and the session need to bootstrap the UDP sideband.
#[derive(Clone)]
pub(super) struct BootstrapConfig {
    pub(super) peer: SocketAddr,
    pub(super) server_name: String,
    pub(super) tls: UdpTlsConfig,
}

/// Why a multitransport request is not bootstrapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decline {
    /// UDP is turned off for this connection.
    Disabled,
    /// This protocol was already requested on this connection.
    Duplicate,
    /// The server did not negotiate Soft-Sync, which moving channels needs.
    NoSoftSync,
    /// Only reliable UDP (UDPFECR) is implemented.
    UnsupportedProtocol(RequestedProtocol),
}

impl Decline {
    pub(super) fn reason(self) -> String {
        match self {
            Self::Disabled => "UDP is off".to_owned(),
            Self::Duplicate => "the protocol was already requested".to_owned(),
            Self::NoSoftSync => "the server did not negotiate Soft-Sync".to_owned(),
            Self::UnsupportedProtocol(protocol) => {
                format!("{} is not supported", protocol_name(protocol))
            }
        }
    }

    /// Whether the decline is a UDP failure worth a warning (rather than a deliberate decline).
    pub(super) fn is_failure(self) -> bool {
        !matches!(self, Self::Disabled | Self::Duplicate)
    }
}

/// What to do with an Initiate Multitransport Request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Bootstrap,
    Decline(Decline),
}

/// Decides whether `request` is bootstrapped, from the connection settings and the requests
/// already handled on this connection.
pub(super) fn decide(
    request: &MultitransportRequestPdu,
    soft_sync: bool,
    enabled: bool,
    attempted: &[RequestedProtocol],
) -> Decision {
    if attempted.contains(&request.requested_protocol) {
        Decision::Decline(Decline::Duplicate)
    } else if !enabled {
        Decision::Decline(Decline::Disabled)
    } else if !soft_sync {
        Decision::Decline(Decline::NoSoftSync)
    } else if request.requested_protocol != RequestedProtocol::UdpFecR {
        Decision::Decline(Decline::UnsupportedProtocol(request.requested_protocol))
    } else {
        Decision::Bootstrap
    }
}

pub(super) fn protocol_name(protocol: RequestedProtocol) -> &'static str {
    match protocol {
        RequestedProtocol::UdpFecR => "UDP_FECR",
        RequestedProtocol::UdpFecL => "UDP_FECL",
    }
}

/// The UDP transport failed after Soft-Sync moved channels to it. Sits in the error chain so the
/// reconnect can establish the session again over TCP. Call [`mark_unavailable`] before raising it:
/// that is what keeps the next connection off UDP.
#[derive(Debug)]
pub(super) struct UdpFailed(pub String);

impl fmt::Display for UdpFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "The UDP transport failed: {}", self.0)
    }
}

impl std::error::Error for UdpFailed {}

pub(super) fn is_udp_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<UdpFailed>())
}

/// Caps the whole UDP bootstrap (RDP-UDP, TLS and the RDPEMT tunnel), below the connection
/// handshake timeout, so a stalled UDP attempt never fails the TCP connection.
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(12);

/// The RDP-UDP SYN/SYN+ACK timeout. The initial SYN goes at 0 s; with the initial 1 s RTO and
/// exponential backoff, retransmits go at 1 s and 3 s, so 3 s sends two SYNs and schedules a third
/// at the boundary. A reachable server answers in one RTT.
const UDP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// Brings up RDP-UDP, TLS and the RDPEMT tunnel for one Initiate Multitransport Request.
pub(super) async fn bootstrap(
    request: MultitransportRequestPdu,
    settings: &BootstrapConfig,
) -> Result<UdpTransport, String> {
    let mut config = UdpTransportConfig::new(
        settings.peer,
        settings.server_name.clone(),
        TunnelConfig {
            request_id: request.request_id,
            security_cookie: request.security_cookie,
        },
    );
    // Windows 11 servers answer version 2; a version 3 (RDPEUDP2) SYN is ignored.
    config.connection_config = ConnectionConfig {
        offer_version: UdpVersion::V2,
        ..ConnectionConfig::default()
    };
    config.tls = settings.tls.clone();
    config.handshake_timeout = UDP_HANDSHAKE_TIMEOUT;
    tokio::time::timeout(BOOTSTRAP_TIMEOUT, connect_udp(config))
        .await
        .map_err(|_| "the UDP bootstrap timed out".to_owned())?
        .map_err(|error| reconnect::error_chain(&error))
}

/// A UDP bootstrap running in the background for a live session.
pub(super) struct PendingBootstrap {
    pub(super) request_id: u32,
    pub(super) protocol: RequestedProtocol,
    pub(super) result: oneshot::Receiver<Result<UdpTransport, String>>,
    task: tokio::task::JoinHandle<()>,
}

impl PendingBootstrap {
    pub(super) fn spawn(request: MultitransportRequestPdu, config: BootstrapConfig) -> Self {
        let request_id = request.request_id;
        let protocol = request.requested_protocol;
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let result = bootstrap(request, &config).await;
            let _ = tx.send(result);
        });
        Self {
            request_id,
            protocol,
            result: rx,
            task,
        }
    }
}

impl Drop for PendingBootstrap {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The outcome of a background bootstrap, taken out of [`PendingBootstrap`].
pub(super) struct BootstrapDone {
    pub(super) request_id: u32,
    pub(super) protocol: RequestedProtocol,
    pub(super) result: Result<UdpTransport, String>,
}

/// Waits for the background bootstrap to finish; pends forever when there is none.
pub(super) async fn wait_bootstrap(pending: &mut Option<PendingBootstrap>) -> BootstrapDone {
    let Some(slot) = pending.as_mut() else {
        return std::future::pending().await;
    };
    let request_id = slot.request_id;
    let protocol = slot.protocol;
    let result = match (&mut slot.result).await {
        Ok(result) => result,
        Err(_) => Err("the UDP bootstrap task stopped".to_owned()),
    };
    *pending = None;
    BootstrapDone {
        request_id,
        protocol,
        result,
    }
}

/// Receives the next higher-layer frame from the UDP tunnel, only while `ready` (no frame is
/// waiting for Soft-Sync) and a transport exists; otherwise pends forever.
pub(super) async fn recv(transport: &mut Option<UdpTransport>, ready: bool) -> Option<Vec<u8>> {
    match (transport.as_mut(), ready) {
        (Some(transport), true) => transport.recv().await,
        _ => std::future::pending().await,
    }
}

/// The UDP transport state of one connection.
pub(super) struct UdpState {
    pub(super) transport: Option<UdpTransport>,
    /// Settings for a request that arrives after the connection is established; `None` when UDP is
    /// off or the connection cannot use it.
    pub(super) bootstrap: Option<BootstrapConfig>,
    /// Protocols requested on this connection, so a duplicate request is declined.
    pub(super) attempted: Vec<RequestedProtocol>,
    /// A frame that arrived before the Soft-Sync request was processed on TCP.
    pub(super) pending_payload: Option<Vec<u8>>,
    pub(super) pending_bootstrap: Option<PendingBootstrap>,
}

impl UdpState {
    pub(super) fn new(bootstrap: Option<BootstrapConfig>) -> Self {
        Self {
            transport: None,
            bootstrap,
            attempted: Vec::new(),
            pending_payload: None,
            pending_bootstrap: None,
        }
    }

    /// Records and logs [`decide`]'s answer to `request`. Returns the settings to bootstrap it
    /// with, or `None` when it is declined (answered with `E_ABORT`).
    pub(super) fn triage(
        &mut self,
        request: &MultitransportRequestPdu,
        soft_sync: bool,
    ) -> Option<BootstrapConfig> {
        let protocol = request.requested_protocol;
        let decision = decide(
            request,
            soft_sync,
            self.bootstrap.is_some(),
            &self.attempted,
        );
        match decision {
            Decision::Bootstrap => {
                self.attempted.push(protocol);
                self.bootstrap.clone()
            }
            Decision::Decline(decline) => {
                if decline != Decline::Duplicate {
                    self.attempted.push(protocol);
                }
                if decline.is_failure() {
                    tracing::warn!(
                        protocol = protocol_name(protocol),
                        reason = %decline.reason(),
                        "UDP transport failed; falling back to TCP"
                    );
                } else {
                    tracing::debug!(
                        protocol = protocol_name(protocol),
                        reason = %decline.reason(),
                        "declining multitransport request"
                    );
                }
                None
            }
        }
    }
}

/// Records that UDP is unavailable for the rest of the session (the flag carried across
/// reconnects), logging it once.
pub(super) fn mark_unavailable(unavailable: &mut bool) {
    if !*unavailable {
        *unavailable = true;
        tracing::info!("UDP unavailable; using TCP for this session");
    }
}

#[cfg(test)]
mod tests {
    use ironrdp::pdu::rdp::headers::{BasicSecurityHeader, BasicSecurityHeaderFlags};

    use super::*;

    fn request(protocol: RequestedProtocol) -> MultitransportRequestPdu {
        MultitransportRequestPdu {
            security_header: BasicSecurityHeader {
                flags: BasicSecurityHeaderFlags::TRANSPORT_REQ,
            },
            request_id: 7,
            requested_protocol: protocol,
            security_cookie: [0; 16],
        }
    }

    #[test]
    fn requests_are_accepted_only_when_udp_and_soft_sync_are_on() {
        let reliable = request(RequestedProtocol::UdpFecR);
        assert_eq!(decide(&reliable, true, true, &[]), Decision::Bootstrap);
        assert_eq!(
            decide(&reliable, true, false, &[]),
            Decision::Decline(Decline::Disabled)
        );
        assert_eq!(
            decide(&reliable, false, true, &[]),
            Decision::Decline(Decline::NoSoftSync)
        );
        assert_eq!(
            decide(&reliable, true, true, &[RequestedProtocol::UdpFecR]),
            Decision::Decline(Decline::Duplicate)
        );
    }

    #[test]
    fn only_reliable_udp_is_supported() {
        let lossy = request(RequestedProtocol::UdpFecL);
        assert_eq!(
            decide(&lossy, true, true, &[]),
            Decision::Decline(Decline::UnsupportedProtocol(RequestedProtocol::UdpFecL))
        );
        assert!(Decline::NoSoftSync.is_failure());
        assert!(Decline::UnsupportedProtocol(RequestedProtocol::UdpFecL).is_failure());
        assert!(!Decline::Disabled.is_failure());
        assert!(!Decline::Duplicate.is_failure());
    }

    #[test]
    fn protocol_names() {
        assert_eq!(protocol_name(RequestedProtocol::UdpFecR), "UDP_FECR");
        assert_eq!(protocol_name(RequestedProtocol::UdpFecL), "UDP_FECL");
    }
}
