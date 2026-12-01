//! Saved passwords in the system keyring, through the Secret Service API: KWallet on Plasma,
//! GNOME Keyring on GNOME, or the keyring portal inside a sandbox.
//!
//! Each password is filed under the attributes `application = remotini` and `connection = <id>`
//! (the saved connection's id).
//!
//! `oo7` is built without tokio, so `zbus` runs its D-Bus connections on its own executor and the
//! file keyring's disk work on a thread pool. These functions can be awaited on any executor,
//! the GTK main loop included, without blocking it, even while the keyring asks to be unlocked.

const APPLICATION: &str = "remotini";

fn attributes(id: &str) -> [(&'static str, &str); 2] {
    [("application", APPLICATION), ("connection", id)]
}

/// The keyring, unlocked.
async fn open() -> Result<oo7::Keyring, oo7::Error> {
    let keyring = oo7::Keyring::new().await?;
    keyring.unlock().await?;
    Ok(keyring)
}

/// The saved password of connection `id`, if there is one.
pub async fn load(id: &str) -> Result<Option<String>, String> {
    async {
        let keyring = open().await?;
        let Some(item) = keyring
            .search_items(&attributes(id))
            .await?
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        item.unlock().await?;
        let secret = item.secret().await?;
        Ok(Some(
            String::from_utf8_lossy(secret.as_bytes()).into_owned(),
        ))
    }
    .await
    .map_err(|e: oo7::Error| e.to_string())
}

/// Saves `password` for connection `id`, replacing any saved one. `name` labels the entry in the
/// keyring manager.
pub async fn store(id: &str, name: &str, password: &str) -> Result<(), String> {
    let label = format!("Remote desktop password for {name}");
    // Wiped when dropped, unlike a plain String.
    let secret = oo7::Secret::text(password);
    async {
        open()
            .await?
            .create_item(&label, &attributes(id), secret, true)
            .await
    }
    .await
    .map_err(|e: oo7::Error| e.to_string())
}

/// Removes the saved password of connection `id`; nothing saved is not an error.
pub async fn forget(id: &str) -> Result<(), String> {
    async {
        let keyring = oo7::Keyring::new().await?;
        keyring.delete(&attributes(id)).await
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
        let id = "remotini-selftest";
        block_on(super::store(id, "Remotini self-test", "s3cret pass")).unwrap();
        assert_eq!(
            block_on(super::load(id)).unwrap().as_deref(),
            Some("s3cret pass")
        );
        block_on(super::store(id, "Remotini self-test", "replaced")).unwrap();
        assert_eq!(
            block_on(super::load(id)).unwrap().as_deref(),
            Some("replaced")
        );
        block_on(super::forget(id)).unwrap();
        assert_eq!(block_on(super::load(id)).unwrap(), None);
        block_on(super::forget(id)).unwrap();
    }
}
