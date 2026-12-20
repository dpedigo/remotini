//! Server certificate trust: platform validation first, then trust on first use (TOFU).
//!
//! The TLS handshake accepts any certificate but records whether normal validation (platform roots and
//! host name) failed. [`confirm`] then decides, before any credential is sent, whether the connection
//! may continue: validated chains pass silently, otherwise the SHA-256 fingerprint is compared with the
//! pin in the known-hosts store and the user is asked when there is no pin or it differs.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::sync::LockExt;
use std::time::SystemTime;

use anyhow::Context as _;
use ironrdp_tls::CertificateValidationCallback;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::session::{CertificateDecision, CertificateInfo, CertificateTrust, SessionEvent};

/// One pinned certificate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct PinnedCertificate {
    /// Uppercase, colon-separated SHA-256 of the DER certificate.
    pub sha256: String,
    pub subject: String,
    /// UTC date (`YYYY-MM-DD`) the certificate was first trusted.
    pub first_seen: String,
}

/// The known-hosts store, keyed by `host:port`.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct KnownHosts {
    #[serde(default)]
    hosts: BTreeMap<String, PinnedCertificate>,
}

impl KnownHosts {
    /// Reads the store; a missing file is an empty store.
    pub(super) fn load(path: &Path) -> anyhow::Result<Self> {
        Ok(crate::storage::read_toml(path)?.unwrap_or_default())
    }

    /// Writes the store atomically (temp file in the same directory, then rename).
    pub(super) fn save(&self, path: &Path) -> anyhow::Result<()> {
        crate::storage::write_toml(path, self)
    }

    pub(super) fn get(&self, key: &str) -> Option<&PinnedCertificate> {
        self.hosts.get(key)
    }

    pub(super) fn insert(&mut self, key: String, pin: PinnedCertificate) {
        self.hosts.insert(key, pin);
    }
}

/// `$XDG_CONFIG_HOME/remotini/known_hosts.toml`, falling back to `~/.config`.
fn store_path() -> Option<PathBuf> {
    Some(crate::storage::config_dir()?.join("known_hosts.toml"))
}

fn host_key(host: &str, port: u16) -> String {
    format!("{}:{port}", host.to_ascii_lowercase())
}

/// Uppercase, colon-separated SHA-256 of `der`.
pub(super) fn fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    let mut out = String::with_capacity(digest.len() * 3);
    for (i, byte) in digest.iter().enumerate() {
        if i > 0 {
            out.push(':');
        }
        let _ = write!(out, "{byte:02X}");
    }
    out
}

/// What the stored pin says about a certificate that failed platform validation.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Pinned,
    Ask(CertificateTrust),
}

pub(super) fn judge(pin: Option<&PinnedCertificate>, sha256: &str) -> Verdict {
    match pin {
        Some(pin) if pin.sha256 == sha256 => Verdict::Pinned,
        Some(pin) => Verdict::Ask(CertificateTrust::Changed {
            previous_sha256: pin.sha256.clone(),
        }),
        None => Verdict::Ask(CertificateTrust::Unknown),
    }
}

/// Whether a certificate presented by the UDP transport has the fingerprint already accepted for
/// this connection.
pub(super) fn same_certificate(expected_sha256: &str, presented_der: &[u8]) -> bool {
    fingerprint(presented_der) == expected_sha256
}

/// A validation callback for the UDP transport's TLS layer: it accepts a certificate that strict
/// validation rejected only when its fingerprint is the one already accepted on the main connection.
pub(super) fn udp_callback(
    certificate: &x509_cert::Certificate,
) -> anyhow::Result<CertificateValidationCallback> {
    use x509_cert::der::Encode as _;

    let der = certificate
        .to_der()
        .context("Encoding the server certificate failed")?;
    let expected = fingerprint(&der);
    Ok(Arc::new(move |presented, endpoint, reason| {
        if same_certificate(&expected, presented) {
            tracing::debug!(
                endpoint,
                "UDP transport presented the accepted server certificate"
            );
            true
        } else {
            tracing::warn!(
                endpoint,
                presented = %fingerprint(presented),
                expected = %expected,
                %reason,
                "UDP transport presented a different server certificate; rejecting it"
            );
            false
        }
    }))
}

/// Collects the certificate the TLS handshake had to accept despite failed validation.
#[derive(Clone, Default)]
pub(super) struct ValidationRecorder {
    failure: Arc<Mutex<Option<Rejected>>>,
}

#[derive(Debug)]
struct Rejected {
    der: Vec<u8>,
    reason: String,
}

impl ValidationRecorder {
    /// A callback that records the failure and lets the handshake finish.
    ///
    /// Accepting here is safe only because [`confirm`] runs before the connector sends anything
    /// beyond the TLS handshake (CredSSP and Client Info come later).
    pub(super) fn callback(&self) -> CertificateValidationCallback {
        let failure = Arc::clone(&self.failure);
        Arc::new(move |der, _endpoint, reason| {
            *failure.locked() = Some(Rejected {
                der: der.to_vec(),
                reason: reason.to_owned(),
            });
            true
        })
    }

    fn take(&self) -> Option<Rejected> {
        self.failure.locked().take()
    }
}

/// The outcome of the trust decision.
pub(super) enum Trust {
    /// Continue connecting. `prompted` tells whether the user was asked (and the server may have timed out).
    Trusted {
        prompted: bool,
    },
    Rejected,
}

/// Decides whether to trust the server certificate, asking the user through `events` when needed.
///
/// `accepted_once` is the fingerprint of a certificate the user accepted "once" earlier in this session;
/// it is updated when the user accepts one now. Must complete before credentials are sent. Waiting for
/// the user has no timeout; dropping the reply channel counts as a rejection.
pub(super) async fn confirm(
    host: &str,
    port: u16,
    certificate: &x509_cert::Certificate,
    recorder: &ValidationRecorder,
    accepted_once: &mut Option<String>,
    events: &async_channel::Sender<SessionEvent>,
) -> anyhow::Result<Trust> {
    let Some(rejected) = recorder.take() else {
        tracing::info!(%host, port, "server certificate validated against the platform trust store");
        return Ok(Trust::Trusted { prompted: false });
    };
    let sha256 = fingerprint(&rejected.der);
    let key = host_key(host, port);
    let path = store_path();
    let store = match path.as_deref().map(KnownHosts::load).transpose() {
        Ok(store) => store.unwrap_or_default(),
        Err(error) => {
            // Without the pins, a changed certificate can only be reported as unknown. The file
            // is not overwritten (see `remember`), so fixing it brings the pins back.
            tracing::warn!(error = %format!("{error:#}"), "unreadable known-hosts file; pinned certificates are unavailable");
            KnownHosts::default()
        }
    };
    tracing::debug!(%key, %sha256, reason = %rejected.reason, "certificate failed platform validation");

    let trust = match judge(store.get(&key), &sha256) {
        Verdict::Pinned => {
            tracing::info!(%key, %sha256, "server certificate matches the pinned fingerprint");
            return Ok(Trust::Trusted { prompted: false });
        }
        // Exactly this certificate was accepted once earlier (a reconnect does not ask again).
        Verdict::Ask(_) if accepted_once.as_deref() == Some(sha256.as_str()) => {
            tracing::info!(%key, %sha256, "server certificate was accepted earlier in this session");
            return Ok(Trust::Trusted { prompted: false });
        }
        Verdict::Ask(trust) => trust,
    };

    let tbs = certificate.tbs_certificate();
    let subject = tbs.subject().to_string();
    let info = CertificateInfo {
        host: host.to_owned(),
        port,
        subject: subject.clone(),
        issuer: tbs.issuer().to_string(),
        valid_from: tbs.validity().not_before.to_string(),
        valid_until: tbs.validity().not_after.to_string(),
        sha256: sha256.clone(),
        trust,
    };
    let (reply, decision) = async_channel::bounded(1);
    if events
        .send(SessionEvent::CertificatePrompt { info, reply })
        .await
        .is_err()
    {
        return Ok(Trust::Rejected);
    }
    match decision.recv().await.unwrap_or(CertificateDecision::Reject) {
        CertificateDecision::Reject => Ok(Trust::Rejected),
        CertificateDecision::AcceptOnce => {
            *accepted_once = Some(sha256);
            Ok(Trust::Trusted { prompted: true })
        }
        CertificateDecision::AcceptAndRemember => {
            let pin = PinnedCertificate {
                sha256: sha256.clone(),
                subject,
                first_seen: today(),
            };
            // Failing to remember must not block a connection the user explicitly accepted; it
            // is then accepted for this session, as with "accept once".
            match path.as_deref().map(|p| remember(p, key, pin)).transpose() {
                Ok(Some(())) => tracing::info!("pinned the server certificate"),
                Ok(None) => {
                    tracing::warn!("no config directory; the certificate was not remembered");
                    *accepted_once = Some(sha256);
                }
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "could not remember the certificate");
                    *accepted_once = Some(sha256);
                }
            }
            Ok(Trust::Trusted { prompted: true })
        }
    }
}

/// Adds `pin` to the store at `path`.
///
/// The store is read again here, not reused from before the prompt, so pins another session
/// saved while the user was deciding are kept. An unreadable store is left as it is rather than
/// replaced by one holding only this pin, which would silently drop every other pin.
fn remember(path: &Path, key: String, pin: PinnedCertificate) -> anyhow::Result<()> {
    // Sessions run on threads of one process; serialize their read-modify-write.
    static STORE_LOCK: Mutex<()> = Mutex::new(());
    let _guard = STORE_LOCK.locked();
    let mut store = KnownHosts::load(path)
        .context("The known-hosts file is unreadable; it was left unchanged")?;
    store.insert(key, pin);
    store.save(path)
}

/// Today's UTC date as `YYYY-MM-DD`.
fn today() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    civil_date(i64::try_from(secs / 86_400).unwrap_or(0))
}

/// Days since 1970-01-01 to `YYYY-MM-DD` (Hinnant's civil-from-days).
fn civil_date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(sha256: &str) -> PinnedCertificate {
        PinnedCertificate {
            sha256: sha256.to_owned(),
            subject: "CN=test".to_owned(),
            first_seen: "2026-01-02".to_owned(),
        }
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = KnownHosts::load(&dir.path().join("nope.toml")).unwrap();
        assert!(store.get("a:3389").is_none());
    }

    #[test]
    fn save_load_lookup_replace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("known_hosts.toml");
        let mut store = KnownHosts::default();
        store.insert("host:3389".into(), pin("AA:BB"));
        store.insert("[::1]:3389".into(), pin("CC"));
        store.save(&path).unwrap();
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );

        let mut loaded = KnownHosts::load(&path).unwrap();
        assert_eq!(loaded.get("host:3389"), Some(&pin("AA:BB")));
        assert_eq!(loaded.get("[::1]:3389"), Some(&pin("CC")));
        assert!(loaded.get("host:3390").is_none());

        loaded.insert("host:3389".into(), pin("DD"));
        loaded.save(&path).unwrap();
        let reloaded = KnownHosts::load(&path).unwrap();
        assert_eq!(reloaded.get("host:3389"), Some(&pin("DD")));
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.toml");
        std::fs::write(&path, "hosts = 5").unwrap();
        assert!(KnownHosts::load(&path).is_err());
    }

    #[test]
    fn remembering_keeps_pins_saved_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts.toml");
        // Loaded before the prompt: empty. Another session pins a host while the user decides.
        let mut other = KnownHosts::default();
        other.insert("other:3389".into(), pin("AA"));
        other.save(&path).unwrap();
        remember(&path, "host:3389".into(), pin("BB")).unwrap();
        let store = KnownHosts::load(&path).unwrap();
        assert_eq!(store.get("other:3389"), Some(&pin("AA")));
        assert_eq!(store.get("host:3389"), Some(&pin("BB")));
    }

    #[test]
    fn remembering_leaves_an_unreadable_store_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts.toml");
        std::fs::write(&path, "hosts = 5").unwrap();
        assert!(remember(&path, "host:3389".into(), pin("BB")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hosts = 5");
    }

    #[test]
    fn verdicts() {
        assert_eq!(judge(None, "A"), Verdict::Ask(CertificateTrust::Unknown));
        assert_eq!(judge(Some(&pin("A")), "A"), Verdict::Pinned);
        assert_eq!(
            judge(Some(&pin("A")), "B"),
            Verdict::Ask(CertificateTrust::Changed {
                previous_sha256: "A".to_owned()
            })
        );
    }

    #[test]
    fn fingerprint_format() {
        assert_eq!(
            fingerprint(b""),
            "E3:B0:C4:42:98:FC:1C:14:9A:FB:F4:C8:99:6F:B9:24:27:AE:41:E4:64:9B:93:4C:A4:95:99:1B:78:52:B8:55"
        );
    }

    #[test]
    fn dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(20_453), "2025-12-31");
        assert_eq!(civil_date(19_782), "2024-02-29");
    }

    #[test]
    fn a_udp_certificate_must_match_the_accepted_fingerprint() {
        let expected = fingerprint(b"the accepted certificate");
        assert!(same_certificate(&expected, b"the accepted certificate"));
        assert!(!same_certificate(&expected, b"another certificate"));
    }

    #[test]
    fn host_keys_are_lowercase() {
        assert_eq!(host_key("Win11-Dev", 3389), "win11-dev:3389");
    }
}
