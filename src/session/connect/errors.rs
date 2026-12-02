//! What a failed connection tells the user: messages for refused negotiations and sign-ins, with
//! network failures kept recognisable for reconnecting ([`reconnect::net_error`]).

use std::io;

use anyhow::anyhow;
use ironrdp::connector::sspi::{self, credssp::NStatusCode};
use ironrdp::connector::{ConnectorError, ConnectorErrorKind};
use ironrdp::pdu::nego::FailureCode;

use crate::session::reconnect::{self, net_error};
use crate::session::{ConnectParams, CredentialsRejected};

/// A connect failure as a message a user can act on. The result keeps an [`io::Error`] of the original
/// kind so that [`reconnect::is_network_drop`] can recognise it.
pub(super) fn describe_tcp_error(error: &io::Error, host: &str, port: u16) -> anyhow::Error {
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

/// How far the connection sequence had got when a connector error happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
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
pub(super) fn describe_connector_error(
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

#[cfg(test)]
mod tests {
    use super::*;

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
