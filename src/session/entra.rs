//! Microsoft Entra ID sign-in (RDS AAD, MS-RDPBCGR 5.4.5.4), for remote computers joined to Entra ID.
//!
//! **The token.** The remote computer accepts an Entra access token issued for its name
//! (`ms-device-service://termsrv.wvd.microsoft.com/name/NAME/user_impersonation`, `NAME` being the
//! first label of the host, the computer's own name) and bound to a key (proof of possession,
//! `req_cnf`). It comes from the authorization code flow with PKCE, in the user's browser. Remotini
//! signs in as Microsoft's Remote Desktop client: tenants allow Remote Desktop sign-ins for that
//! client. Its registered redirect is the Windows broker's `ms-appx-web://` address, which no
//! browser opens by itself: Remotini registers as its handler, and the browser hands the address
//! back through `remotini --entra-redirect` ([`redirect`]). Where that doesn't work, the user
//! pastes the address into the dialog ([`SessionEvent::EntraSignIn`]).
//!
//! **Renewal.** Remotini asks for `offline_access` too: the refresh token that comes with the
//! access token is kept in memory and renews an expired token for a reconnect without the browser.
//!
//! **Each connection** proves possession of the key: after TLS and the certificate decision, the
//! server sends a nonce, Entra gives a fresh nonce of its own, and the client signs both with the
//! token in an assertion (a JWS). The server answers with a result code, and the connection goes on
//! as with TLS, without CredSSP.
//!
//! **The form** follows the spec (MS-RDPBCGR 2.2.18.2.1, 5.4.5.4.1) as IronRDP's client does it
//! (`ironrdp_client::entra`): `ts` and `client_claims` are strings, the key in `cnf` names its
//! algorithm, and `u` is the resource the token was asked for, `/user_impersonation` included.
//! Windows refuses other forms (0x80090308, "Authentication Request is invalid").

use std::fmt;
use std::io;
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use picky::jose::jwk::Jwk;
use picky::jose::jws::{Jws, JwsAlg};
use picky::key::PrivateKey;
use reqwest::header::CONTENT_TYPE;
use sha2::{Digest as _, Sha256};
use tokio::time::Instant;
use url::Url;
use zeroize::Zeroizing;

use super::reconnect::{error_chain, net_error, transient_kind_in};
use super::{ConnectParams, Password, SessionEvent};

mod redirect;

pub use redirect::deliver;

/// Microsoft's Remote Desktop client.
const CLIENT_ID: &str = "a85cf173-4192-42f8-81fa-777a763e6e2c";
/// The redirect registered for [`CLIENT_ID`]: the Windows web account broker.
const REDIRECT_URI: &str =
    "ms-appx-web://Microsoft.AAD.BrokerPlugin/a85cf173-4192-42f8-81fa-777a763e6e2c";
const AUTHORITY: &str = "https://login.microsoftonline.com/common";
const RESOURCE_PREFIX: &str = "ms-device-service://termsrv.wvd.microsoft.com/name/";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
/// A token that expires sooner than this is renewed before connecting.
const EXPIRY_MARGIN: Duration = Duration::from_secs(120);
/// Entra's answers are small; anything bigger is not an answer.
const MAX_RESPONSE: usize = 64 * 1024;
/// The longest token lifetime believed. Entra's are about an hour; the cap keeps a huge
/// `expires_in` from overflowing the expiry time.
const MAX_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// The name Entra knows the remote computer by ("the server's hostname", MS-RDPBCGR 5.4.5.4.1): the
/// first label of `host`, the computer's own name, whatever DNS suffix reaches it. `None` for an IP
/// address, which no token can be issued for.
pub fn computer_name(host: &str) -> Option<&str> {
    if host.parse::<IpAddr>().is_ok() {
        return None;
    }
    host.split('.').next().filter(|name| !name.is_empty())
}

/// Whether `text` is an address Entra redirected to after signing in (or its query): it carries
/// an authorization code or an error. The UI uses it to enable Continue.
pub fn is_redirect(text: &str) -> bool {
    Redirect::parse(text).is_some()
}

/// Whether there is a token to connect with.
pub(super) enum SignedIn {
    Yes,
    /// The user cancelled the sign-in.
    Cancelled,
}

/// A session's Entra sign-in: the key, and the token once there is one. Kept across reconnects.
pub(super) struct Entra {
    http: reqwest::Client,
    key: PopKey,
    /// `ms-device-service://…/name/NAME/user_impersonation`: the scope asked for, and the
    /// assertion's `u`.
    resource: String,
    login_hint: Option<String>,
    token: Option<Token>,
    /// Report each refresh token (`keep` of [`super::Authentication::Entra`]).
    keep: bool,
}

impl fmt::Debug for Entra {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entra")
            .field("resource", &self.resource)
            .field("signed_in", &self.token.is_some())
            .finish_non_exhaustive()
    }
}

struct Token {
    access: Zeroizing<String>,
    expires_at: Instant,
    refresh: Option<Zeroizing<String>>,
}

/// Why a request to Entra failed.
enum Failure {
    /// Entra refused it, saying why (`error_description`). For a code or refresh token: it is
    /// expired, used, or not for this sign-in.
    Refused(String),
    /// The network, or an unexpected answer.
    Other(anyhow::Error),
}

impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

impl Failure {
    fn into_error(self, what: &str) -> anyhow::Error {
        match self {
            Self::Refused(reason) => anyhow!("Microsoft Entra ID refused {what}: {reason}"),
            Self::Other(error) => error,
        }
    }
}

impl Entra {
    /// Makes the key and the HTTPS client. `kept` is a refresh token from an earlier session;
    /// with `keep`, every refresh token Entra issues is reported.
    ///
    /// # Errors
    ///
    /// The host is an IP address, or the key or the HTTPS client could not be made.
    pub(super) async fn new(
        params: &ConnectParams,
        kept: Option<&Password>,
        keep: bool,
    ) -> anyhow::Result<Self> {
        let name = computer_name(&params.host).with_context(|| {
            format!(
                "Microsoft Entra ID sign-in needs the remote computer's name, not the address {}",
                params.host
            )
        })?;
        // Both block: the key takes a moment, the HTTPS client reads the system's certificates.
        let (key, http) = tokio::join!(
            tokio::task::spawn_blocking(PopKey::generate),
            tokio::task::spawn_blocking(https_client),
        );
        let key = key.context("Making the Microsoft Entra ID sign-in key")??;
        let http = http.context("Setting up HTTPS for Microsoft Entra ID")??;
        // A user name in the UPN form tells Entra which account to sign in with.
        let login_hint = Some(params.username.trim())
            .filter(|user| user.contains('@'))
            .map(str::to_owned);
        // A kept sign-in starts as an expired token, so the first connection renews it.
        let token = kept.map(|kept| Token {
            access: Zeroizing::default(),
            expires_at: Instant::now(),
            refresh: Some(Zeroizing::new(kept.0.clone())),
        });
        Ok(Self {
            http,
            key,
            resource: format!("{RESOURCE_PREFIX}{name}/user_impersonation"),
            login_hint,
            token,
            keep,
        })
    }

    fn scope(&self) -> String {
        format!("{} offline_access", self.resource)
    }

    /// Makes sure there is a token that stays valid for a while: the one there is, a renewed one,
    /// or one from signing in in the browser, which `events` asks the UI for.
    ///
    /// # Errors
    ///
    /// Entra could not be reached (with the transient `io::Error` kept), or answered unexpectedly.
    pub(super) async fn sign_in(
        &mut self,
        events: &async_channel::Sender<SessionEvent>,
    ) -> anyhow::Result<SignedIn> {
        if let Some(token) = &self.token {
            if Instant::now() + EXPIRY_MARGIN < token.expires_at {
                return Ok(SignedIn::Yes);
            }
            if let Some(refresh) = token.refresh.clone() {
                match self.renew(&refresh).await {
                    Ok(mut token) => {
                        tracing::info!("renewed the Microsoft Entra ID token");
                        // Without a new refresh token, the one used stays good.
                        token.refresh.get_or_insert(refresh);
                        self.set_token(token, events).await;
                        return Ok(SignedIn::Yes);
                    }
                    Err(Failure::Refused(reason)) => {
                        tracing::info!(%reason, "renewing the Microsoft Entra ID token was refused");
                    }
                    Err(Failure::Other(error)) => return Err(error),
                }
            }
            self.token = None;
        }
        self.sign_in_with_browser(events).await
    }

    /// Asks the UI to sign in in the browser until it brings back a code Entra accepts, or the user
    /// cancels. A paste that isn't the right address, and a code Entra refuses, are asked again.
    async fn sign_in_with_browser(
        &mut self,
        events: &async_channel::Sender<SessionEvent>,
    ) -> anyhow::Result<SignedIn> {
        match tokio::task::spawn_blocking(redirect::register).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(error = %error_chain(&*error), "Remotini can't receive the Entra sign-in from the browser; the address has to be pasted");
            }
            Err(error) => tracing::warn!(%error, "registering for Entra sign-in addresses failed"),
        }
        let mut problem = None;
        loop {
            let request = Authorization::new(&self.scope(), self.login_hint.as_deref())?;
            let listener = redirect::Listener::bind(&request.state)
                .inspect_err(|error| {
                    tracing::warn!(error = %error_chain(&**error), "can't receive the Entra sign-in from the browser");
                })
                .ok();
            let (reply, answer) = async_channel::bounded(1);
            // Dropped when this attempt has its answer, which closes the dialog.
            let (waiting, settled) = async_channel::bounded::<()>(1);
            let asked = events
                .send(SessionEvent::EntraSignIn {
                    url: request.url.to_string(),
                    problem: problem.take(),
                    reply,
                    settled,
                })
                .await;
            if asked.is_err() {
                return Ok(SignedIn::Cancelled);
            }
            let address = tokio::select! {
                pasted = answer.recv() => match pasted {
                    Ok(pasted) => pasted,
                    Err(_) => return Ok(SignedIn::Cancelled),
                },
                handed = handed_over(listener.as_ref()) => handed,
            };
            // Closes the dialog and the socket now, not after redeeming the code.
            drop((waiting, listener));
            let address = Zeroizing::new(address);
            let code = match Redirect::parse(&address) {
                None => {
                    problem = Some("That isn't the address the browser was sent to.".to_owned());
                    continue;
                }
                Some(Redirect::Error(reason)) => {
                    problem = Some(format!("Signing in failed: {reason}"));
                    continue;
                }
                Some(Redirect::Code { state, .. }) if state.as_deref() != Some(&request.state) => {
                    problem = Some(
                        "That address belongs to an earlier sign-in. Sign in again with the page Remotini opened last."
                            .to_owned(),
                    );
                    continue;
                }
                Some(Redirect::Code { code, .. }) => code,
            };
            match self.redeem(&code, &request.verifier).await {
                Ok(token) => {
                    tracing::info!("signed in with Microsoft Entra ID");
                    self.set_token(token, events).await;
                    return Ok(SignedIn::Yes);
                }
                Err(Failure::Refused(reason)) => {
                    problem = Some(format!("Microsoft Entra ID refused the sign-in: {reason}"));
                }
                Err(Failure::Other(error)) => return Err(error),
            }
        }
    }

    /// Uses `token`, and reports its refresh token when the sign-in is kept and it is a new one.
    async fn set_token(&mut self, token: Token, events: &async_channel::Sender<SessionEvent>) {
        let current = self
            .token
            .as_ref()
            .and_then(|token| token.refresh.as_deref());
        if self.keep
            && let Some(refresh) = &token.refresh
            && current != Some(&**refresh)
        {
            let kept = SessionEvent::EntraSignInKept {
                refresh_token: Password(refresh.to_string()),
            };
            let _ = events.send(kept).await;
        }
        self.token = Some(token);
    }

    async fn redeem(&self, code: &str, verifier: &str) -> Result<Token, Failure> {
        let grant = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier),
        ];
        self.token_request(&grant, "redeeming the sign-in").await
    }

    async fn renew(&self, refresh: &str) -> Result<Token, Failure> {
        let grant = [("grant_type", "refresh_token"), ("refresh_token", refresh)];
        self.token_request(&grant, "renewing the sign-in").await
    }

    /// Asks for a token with the `grant` pairs, bound to the key.
    async fn token_request(&self, grant: &[(&str, &str)], what: &str) -> Result<Token, Failure> {
        let scope = self.scope();
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        form.extend_pairs(grant).extend_pairs([
            ("client_id", CLIENT_ID),
            ("scope", &scope),
            ("redirect_uri", REDIRECT_URI),
            ("req_cnf", &self.key.req_cnf),
        ]);
        let url = format!("{AUTHORITY}/oauth2/v2.0/token");
        let answer = self.post(&url, Zeroizing::new(form.finish()), what).await?;
        let response: TokenResponse = serde_json::from_slice(&answer).with_context(|| {
            format!("Microsoft Entra ID answered {what} with something unexpected")
        })?;
        Ok(response.into_token(&self.resource)?)
    }

    /// A fresh nonce from Entra, for one connection's assertion.
    ///
    /// # Errors
    ///
    /// Entra could not be reached (with the transient `io::Error` kept) or refused.
    pub(super) async fn nonce(&self) -> anyhow::Result<String> {
        let url = format!("{AUTHORITY}/oauth2/token");
        let body = Zeroizing::new("grant_type=srv_challenge".to_owned());
        let what = "the request for a sign-in nonce";
        let answer = self
            .post(&url, body, what)
            .await
            .map_err(|failure| failure.into_error(what))?;
        let response: NonceResponse = serde_json::from_slice(&answer)
            .context("Microsoft Entra ID answered the nonce request with something unexpected")?;
        anyhow::ensure!(
            !response.nonce.is_empty(),
            "Microsoft Entra ID sent an empty nonce"
        );
        Ok(response.nonce)
    }

    /// The signed assertion for the server's nonce and Entra's, in the spec's form (see the module
    /// documentation).
    ///
    /// # Errors
    ///
    /// Not signed in, or signing failed.
    pub(super) fn assertion(
        &self,
        server_nonce: &str,
        entra_nonce: &str,
    ) -> anyhow::Result<Zeroizing<String>> {
        let token = self
            .token
            .as_ref()
            .context("Not signed in with Microsoft Entra ID")?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("The system clock is before 1970")?
            .as_secs();
        let client_claims = serde_json::json!({ "aad_nonce": entra_nonce }).to_string();
        let payload = serde_json::to_vec(&serde_json::json!({
            "ts": timestamp.to_string(),
            "at": token.access.as_str(),
            "u": self.resource,
            "nonce": server_nonce,
            "cnf": { "jwk": { "kty": "RSA", "e": self.key.e, "n": self.key.n, "alg": "RS256" } },
            "client_claims": client_claims,
        }))?;
        let mut jws = Jws::new(JwsAlg::RS256, payload);
        jws.header.kid = Some(self.key.req_cnf.clone());
        let encoded = jws.encode(&self.key.private);
        zeroize::Zeroize::zeroize(&mut jws.payload);
        Ok(Zeroizing::new(
            encoded.context("Signing the Microsoft Entra ID assertion")?,
        ))
    }

    /// Posts the form `body`. Wiping secrets from memory is best-effort: `body` is moved into the
    /// request without a copy, but reqwest's own buffers (the request and the answer's chunks) are
    /// freed without being wiped.
    async fn post(
        &self,
        url: &str,
        mut body: Zeroizing<String>,
        what: &str,
    ) -> Result<Zeroizing<Vec<u8>>, Failure> {
        let response = self
            .http
            .post(url)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(std::mem::take(&mut *body))
            .send()
            .await
            .map_err(|error| http_error(&error, what))?;
        let status = response.status();
        let answer = read_body(response, what).await?;
        if status.is_success() {
            return Ok(answer);
        }
        // OAuth errors come as JSON with a description ("AADSTS…: why").
        if status.is_client_error()
            && let Ok(error) = serde_json::from_slice::<ErrorResponse>(&answer)
        {
            return Err(Failure::Refused(reason(
                error.error,
                error.error_description.as_deref(),
            )));
        }
        Err(status_error(status, what).into())
    }
}

/// An unexpected HTTP status. Entra being unavailable or busy (5xx, 429) is temporary, so it keeps
/// a transient `io::Error` in the chain: a reconnect tries again.
fn status_error(status: reqwest::StatusCode, what: &str) -> anyhow::Error {
    let message = format!("Microsoft Entra ID answered {what} with HTTP status {status}");
    if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        net_error(io::ErrorKind::ConnectionAborted, message)
    } else {
        anyhow!(message)
    }
}

fn https_client() -> anyhow::Result<reqwest::Client> {
    let tls =
        ironrdp_tls::rustls_client_config(ironrdp_tls::CertificateValidation::Strict, "", None)
            .context("Setting up HTTPS for Microsoft Entra ID")?;
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(HTTP_TIMEOUT)
        .build()
        .context("Setting up HTTPS for Microsoft Entra ID")
}

/// The answer's body, up to [`MAX_RESPONSE`]: a bigger one is refused, not cut short.
async fn read_body(
    mut response: reqwest::Response,
    what: &str,
) -> Result<Zeroizing<Vec<u8>>, Failure> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| http_error(&error, what))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE {
            return Err(anyhow!(
                "Microsoft Entra ID answered {what} with more than {MAX_RESPONSE} bytes"
            )
            .into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A failed HTTPS request. Network failures keep a transient `io::Error` in the chain, so a
/// reconnect tries again.
fn http_error(error: &reqwest::Error, what: &str) -> anyhow::Error {
    let message = format!(
        "Could not reach Microsoft Entra ID for {what}: {}",
        error_chain(error)
    );
    let kind = transient_kind_in(error).or_else(|| {
        if error.is_timeout() {
            Some(io::ErrorKind::TimedOut)
        } else if error.is_connect() {
            Some(io::ErrorKind::HostUnreachable)
        } else {
            None
        }
    });
    match kind {
        Some(kind) => net_error(kind, message),
        None => anyhow!(message),
    }
}

/// Why Entra refused: the first line of its description ("AADSTS…: why"), or its error code.
fn reason(error: String, description: Option<&str>) -> String {
    description
        .and_then(|text| text.lines().next())
        .filter(|line| !line.is_empty())
        .map_or(error, str::to_owned)
}

fn random_text() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("No random numbers: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// The address the browser hands over through `listener`; never, without one.
async fn handed_over(listener: Option<&redirect::Listener>) -> String {
    match listener {
        Some(listener) => {
            let address = listener.next().await;
            tracing::info!("the browser handed over the Entra sign-in");
            address
        }
        None => std::future::pending().await,
    }
}

/// The pairs in the query of `text`, a whole address or only its query.
fn query_pairs(text: &str) -> url::form_urlencoded::Parse<'_> {
    let text = text.trim();
    let query = text.split_once('?').map_or(text, |(_, query)| query);
    let query = query.split('#').next().unwrap_or_default();
    url::form_urlencoded::parse(query.as_bytes())
}

/// One browser sign-in: the page to open, and what its answer must match.
struct Authorization {
    url: Url,
    state: String,
    verifier: Zeroizing<String>,
}

impl Authorization {
    fn new(scope: &str, login_hint: Option<&str>) -> anyhow::Result<Self> {
        let state = random_text()?;
        let verifier = Zeroizing::new(random_text()?);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = Url::parse(&format!("{AUTHORITY}/oauth2/v2.0/authorize"))?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("client_id", CLIENT_ID)
                .append_pair("response_type", "code")
                .append_pair("scope", scope)
                .append_pair("redirect_uri", REDIRECT_URI)
                .append_pair("state", &state)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256")
                // Without it, a browser already signed in goes straight on to the redirect,
                // leaving no moment to open the developer tools and read its address.
                .append_pair("prompt", "select_account");
            if let Some(hint) = login_hint {
                query.append_pair("login_hint", hint);
            }
        }
        Ok(Self {
            url,
            state,
            verifier,
        })
    }
}

/// What the browser was sent to after signing in.
#[derive(Debug, PartialEq, Eq)]
enum Redirect {
    Code {
        code: Zeroizing<String>,
        state: Option<String>,
    },
    /// Signing in failed; Entra's description, or its error code.
    Error(String),
}

impl Redirect {
    /// Reads the whole address or only its query. `None` without a code or an error.
    fn parse(text: &str) -> Option<Self> {
        let mut code = None;
        let mut state = None;
        let mut error = None;
        let mut description = None;
        for (name, value) in query_pairs(text) {
            match name.as_ref() {
                "code" => code = Some(Zeroizing::new(value.into_owned())),
                "state" => state = Some(value.into_owned()),
                "error" => error = Some(value.into_owned()),
                "error_description" => description = Some(value.into_owned()),
                _ => {}
            }
        }
        if let Some(error) = error {
            return Some(Self::Error(reason(error, description.as_deref())));
        }
        code.filter(|code| !code.is_empty())
            .map(|code| Self::Code { code, state })
    }
}

/// The session's RSA key that the token is bound to.
struct PopKey {
    private: PrivateKey,
    /// The public key's modulus and exponent, base64url as in a JWK.
    n: String,
    e: String,
    /// The `req_cnf` that binds a token to this key, also the assertion's `kid`: base64url of
    /// `{"kid":THUMBPRINT}`, the RFC 7638 thumbprint of the public key.
    req_cnf: String,
}

impl PopKey {
    fn generate() -> anyhow::Result<Self> {
        let private = PrivateKey::generate_rsa(2048).context("Making an RSA key")?;
        let public = private.to_public_key().context("Making an RSA key")?;
        let jwk =
            serde_json::to_value(Jwk::from_public_key(&public).context("Making an RSA key")?)?;
        let field = |name: &str| {
            jwk.get(name)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("The RSA key has no {name}"))
        };
        let (n, e) = (field("n")?, field("e")?);
        let req_cnf =
            URL_SAFE_NO_PAD.encode(serde_json::json!({ "kid": thumbprint(&n, &e) }).to_string());
        Ok(Self {
            private,
            n,
            e,
            req_cnf,
        })
    }
}

/// RFC 7638: SHA-256 of the required members in lexicographic order, without whitespace.
fn thumbprint(n: &str, e: &str) -> String {
    let canonical = format!(r#"{{"e":"{e}","kty":"RSA","n":"{n}"}}"#);
    URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()))
}

#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: Zeroizing<String>,
    token_type: String,
    expires_in: u64,
    scope: Option<String>,
    refresh_token: Option<Zeroizing<String>>,
}

impl TokenResponse {
    /// A proof-of-possession token, not empty, not expired, and for `resource` if the answer says
    /// what it is for (as IronRDP's client checks it).
    fn check(&self, resource: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.token_type.eq_ignore_ascii_case("pop"),
            "Microsoft Entra ID issued a {} token instead of a proof-of-possession token",
            self.token_type
        );
        anyhow::ensure!(
            !self.access_token.is_empty() && self.expires_in > 0,
            "Microsoft Entra ID issued an empty or expired token"
        );
        if let Some(scope) = &self.scope {
            anyhow::ensure!(
                scope
                    .split_ascii_whitespace()
                    .any(|granted| granted.eq_ignore_ascii_case(resource)),
                "Microsoft Entra ID issued a token for something else ({scope})"
            );
        }
        Ok(())
    }

    /// The token, once [`Self::check`]ed. Its lifetime is at most [`MAX_LIFETIME`].
    fn into_token(self, resource: &str) -> anyhow::Result<Token> {
        self.check(resource)?;
        Ok(Token {
            access: self.access_token,
            expires_at: Instant::now() + Duration::from_secs(self.expires_in).min(MAX_LIFETIME),
            refresh: self.refresh_token.filter(|token| !token.is_empty()),
        })
    }
}

#[derive(serde::Deserialize)]
struct NonceResponse {
    #[serde(rename = "Nonce")]
    nonce: String,
}

#[derive(serde::Deserialize)]
struct ErrorResponse {
    error: String,
    error_description: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_computer_name_is_the_first_label() {
        assert_eq!(computer_name("pc-42.corp.example.com"), Some("pc-42"));
        assert_eq!(computer_name("PC-42"), Some("PC-42"));
        assert_eq!(computer_name("10.0.0.5"), None);
        assert_eq!(computer_name("fe80::1"), None);
        assert_eq!(computer_name(""), None);
    }

    #[test]
    fn reads_the_code_from_the_whole_address_or_its_query() {
        let address = "ms-appx-web://Microsoft.AAD.BrokerPlugin/a85cf173-4192-42f8-81fa-777a763e6e2c?code=0.AX%2Fabc&state=xyz&session_state=s";
        let expected = Redirect::Code {
            code: Zeroizing::new("0.AX/abc".to_owned()),
            state: Some("xyz".to_owned()),
        };
        assert_eq!(Redirect::parse(address), Some(expected));
        assert!(matches!(
            Redirect::parse("  code=abc&state=xyz\n"),
            Some(Redirect::Code { .. })
        ));
        assert!(is_redirect(address));
    }

    #[test]
    fn an_error_redirect_gives_its_description() {
        let address = "ms-appx-web://x/y?error=access_denied&error_description=AADSTS50105%3A+Not+assigned%0D%0ATrace+ID%3A+1&state=xyz";
        assert_eq!(
            Redirect::parse(address),
            Some(Redirect::Error("AADSTS50105: Not assigned".to_owned()))
        );
        assert_eq!(
            Redirect::parse("?error=access_denied"),
            Some(Redirect::Error("access_denied".to_owned()))
        );
    }

    #[test]
    fn anything_else_is_not_a_redirect() {
        assert!(!is_redirect(""));
        assert!(!is_redirect(
            "https://login.microsoftonline.com/common/oauth2/v2.0/authorize"
        ));
        assert!(!is_redirect("ms-appx-web://x/y?code=&state=xyz"));
    }

    #[test]
    fn entra_unavailable_or_busy_is_retried() {
        use reqwest::StatusCode;
        for status in [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            let error = status_error(status, "the test");
            assert!(super::super::reconnect::is_network_drop(&error), "{status}");
        }
        let error = status_error(StatusCode::NOT_FOUND, "the test");
        assert!(!super::super::reconnect::is_network_drop(&error));
    }

    fn token_answer(token_type: &str, scope: Option<&str>) -> TokenResponse {
        TokenResponse {
            access_token: Zeroizing::new("TOKEN".to_owned()),
            token_type: token_type.to_owned(),
            expires_in: 3600,
            scope: scope.map(str::to_owned),
            refresh_token: None,
        }
    }

    #[test]
    fn only_a_pop_token_for_the_computer_is_kept() {
        let resource = "ms-device-service://termsrv.wvd.microsoft.com/name/pc/user_impersonation";
        let granted = "ms-device-service://termsrv.wvd.microsoft.com/Name/PC/user_impersonation offline_access";
        assert!(token_answer("pop", Some(granted)).check(resource).is_ok());
        assert!(token_answer("PoP", None).check(resource).is_ok());
        assert!(
            token_answer("Bearer", Some(granted))
                .check(resource)
                .is_err()
        );
        assert!(
            token_answer("pop", Some("offline_access"))
                .check(resource)
                .is_err()
        );
    }

    #[test]
    fn a_huge_lifetime_is_capped() {
        let mut answer = token_answer("pop", None);
        answer.expires_in = u64::MAX;
        let token = answer.into_token("resource").unwrap();
        assert!(token.expires_at <= Instant::now() + MAX_LIFETIME);
    }

    #[tokio::test]
    async fn an_oversized_answer_is_refused() {
        let body = |len| reqwest::Response::from(http::Response::new(vec![b'x'; len]));
        let fits = read_body(body(MAX_RESPONSE), "the test").await;
        assert_eq!(fits.ok().map(|body| body.len()), Some(MAX_RESPONSE));
        let Err(Failure::Other(error)) = read_body(body(MAX_RESPONSE + 1), "the test").await else {
            panic!("an answer over the limit was accepted");
        };
        assert!(error.to_string().contains("more than"), "{error}");
    }

    #[test]
    fn the_sign_in_page_asks_for_the_computer_with_pkce() {
        let request = Authorization::new("SCOPE", Some("user@example.com")).unwrap();
        let query: std::collections::HashMap<_, _> = request.url.query_pairs().collect();
        assert_eq!(query["client_id"], CLIENT_ID);
        assert_eq!(query["redirect_uri"], REDIRECT_URI);
        assert_eq!(query["scope"], "SCOPE");
        assert_eq!(query["state"], request.state);
        assert_eq!(query["login_hint"], "user@example.com");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["prompt"], "select_account");
        assert_eq!(
            query["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(request.verifier.as_bytes()))
        );
    }

    #[test]
    fn thumbprint_matches_rfc_7638() {
        let n = "0vx7agoebGcQSuuPiLJXZptN9nndrQmbXEps2aiAFbWhM78LhWx4cbbfAAtVT86zwu1RK7aPFFxuhDR1L6tSoc_BJECPebWKRXjBZCiFV4n3oknjhMstn64tZ_2W-5JsGY4Hc5n9yBXArwl93lqt7_RN5w6Cf0h4QyQ5v-65YGjQR0_FDW2QvzqY368QQMicAtaSqzs8KJZgnYb9c7d0zgdAZHzu6qMQvRL5hajrn1n91CbOpbISD08qNLyrdkt-bFTWhAI4vMQFh6WeZu0fM4lFd2NcRwr3XPksINHaQ-G_xBniIqbw0Ls1jF44-csFCur-kEgU8awapJzKnqDKgw";
        assert_eq!(
            thumbprint(n, "AQAB"),
            "NzbLsXh8uDCcd-6MNwXF4W_7noWXFZAfHkxZsRGC9Xs"
        );
    }

    /// The assertion's form as MS-RDPBCGR 2.2.18.2.1 shows it, which Windows checks.
    #[tokio::test]
    async fn a_kept_sign_in_is_renewed_first() {
        let mut params = ConnectParams::for_tests();
        params.host = "pc-42".into();
        let kept = Password("KEPT".into());
        let entra = Entra::new(&params, Some(&kept), true).await.unwrap();
        let token = entra.token.as_ref().unwrap();
        assert!(token.expires_at <= Instant::now(), "not renewed first");
        assert_eq!(token.refresh.as_deref().map(String::as_str), Some("KEPT"));
        assert!(entra.keep);
    }

    #[tokio::test]
    async fn only_a_new_refresh_token_is_reported() {
        let mut params = ConnectParams::for_tests();
        params.host = "pc-42".into();
        let kept = Password("OLD".into());
        let mut entra = Entra::new(&params, Some(&kept), true).await.unwrap();
        let (events, reported) = async_channel::unbounded();
        let token = |refresh: &str| Token {
            access: Zeroizing::new("TOKEN".to_owned()),
            expires_at: Instant::now() + Duration::from_secs(3600),
            refresh: Some(Zeroizing::new(refresh.to_owned())),
        };
        // A renewal that kept the refresh token it used: nothing new to keep.
        entra.set_token(token("OLD"), &events).await;
        assert!(reported.is_empty());
        entra.set_token(token("NEW"), &events).await;
        let Ok(SessionEvent::EntraSignInKept { refresh_token }) = reported.try_recv() else {
            panic!("the new refresh token was not reported");
        };
        assert_eq!(refresh_token.0, "NEW");
    }

    #[tokio::test]
    async fn the_assertion_follows_the_spec() {
        let mut params = ConnectParams::for_tests();
        params.host = "pc-42.corp.example.com".into();
        let mut entra = Entra::new(&params, None, false).await.unwrap();
        assert_eq!(
            entra.resource,
            "ms-device-service://termsrv.wvd.microsoft.com/name/pc-42/user_impersonation"
        );
        assert!(entra.assertion("server", "entra").is_err());
        entra.token = Some(Token {
            access: Zeroizing::new("TOKEN".to_owned()),
            expires_at: Instant::now() + Duration::from_secs(3600),
            refresh: None,
        });

        let assertion = entra.assertion("server", "entra").unwrap();
        let public = entra.key.private.to_public_key().unwrap();
        let jws = Jws::decode(&assertion, &public).unwrap();
        assert_eq!(jws.header.alg, JwsAlg::RS256);
        assert_eq!(jws.header.kid, Some(entra.key.req_cnf.clone()));
        let claims: serde_json::Value = serde_json::from_slice(&jws.payload).unwrap();
        assert!(claims["ts"].is_string());
        assert_eq!(claims["at"], "TOKEN");
        assert_eq!(claims["u"], entra.resource);
        assert_eq!(claims["nonce"], "server");
        assert_eq!(claims["client_claims"], r#"{"aad_nonce":"entra"}"#);
        assert_eq!(claims["cnf"]["jwk"]["n"], entra.key.n);
        assert_eq!(claims["cnf"]["jwk"]["alg"], "RS256");
    }

    /// Reaches Microsoft: run with `cargo test entra_nonce -- --ignored`.
    #[tokio::test]
    #[ignore = "needs the internet"]
    async fn entra_nonce_from_microsoft() {
        let mut params = ConnectParams::for_tests();
        params.host = "pc".into();
        let entra = Entra::new(&params, None, false).await.unwrap();
        assert!(!entra.nonce().await.unwrap().is_empty());
    }
}
