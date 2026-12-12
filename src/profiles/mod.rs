//! Saved connections: one TOML file per connection, the password in the system keyring.
//!
//! Files live in `$XDG_CONFIG_HOME/remotini/connections/` (default `~/.config`). A file's name
//! without `.toml` is the connection's id: it is chosen once from the connection's name and kept
//! when the connection is renamed, because the keyring entry is filed under it ([`secrets`]).
//! Unknown keys are ignored and missing ones take their defaults, so files written by other
//! versions still load.

mod connect;
mod file;
pub mod rdpfile;
pub mod secrets;

pub use connect::{InitialDisplay, parse_endpoint};

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use self::secrets::Secret;
use crate::capture::DeviceChoice;
use crate::session::{Reconnect, SharedFolder, VisualEffects};

/// Which local monitors a session uses. Each one gets its own window and remote monitor; whether
/// the windows start fullscreen is [`Profile::fullscreen`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Monitors {
    /// One window; the desktop follows its size. Fullscreen on the primary monitor.
    #[default]
    Single,
    /// One window per local monitor.
    All,
    /// One window per listed monitor that is connected, by connector name (`DP-1`, `HDMI-A-1`),
    /// which stays stable across reboots. Never empty: see [`Monitors::chosen`].
    Chosen(Vec<String>),
}

impl Monitors {
    /// The monitors in `names`, without blanks or repeats; [`Monitors::Single`] if none are left.
    pub fn chosen<S: AsRef<str>>(names: impl IntoIterator<Item = S>) -> Self {
        let mut chosen: Vec<String> = Vec::new();
        for name in names {
            let name = name.as_ref().trim();
            if !name.is_empty() && !chosen.iter().any(|known| known == name) {
                chosen.push(name.to_owned());
            }
        }
        if chosen.is_empty() {
            Self::Single
        } else {
            Self::Chosen(chosen)
        }
    }

    /// Parses the `--monitors` value: `single`, `all`, or connector names separated by commas.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "" => None,
            "single" => Some(Self::Single),
            "all" => Some(Self::All),
            list => Some(Self::chosen(list.split(','))),
        }
    }
}

/// Where system shortcuts (Super, Alt+Tab, …) go, like the "Apply Windows key combinations"
/// setting of Windows' Remote Desktop Connection. Shown to the user as "Send system shortcuts".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShortcutMode {
    /// To the remote computer only while a session window is fullscreen.
    #[default]
    Fullscreen,
    /// To the remote computer whenever a session window has focus.
    Remote,
    /// Always kept by this computer.
    Local,
}

/// How to sign in on the remote computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SignIn {
    /// With the user name and a password: saved in the keyring, or asked for when connecting.
    #[default]
    Password,
    /// Without credentials, on the remote computer's own login screen (no network level
    /// authentication).
    LoginScreen,
    /// With Microsoft Entra ID, in the browser. The user name is optional: it suggests the account.
    Entra,
}

impl SignIn {
    /// Whether signing in this way sends a password.
    pub fn uses_password(self) -> bool {
        self == Self::Password
    }

    /// Whether signing in this way uses the user name.
    pub fn uses_username(self) -> bool {
        self != Self::LoginScreen
    }

    /// The secret the keyring can hold for signing in this way.
    pub fn secret(self) -> Option<Secret> {
        match self {
            Self::Password => Some(Secret::Password),
            Self::LoginScreen => None,
            Self::Entra => Some(Secret::EntraSignIn),
        }
    }
}

/// Everything the connect form holds except the password. Its file format is [`file`]'s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// Shown in the list of saved connections.
    pub name: String,
    /// `host`, `host:port`, `[ipv6]` or `[ipv6]:port`, as typed.
    pub host: String,
    pub username: String,
    pub sign_in: SignIn,
    pub monitors: Monitors,
    /// Open the session windows fullscreen, each on its monitor.
    pub fullscreen: bool,
    pub visual_effects: VisualEffects,
    pub clipboard: bool,
    pub audio: bool,
    /// Offer a microphone to the remote computer. It starts off in every session.
    pub microphone: bool,
    pub microphone_device: DeviceChoice,
    /// Offer a camera to the remote computer. It starts off in every session.
    pub camera: bool,
    pub camera_device: DeviceChoice,
    pub shortcuts: ShortcutMode,
    pub reconnect: Reconnect,
    /// Keep the remote session from locking while the user is idle.
    pub prevent_lock: bool,
    /// Local folders the remote computer sees as drives.
    pub shared_folders: Vec<SharedFolder>,
    /// A password for this connection is in the keyring, filed under the connection's id.
    pub password_saved: bool,
    /// With [`SignIn::Entra`]: keep the sign-in in the keyring, so the next session needs no
    /// browser.
    pub stay_signed_in: bool,
    /// A Microsoft Entra ID sign-in for this connection is in the keyring, filed under its id.
    pub sign_in_saved: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            username: String::new(),
            sign_in: SignIn::Password,
            monitors: Monitors::default(),
            fullscreen: false,
            visual_effects: VisualEffects::default(),
            clipboard: true,
            audio: true,
            microphone: false,
            microphone_device: DeviceChoice::Default,
            camera: false,
            camera_device: DeviceChoice::Default,
            shortcuts: ShortcutMode::default(),
            reconnect: Reconnect::default(),
            prevent_lock: false,
            shared_folders: Vec::new(),
            password_saved: false,
            stay_signed_in: false,
            sign_in_saved: false,
        }
    }
}

impl Profile {
    /// `host · user`, or the host alone, for the list of saved connections. Not `user@host`: a
    /// user name such as `alice@corp.example.com` already has an `@`.
    pub fn summary(&self) -> String {
        if self.username.is_empty() || !self.sign_in.uses_username() {
            self.host.clone()
        } else {
            format!("{} · {}", self.host, self.username)
        }
    }

    /// Whether the connection keeps its Microsoft Entra ID sign-in in the keyring.
    pub fn keeps_sign_in(&self) -> bool {
        self.sign_in == SignIn::Entra && self.stay_signed_in
    }

    /// Whether the keyring holds `secret` for this connection.
    pub fn secret_saved(&self, secret: Secret) -> bool {
        match secret {
            Secret::Password => self.password_saved,
            Secret::EntraSignIn => self.sign_in_saved,
        }
    }

    /// Records whether the keyring holds `secret` for this connection.
    pub fn set_secret_saved(&mut self, secret: Secret, saved: bool) {
        match secret {
            Secret::Password => self.password_saved = saved,
            Secret::EntraSignIn => self.sign_in_saved = saved,
        }
    }

    /// Whether `self` signs in to the same account as `other`: the same host and user name, as
    /// typed. A saved password belongs to that account, so command-line options that change
    /// either in the form must not reuse, replace or forget it.
    pub fn same_account(&self, other: &Self) -> bool {
        self.host.trim() == other.host.trim() && self.username.trim() == other.username.trim()
    }
}

/// `path` as a drive named after the folder, made unique among `folders`; `None` if it is
/// already shared.
pub fn new_shared_folder(folders: &[SharedFolder], path: PathBuf) -> Option<SharedFolder> {
    if folders.iter().any(|folder| folder.path == path) {
        return None;
    }
    let taken: HashSet<String> = folders
        .iter()
        .map(|folder| folder.name.to_lowercase())
        .collect();
    let name = unique_name(&base_name(&path), &taken);
    Some(SharedFolder { name, path })
}

/// The folder's own name; "Folder" for the root.
fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Folder".to_owned())
}

/// `name`, or `name 2`, `name 3`… if another folder has it already. `taken` holds the other
/// names in lower case: Windows ignores case.
fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    let is_taken = |candidate: &str| taken.contains(&candidate.to_lowercase());
    if !is_taken(name) {
        return name.to_owned();
    }
    (2..)
        .map(|n| format!("{name} {n}"))
        .find(|candidate| !is_taken(candidate))
        .expect("an unused number")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub id: String,
    pub profile: Profile,
}

#[derive(Debug, Clone)]
pub struct ProfileStore {
    dir: PathBuf,
}

impl ProfileStore {
    /// `$XDG_CONFIG_HOME/remotini/connections`, falling back to `~/.config`; `None` without either.
    pub fn open_default() -> Option<Self> {
        Some(Self::at(crate::storage::config_dir()?.join("connections")))
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Every readable saved connection, sorted by name. Unreadable files are logged and skipped.
    pub fn list(&self) -> Vec<Saved> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                tracing::warn!(dir = %self.dir.display(), %error, "cannot read saved connections");
                return Vec::new();
            }
        };
        let mut saved: Vec<Saved> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter_map(|path| {
                let id = id_of(&path)?;
                load_logged(&path).map(|profile| Saved { id, profile })
            })
            .collect();
        saved.sort_by_cached_key(|s| (s.profile.name.to_lowercase(), s.id.clone()));
        saved
    }

    /// The saved connection stored under `id`, if it exists and can be read.
    pub fn get(&self, id: &str) -> Option<Saved> {
        let path = self.path(id);
        if id_of(&path).as_deref() != Some(id) {
            return None;
        }
        load_logged(&path).map(|profile| Saved {
            id: id.to_owned(),
            profile,
        })
    }

    /// The saved connection named `name` (ignoring case), if there is one.
    pub fn find_by_name(&self, name: &str) -> Option<Saved> {
        let name = name.trim().to_lowercase();
        self.list()
            .into_iter()
            .find(|s| s.profile.name.to_lowercase() == name)
    }

    /// Writes `profile` under `id`, or under a new id made from its name; returns the id.
    pub fn save(&self, id: Option<&str>, profile: &Profile) -> anyhow::Result<String> {
        let id = match id {
            Some(id) => id.to_owned(),
            None => self.new_id(&profile.name),
        };
        crate::storage::write_toml(&self.path(&id), &file::ProfileFile::from(profile))?;
        Ok(id)
    }

    pub fn delete(&self, id: &str) -> anyhow::Result<()> {
        let path = self.path(id);
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("Deleting {}", path.display()))
            }
            _ => Ok(()),
        }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.toml"))
    }

    /// A file name from `name` that no saved connection uses yet.
    fn new_id(&self, name: &str) -> String {
        let base = slug(name);
        let mut id = base.clone();
        for n in 2.. {
            if !self.path(&id).exists() {
                break;
            }
            id = format!("{base}-{n}");
        }
        id
    }
}

/// [`load`], logging and skipping a connection that cannot be read.
fn load_logged(path: &Path) -> Option<Profile> {
    load(path)
        .inspect_err(|error| {
            tracing::warn!(path = %path.display(), error = %format!("{error:#}"), "skipping a saved connection that cannot be read");
        })
        .ok()
}

fn load(path: &Path) -> anyhow::Result<Profile> {
    crate::storage::read_toml::<file::ProfileFile>(path)?
        .map(Profile::from)
        .with_context(|| format!("{} no longer exists", path.display()))
}

/// The id of a `*.toml` file, if `path` is one.
fn id_of(path: &Path) -> Option<String> {
    if path.extension()? != "toml" {
        return None;
    }
    let id = path.file_stem()?.to_str()?;
    (!id.is_empty() && !id.starts_with('.')).then(|| id.to_owned())
}

/// Lower-case ASCII letters and digits joined by single dashes, at most 40 characters;
/// `connection` when nothing is left.
fn slug(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "connection".to_owned()
    } else {
        slug.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_are_made_unique_ignoring_case() {
        let taken = HashSet::from(["documents".to_owned(), "documents 2".to_owned()]);
        assert_eq!(unique_name("Music", &taken), "Music");
        assert_eq!(unique_name("DOCUMENTS", &taken), "DOCUMENTS 3");
    }

    #[test]
    fn base_name_of_the_root() {
        assert_eq!(base_name(Path::new("/")), "Folder");
        assert_eq!(base_name(Path::new("/home/a/Scans")), "Scans");
    }

    #[test]
    fn a_folder_is_shared_once() {
        let mut folders = Vec::new();
        for path in ["/a/Docs", "/b/docs"] {
            let folder = new_shared_folder(&folders, path.into()).unwrap();
            folders.push(folder);
        }
        assert_eq!(new_shared_folder(&folders, "/a/Docs".into()), None);
        let names: Vec<&str> = folders.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Docs", "docs 2"]);
    }

    #[test]
    fn parses_monitor_arguments() {
        assert_eq!(Monitors::parse("single"), Some(Monitors::Single));
        assert_eq!(Monitors::parse("all"), Some(Monitors::All));
        assert_eq!(
            Monitors::parse("DP-1, HDMI-A-1,DP-1"),
            Some(Monitors::Chosen(vec!["DP-1".into(), "HDMI-A-1".into()]))
        );
        assert_eq!(Monitors::parse(" , "), Some(Monitors::Single));
        assert_eq!(Monitors::parse(""), None);
    }

    fn profile(name: &str) -> Profile {
        Profile {
            name: name.to_owned(),
            host: "10.0.0.5:3390".to_owned(),
            username: "alice".to_owned(),
            ..Profile::default()
        }
    }

    #[test]
    fn an_account_is_its_host_and_user_name() {
        let saved = profile("Office");
        let edited = Profile {
            name: "Renamed".to_owned(),
            fullscreen: true,
            ..saved.clone()
        };
        assert!(saved.same_account(&edited), "other settings don't matter");
        let other_user = Profile {
            username: "bob".to_owned(),
            ..saved.clone()
        };
        assert!(!saved.same_account(&other_user));
        let other_host = Profile {
            host: "10.0.0.6".to_owned(),
            ..saved.clone()
        };
        assert!(!saved.same_account(&other_host));
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Office PC"), "office-pc");
        assert_eq!(slug("  Büro / Laptop #2 "), "b-ro-laptop-2");
        assert_eq!(slug("!!!"), "connection");
        assert_eq!(slug(&"x".repeat(80)).len(), 40);
    }

    #[test]
    fn saves_lists_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::at(dir.path().join("connections"));
        assert!(
            store.list().is_empty(),
            "a missing directory is an empty list"
        );

        let mut office = profile("Office PC");
        office.monitors = Monitors::All;
        office.shortcuts = ShortcutMode::Remote;
        office.visual_effects = VisualEffects::Balanced;
        office.password_saved = true;
        let id = store.save(None, &office).unwrap();
        assert_eq!(id, "office-pc");
        let second = store.save(None, &profile("office pc")).unwrap();
        assert_eq!(second, "office-pc-2", "ids stay unique");
        store.save(None, &profile("Alpha")).unwrap();

        let names: Vec<_> = store.list().into_iter().map(|s| s.profile.name).collect();
        assert_eq!(names, ["Alpha", "Office PC", "office pc"]);
        assert_eq!(store.find_by_name("OFFICE PC").unwrap().profile, office);

        // Renaming keeps the id.
        office.name = "Desk".to_owned();
        assert_eq!(store.save(Some(&id), &office).unwrap(), id);
        assert_eq!(store.find_by_name("desk").unwrap().id, id);

        store.delete(&id).unwrap();
        store.delete(&id).unwrap();
        assert_eq!(store.list().len(), 2);
    }

    #[test]
    fn partial_and_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::at(dir.path());
        std::fs::write(
            dir.path().join("min.toml"),
            "name = \"Min\"\nhost = \"h\"\nfuture = 1\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("bad.toml"), "name = [").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "ignored").unwrap();
        let list = store.list();
        assert_eq!(list.len(), 1, "the broken file is skipped");
        let min = &list[0].profile;
        assert_eq!((min.name.as_str(), min.host.as_str()), ("Min", "h"));
        assert!(
            min.clipboard && min.audio,
            "missing keys take their defaults"
        );
    }

    #[test]
    fn summary() {
        let mut p = profile("x");
        assert_eq!(p.summary(), "10.0.0.5:3390 · alice");
        p.sign_in = SignIn::Entra;
        p.username = "alice@corp.example.com".into();
        assert_eq!(p.summary(), "10.0.0.5:3390 · alice@corp.example.com");
        p.sign_in = SignIn::LoginScreen;
        assert_eq!(p.summary(), "10.0.0.5:3390");
    }
}
