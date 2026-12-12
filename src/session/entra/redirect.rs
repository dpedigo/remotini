//! Receiving the Entra sign-in's redirect from the browser.
//!
//! After the sign-in, Microsoft sends the browser to
//! `ms-appx-web://Microsoft.AAD.BrokerPlugin/…?code=…&state=…`. Remotini registers itself for that
//! scheme in the user's desktop files ([`register`]), so the browser starts
//! `remotini --entra-redirect ADDRESS`. That process hands the address to the waiting session
//! ([`deliver`]) and exits. The session listens on a Unix socket named after the sign-in's random
//! `state` ([`Listener`]), so the address finds the right process and sign-in without a lookup, and
//! an address for a sign-in that is over finds no socket. The sockets are in
//! `$XDG_RUNTIME_DIR/remotini`, which only the user can open.

use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use tokio::io::AsyncReadExt as _;

/// The desktop file that makes Remotini the handler for the scheme.
const DESKTOP_FILE: &str = "remotini-entra.desktop";
const SCHEME: &str = "x-scheme-handler/ms-appx-web";
/// A redirect address is a few kilobytes at most.
const MAX_ADDRESS: u64 = 16 * 1024;
/// How long a connection to the socket may take to send its address.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait before accepting again after `accept` failed.
const ACCEPT_RETRY: Duration = Duration::from_millis(500);

/// Makes the running binary the handler for `ms-appx-web://` addresses: writes the desktop file
/// when it is missing or names another program file, and runs `xdg-mime default` when another
/// handler is the scheme's default. Blocks: it writes files and runs `xdg-mime`.
///
/// # Errors
///
/// No program file (replaced while running) or data directory, the file could not be written, or
/// `xdg-mime` failed or is missing.
pub fn register() -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("Finding Remotini's own program file")?;
    // A rebuild or upgrade replaced the running binary: registering it would leave a dead handler.
    anyhow::ensure!(
        exe.exists() && !exe.to_string_lossy().ends_with(" (deleted)"),
        "Remotini's program file was replaced while it runs"
    );
    let dir = crate::storage::data_home()
        .context("Neither XDG_DATA_HOME nor HOME is set")?
        .join("applications");
    let path = dir.join(DESKTOP_FILE);
    let contents = desktop_entry(&exe)?;
    if std::fs::read_to_string(&path).ok().as_deref() != Some(contents.as_str()) {
        std::fs::create_dir_all(&dir).with_context(|| format!("Creating {}", dir.display()))?;
        crate::storage::write_atomic(&path, contents.as_bytes())?;
        // Refreshes the MIME cache where the tool exists; desktops also watch the directory.
        let _ = Command::new("update-desktop-database").arg(&dir).status();
        tracing::info!(path = %path.display(), "registered for Entra sign-in addresses");
    }
    let current = Command::new("xdg-mime")
        .args(["query", "default", SCHEME])
        .output()
        .context("Running xdg-mime")?;
    if String::from_utf8_lossy(&current.stdout).trim() != DESKTOP_FILE {
        let status = Command::new("xdg-mime")
            .args(["default", DESKTOP_FILE, SCHEME])
            .status()
            .context("Running xdg-mime")?;
        anyhow::ensure!(status.success(), "xdg-mime default failed ({status})");
    }
    Ok(())
}

/// Hands `address` to the session waiting for its sign-in. For `remotini --entra-redirect`.
///
/// # Errors
///
/// The address has no sign-in `state`, or no session waits for it (cancelled, or over).
pub fn deliver(address: &str) -> anyhow::Result<()> {
    deliver_in(&crate::storage::runtime_dir()?, address)
}

fn deliver_in(dir: &Path, address: &str) -> anyhow::Result<()> {
    let state = state_of(address).context("This isn't a Microsoft Entra ID sign-in address")?;
    let path = socket_path(dir, &state)?;
    let mut stream = std::os::unix::net::UnixStream::connect(&path).map_err(|error| {
        if matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        ) {
            anyhow!(
                "No Remotini sign-in is waiting for this address: it was cancelled or is already over"
            )
        } else {
            anyhow::Error::new(error).context(format!("Connecting to {}", path.display()))
        }
    })?;
    stream.set_write_timeout(Some(READ_TIMEOUT))?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream
        .write_all(address.as_bytes())
        .context("Handing the address to Remotini")?;
    // Waits for the session to read it all and close, so the browser's handler doesn't exit first.
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.read(&mut [0]);
    Ok(())
}

/// The socket one sign-in waits on; removed when dropped.
pub(super) struct Listener {
    listener: tokio::net::UnixListener,
    path: PathBuf,
}

impl Listener {
    /// Listens for addresses with this sign-in's `state`.
    ///
    /// # Errors
    ///
    /// No runtime directory, or the socket could not be made.
    pub(super) fn bind(state: &str) -> anyhow::Result<Self> {
        let dir = crate::storage::runtime_dir().context("Making Remotini's runtime directory")?;
        Self::bind_in(&dir, state)
    }

    fn bind_in(dir: &Path, state: &str) -> anyhow::Result<Self> {
        let path = socket_path(dir, state)?;
        // The state is random, so a file at this path can only be a stale one.
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path)
            .with_context(|| format!("Listening on {}", path.display()))?;
        let listener = Self { listener, path };
        std::fs::set_permissions(&listener.path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("Protecting {}", listener.path.display()))?;
        Ok(listener)
    }

    /// The next address handed over. Connections that fail or send nothing are skipped.
    pub(super) async fn next(&self) -> String {
        loop {
            let stream = match self.listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    // Errors such as running out of file descriptors come back at once.
                    tracing::debug!(%error, "accepting a sign-in hand-over failed");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                    continue;
                }
            };
            let mut address = Vec::new();
            let read = tokio::time::timeout(
                READ_TIMEOUT,
                stream.take(MAX_ADDRESS).read_to_end(&mut address),
            )
            .await;
            match (read, String::from_utf8(address)) {
                (Ok(Ok(_)), Ok(address)) if !address.trim().is_empty() => return address,
                _ => tracing::debug!("skipped a connection that sent no sign-in address"),
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `DIR/entra-STATE.sock`, `DIR` being Remotini's runtime directory. The state goes into a file
/// name, so it must be the kind Remotini makes (base64url).
fn socket_path(dir: &Path, state: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        !state.is_empty()
            && state.len() <= 64
            && state
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "The sign-in address carries a state Remotini didn't make"
    );
    Ok(dir.join(format!("entra-{state}.sock")))
}

/// The `state` in the address's query.
fn state_of(address: &str) -> Option<String> {
    super::query_pairs(address)
        .find(|(name, _)| name == "state")
        .map(|(_, value)| value.into_owned())
}

fn desktop_entry(exe: &Path) -> anyhow::Result<String> {
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Remotini Sign-in\n\
         Comment=Hands Microsoft Entra ID sign-ins back to Remotini\n\
         Exec={} --entra-redirect %u\n\
         MimeType={SCHEME};\n\
         NoDisplay=true\n\
         Terminal=false\n",
        exec_argument(exe)?
    ))
}

/// `path` as one argument of a desktop file's `Exec` key: quoted, with the quoting rule's escapes,
/// then the string escape of the key's value, then `%` doubled (Desktop Entry Specification,
/// "The Exec key").
fn exec_argument(path: &Path) -> anyhow::Result<String> {
    let path = path
        .to_str()
        .filter(|path| !path.contains(['\n', '\r']))
        .context("Remotini's program file has a name a desktop file can't hold")?;
    let mut quoted = String::from("\"");
    for c in path.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    Ok(quoted.replace('\\', "\\\\").replace('%', "%%"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_comes_from_the_query() {
        let address = "ms-appx-web://Microsoft.AAD.BrokerPlugin/a85cf173?code=0.AX&state=abc_-1&session_state=s";
        assert_eq!(state_of(address).as_deref(), Some("abc_-1"));
        assert_eq!(
            state_of("ms-appx-web://x/y?error=access_denied&state=xyz#frag").as_deref(),
            Some("xyz")
        );
        assert_eq!(state_of("ms-appx-web://x/y?code=1"), None);
        assert_eq!(state_of("no state"), None);
    }

    #[test]
    fn only_a_state_remotini_makes_names_a_socket() {
        for state in ["../x", "a/b", "", "a b", &"a".repeat(65)] {
            assert!(socket_path(Path::new("/run"), state).is_err(), "{state:?}");
        }
    }

    #[test]
    fn the_exec_line_quotes_the_program() {
        assert_eq!(
            exec_argument(Path::new("/opt/my apps/remotini")).unwrap(),
            r#""/opt/my apps/remotini""#
        );
        // `$` gets the quoting rule's backslash, which the string escape doubles; `%` is doubled.
        assert_eq!(
            exec_argument(Path::new("/x/$y%z")).unwrap(),
            r#""/x/\\$y%%z""#
        );
        assert_eq!(exec_argument(Path::new(r"/x\y")).unwrap(), r#""/x\\\\y""#);
        assert!(exec_argument(Path::new("/x\ny")).is_err());
    }

    #[tokio::test]
    async fn an_address_reaches_the_listener_for_its_state() {
        let runtime = tempfile::tempdir().unwrap();
        let listener = Listener::bind_in(runtime.path(), "st4te").unwrap();
        let address = "ms-appx-web://x/y?code=c&state=st4te";
        let dir = runtime.path().to_owned();
        let sent = tokio::task::spawn_blocking(move || deliver_in(&dir, address));
        assert_eq!(listener.next().await, address);
        sent.await.unwrap().unwrap();

        let other = deliver_in(runtime.path(), "ms-appx-web://x/y?code=c&state=0ther").unwrap_err();
        assert!(other.to_string().contains("No Remotini sign-in is waiting"));
        let path = listener.path.clone();
        drop(listener);
        assert!(!path.exists());
    }
}
