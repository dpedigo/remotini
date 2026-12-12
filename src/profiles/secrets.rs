//! Saved passwords and Microsoft Entra ID sign-ins in the system keyring, through the Secret
//! Service API: KWallet on Plasma, GNOME Keyring on GNOME, or the keyring portal inside a sandbox.
//!
//! A saved connection's password is filed under the attributes `application = remotini` and
//! `connection = <id>` (the connection's id); its Microsoft Entra ID sign-in (a refresh token) under
//! `entra-connection = <id>`, which a search for the password never matches.
//!
//! `oo7` is built without tokio, so `zbus` runs its D-Bus connections on its own executor and the
//! file keyring's disk work on a thread pool. These functions can be awaited on any executor,
//! the GTK main loop included, without blocking it, even while the keyring asks to be unlocked.

const APPLICATION: &str = "remotini";

/// What a keyring entry holds for a saved connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Secret {
    Password,
    /// The refresh token of a Microsoft Entra ID sign-in.
    EntraSignIn,
}

impl Secret {
    fn attributes(self, id: &str) -> [(&'static str, &str); 2] {
        let key = match self {
            Self::Password => "connection",
            Self::EntraSignIn => "entra-connection",
        };
        [("application", APPLICATION), (key, id)]
    }

    /// What the user calls it: "password" or "sign-in".
    pub fn noun(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::EntraSignIn => "sign-in",
        }
    }

    fn label(self, name: &str) -> String {
        match self {
            Self::Password => format!("Remote desktop password for {name}"),
            Self::EntraSignIn => format!("Microsoft Entra ID sign-in for {name}"),
        }
    }
}

/// The keyring, unlocked.
async fn open() -> Result<oo7::Keyring, oo7::Error> {
    let keyring = oo7::Keyring::new().await?;
    keyring.unlock().await?;
    Ok(keyring)
}

/// The saved `secret` of connection `id`, if there is one.
pub async fn load(secret: Secret, id: &str) -> Result<Option<String>, String> {
    async {
        let keyring = open().await?;
        let Some(item) = keyring
            .search_items(&secret.attributes(id))
            .await?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        item.unlock().await?;
        let value = item.secret().await?;
        Ok(Some(String::from_utf8_lossy(value.as_bytes()).into_owned()))
    }
    .await
    .map_err(|e: oo7::Error| e.to_string())
}

/// Saves `value` as the `secret` of connection `id`, replacing any saved one. `name` labels the
/// entry in the keyring manager.
pub async fn store(secret: Secret, id: &str, name: &str, value: &str) -> Result<(), String> {
    let label = secret.label(name);
    // Wiped when dropped, unlike a plain String.
    let value = oo7::Secret::text(value);
    async {
        open()
            .await?
            .create_item(&label, &secret.attributes(id), value, true)
            .await
    }
    .await
    .map_err(|e: oo7::Error| e.to_string())
}

/// Removes the saved `secret` of connection `id`; nothing saved is not an error.
pub async fn forget(secret: Secret, id: &str) -> Result<(), String> {
    async {
        let keyring = oo7::Keyring::new().await?;
        keyring.delete(&secret.attributes(id)).await
    }
    .await
    .map_err(|e: oo7::Error| e.to_string())
}

#[cfg(test)]
mod tests {
    /// Talks to the real keyring: run with `cargo test keyring_round_trip -- --ignored`. Each step
    /// runs on a fresh executor, as the UI's calls may: nothing may depend on one staying alive.
    #[test]
    #[ignore = "uses the system keyring"]
    fn keyring_round_trip() {
        fn block_on<T>(future: impl Future<Output = T>) -> T {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(future)
        }
        use super::Secret::{EntraSignIn, Password};
        let id = "remotini-selftest";
        let name = "Remotini self-test";
        block_on(super::store(Password, id, name, "s3cret pass")).unwrap();
        block_on(super::store(EntraSignIn, id, name, "token")).unwrap();
        assert_eq!(
            block_on(super::load(Password, id)).unwrap().as_deref(),
            Some("s3cret pass")
        );
        block_on(super::store(Password, id, name, "replaced")).unwrap();
        assert_eq!(
            block_on(super::load(Password, id)).unwrap().as_deref(),
            Some("replaced")
        );
        block_on(super::forget(Password, id)).unwrap();
        assert_eq!(block_on(super::load(Password, id)).unwrap(), None);
        // The other secret of the same connection stays.
        assert_eq!(
            block_on(super::load(EntraSignIn, id)).unwrap().as_deref(),
            Some("token")
        );
        block_on(super::forget(EntraSignIn, id)).unwrap();
        block_on(super::forget(Password, id)).unwrap();
    }
}
