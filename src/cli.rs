//! The command line: parsing it, finding the saved connection, `.rdp` file or host it names, and
//! what it asks of the app (`LaunchOptions`, `Overrides`). No GTK.

use std::io::{IsTerminal as _, Read as _};
use std::path::{Path, PathBuf};

use crate::profiles::{self, Monitors, Profile, ProfileStore, Saved, SignIn};
use crate::session::Password;

pub const USAGE: &str = "Usage: remotini [OPTIONS] [NAME | FILE.rdp | HOST[:PORT]]
       remotini --list | --version | --help

  NAME             Edit the saved connection with this name (with --connect, connect to it)
  FILE.rdp         Import the .rdp file as a new connection (with --connect, connect to it)
  HOST[:PORT]      Otherwise, connect once to this host (default port 3389); nothing is saved

Options:
  --connect        Connect immediately (requires NAME, FILE.rdp or HOST)
  --user NAME      Use this username (DOMAIN\\user or user@domain)
  --password PASSWORD
                   Use this password for the connection given here instead of the saved one
                   or asking for it. Other users on this computer can see it in the process list
  --password-stdin Read that password from standard input instead (one line, from a pipe)
  --login-screen   Connect without credentials and sign in on the remote login screen
  --entra          Sign in with Microsoft Entra ID, in the browser (the computer's name as HOST)
  --monitors WHICH Local monitors to use, one window and remote monitor each: single (the
                   default), all, or connector names separated by commas (DP-1,HDMI-A-1)
  --fullscreen     Open the session windows full screen, each on its monitor
  --windowed       Open the session windows as normal windows
  --share FOLDER   Share this folder with the remote computer, as a drive named after it.
                   Can be given more than once
  --classic-graphics
                   Ask for classic bitmap updates instead of the graphics pipeline (H.264)
  --udp            Use the reliable UDP transport when the server offers it (default)
  --no-udp         Connect over TCP only
  --list           Print the names of the saved connections, one per line
  --version        Print the version
  -h, --help       Show this help

Options that take a value also accept --option=VALUE. After --, every argument is a NAME,
FILE.rdp or HOST.

Shortcuts:
  Ctrl+Alt+Enter   Toggle full screen on all session windows
  Ctrl+Alt+Home    Minimize all session windows and give the keyboard back to this desktop
  In full screen, rest the pointer on the top edge to show the window controls.
  To choose when Super and Alt+Tab go to the remote computer, set \"Send system shortcuts\" on the
  connect form's Advanced page or use the keyboard button in the session header bar.

Set REMOTINI_LOG (for example REMOTINI_LOG=debug) to change the log level.";

/// How the app was asked to start.
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    /// The connection given on the command line.
    pub target: Option<Target>,
    /// Connects right away instead of waiting for the Connect button.
    pub connect: bool,
    /// Used for the first connection to `target` instead of asking for the password.
    pub password: Option<Password>,
    /// Ask for classic bitmap updates instead of the graphics pipeline (H.264).
    pub classic_graphics: bool,
    /// What to change in the connection the form opens with.
    pub overrides: Overrides,
}

/// Settings the command line changes in the connection the form opens with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    pub username: Option<String>,
    /// How to sign in: `--login-screen` or `--entra`.
    pub sign_in: Option<SignIn>,
    pub monitors: Option<Monitors>,
    pub fullscreen: Option<bool>,
    /// Whether to offer the reliable UDP transport.
    pub udp: Option<bool>,
    /// Folders to share, in addition to the connection's.
    pub share: Vec<PathBuf>,
}

impl Overrides {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn apply(&self, profile: &mut Profile) {
        let Self {
            username,
            sign_in,
            monitors,
            fullscreen,
            udp,
            share,
        } = self;
        if let Some(username) = username {
            profile.username.clone_from(username);
        }
        if let Some(sign_in) = *sign_in {
            profile.sign_in = sign_in;
        }
        if let Some(monitors) = monitors {
            profile.monitors.clone_from(monitors);
        }
        if let Some(fullscreen) = *fullscreen {
            profile.fullscreen = fullscreen;
        }
        if let Some(udp) = *udp {
            profile.udp = udp;
        }
        for path in share {
            let folders = &mut profile.shared_folders;
            if let Some(folder) = profiles::new_shared_folder(folders, path.clone()) {
                folders.push(folder);
            }
        }
    }
}

/// What the command line names to connect to.
#[derive(Debug, Clone)]
pub enum Target {
    /// Opened for editing, or connected to with `--connect`.
    Saved(Saved),
    /// Imported as a new connection, or connected to with `--connect`.
    File(PathBuf),
    /// Connected to once; nothing is saved.
    Host(String),
}

/// What the command line asks for.
#[derive(Debug)]
pub enum Command {
    Run(Box<Run>),
    Help,
    Version,
    /// Print the saved connections' names.
    List,
    /// Hand a Microsoft Entra ID sign-in address to the session waiting for it. The browser runs
    /// this (`--entra-redirect ADDRESS`, from the desktop file Remotini registers); not in `USAGE`.
    EntraRedirect(String),
}

/// How to start the app, before the target is looked up and standard input is read.
#[derive(Debug, Default)]
pub struct Run {
    /// Everything but the target and a password from standard input.
    pub options: LaunchOptions,
    /// The NAME, FILE.rdp or HOST argument.
    pub target: Option<String>,
    pub password_stdin: bool,
}

/// Parses the arguments (without the program name). `Err` carries the message to print.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut run = Run::default();
    // `--list` or `--version`, which take no other arguments.
    let mut alone: Option<(&'static str, Command)> = None;
    let mut others = false;
    let mut only_targets = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if only_targets || !arg.starts_with('-') {
            if run.target.is_some() {
                return Err("Only one connection name, file or host can be given".to_owned());
            }
            if arg.trim().is_empty() {
                return Err("The connection name, file or host is empty".to_owned());
            }
            run.target = Some(arg);
            others = true;
            continue;
        }
        if arg == "--" {
            only_targets = true;
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag.to_owned(), Some(value)),
            _ => (arg.clone(), None),
        };
        let flag = flag.as_str();
        let no_value = || match inline {
            Some(_) => Err(format!("{flag} doesn't take a value")),
            None => Ok(()),
        };
        let mut value = |what: &str| {
            inline
                .map(str::to_owned)
                .or_else(|| args.next())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{flag} expects {what}"))
        };
        let options = &mut run.options;
        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "--entra-redirect" => {
                let address = value("an address")?;
                if let Some((first, _)) = &alone {
                    return Err(format!("{first} and {flag} can't be combined"));
                }
                alone = Some(("--entra-redirect", Command::EntraRedirect(address)));
                continue;
            }
            "--version" | "--list" => {
                no_value()?;
                if let Some((first, _)) = &alone {
                    return Err(format!("{first} and {flag} can't be combined"));
                }
                alone = Some(if flag == "--list" {
                    ("--list", Command::List)
                } else {
                    ("--version", Command::Version)
                });
                continue;
            }
            "--connect" => {
                no_value()?;
                options.connect = true;
            }
            "--user" => options.overrides.username = Some(value("a name")?),
            "--password" => options.password = Some(Password(value("a password")?)),
            "--password-stdin" => {
                no_value()?;
                run.password_stdin = true;
            }
            "--login-screen" => {
                no_value()?;
                options.overrides.sign_in = Some(SignIn::LoginScreen);
            }
            "--entra" => {
                no_value()?;
                options.overrides.sign_in = Some(SignIn::Entra);
            }
            "--monitors" => {
                const WHAT: &str = "single, all or connector names";
                let monitors = value(WHAT)?;
                options.overrides.monitors = Some(
                    Monitors::parse(&monitors)
                        .ok_or_else(|| format!("--monitors expects {WHAT}"))?,
                );
            }
            "--fullscreen" => {
                no_value()?;
                options.overrides.fullscreen = Some(true);
            }
            "--windowed" => {
                no_value()?;
                options.overrides.fullscreen = Some(false);
            }
            "--share" => {
                let folder = PathBuf::from(value("a folder")?);
                if !folder.is_dir() {
                    return Err(format!("No folder at {}", folder.display()));
                }
                // Absolute, as the form shows it and a saved connection keeps it.
                let folder = std::path::absolute(&folder)
                    .map_err(|e| format!("Can't share {}: {e}", folder.display()))?;
                crate::session::check_shared_path(&folder)?;
                options.overrides.share.push(folder);
            }
            "--classic-graphics" => {
                no_value()?;
                options.classic_graphics = true;
            }
            "--udp" => {
                no_value()?;
                options.overrides.udp = Some(true);
            }
            "--no-udp" => {
                no_value()?;
                options.overrides.udp = Some(false);
            }
            _ => return Err(format!("Unknown option {flag}")),
        }
        others = true;
    }
    if let Some((flag, command)) = alone {
        return if others {
            Err(format!("{flag} takes no other arguments"))
        } else {
            Ok(command)
        };
    }
    if run.options.password.is_some() && run.password_stdin {
        return Err("--password and --password-stdin can't be combined".to_owned());
    }
    let password_flag = if run.password_stdin {
        Some("--password-stdin")
    } else {
        run.options.password.as_ref().map(|_| "--password")
    };
    let without_password = match run.options.overrides.sign_in {
        Some(SignIn::LoginScreen) => Some("--login-screen"),
        Some(SignIn::Entra) => Some("--entra"),
        Some(SignIn::Password) | None => None,
    };
    if let (Some(password), Some(sign_in)) = (password_flag, without_password) {
        return Err(format!(
            "{password} and {sign_in} can't be combined: {sign_in} uses no password"
        ));
    }
    if run.options.connect && run.target.is_none() {
        return Err("--connect needs a connection name, .rdp file or host".to_owned());
    }
    Ok(Command::Run(Box::new(run)))
}

/// Looks up the target and reads a password from standard input, if asked to.
pub fn prepare(run: Run) -> Result<LaunchOptions, String> {
    let Run {
        mut options,
        target,
        password_stdin,
    } = run;
    if let Some(target) = target {
        options.target = Some(resolve(&target, ProfileStore::open_default().as_ref())?);
    }
    if password_stdin {
        options.password = Some(read_password_stdin()?);
    }
    Ok(options)
}

/// The names of the saved connections, sorted.
pub fn saved_names() -> Vec<String> {
    names_in(ProfileStore::open_default().as_ref())
}

/// The names of the connections saved in `store`, sorted.
fn names_in(store: Option<&ProfileStore>) -> Vec<String> {
    store
        .map(ProfileStore::list)
        .unwrap_or_default()
        .into_iter()
        .map(|saved| saved.profile.name)
        .filter(|name| !name.is_empty())
        .collect()
}

/// What `arg` names: a `.rdp` file, else a saved connection (by name, ignoring case), else a
/// host. Something that is none of these is an error, with the saved names it may be a typo of.
fn resolve(arg: &str, store: Option<&ProfileStore>) -> Result<Target, String> {
    let path = Path::new(arg);
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("rdp"))
    {
        return if path.is_file() {
            Ok(Target::File(path.to_owned()))
        } else {
            Err(format!("No .rdp file at {arg}"))
        };
    }
    if let Some(saved) = store.and_then(|store| store.find_by_name(arg)) {
        return Ok(Target::Saved(saved));
    }
    let reason = match profiles::parse_endpoint(arg) {
        Ok(_) => return Ok(Target::Host(arg.trim().to_owned())),
        Err(reason) => reason,
    };
    let names = names_in(store);
    let close = close_names(arg, &names);
    let hint = if close.is_empty() {
        "To see the saved connections: remotini --list".to_owned()
    } else {
        let quoted: Vec<String> = close.iter().map(|name| format!("\"{name}\"")).collect();
        format!("Did you mean {}?", quoted.join(" or "))
    };
    Err(format!(
        "No saved connection is named \"{arg}\", and it isn't a host either: {}\n{hint}",
        lower_first(reason)
    ))
}

/// Saved names `arg` may be a typo of: one contains the other, or they differ by at most two
/// letters, ignoring case. At most three.
fn close_names<'a>(arg: &str, names: &'a [String]) -> Vec<&'a str> {
    let arg = arg.trim().to_lowercase();
    names
        .iter()
        .filter(|name| {
            let name = name.to_lowercase();
            let contained = name.chars().count() >= 3
                && arg.chars().count() >= 3
                && (name.contains(&arg) || arg.contains(&name));
            !name.is_empty() && (contained || edit_distance(&name, &arg) <= 2)
        })
        .take(3)
        .map(String::as_str)
        .collect()
}

/// Levenshtein distance in characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let substitution = diagonal + usize::from(ca != cb);
            diagonal = row[j + 1];
            row[j + 1] = substitution.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_lowercase().chain(chars).collect())
        .unwrap_or_default()
}

/// The password piped to standard input, without its line end.
fn read_password_stdin() -> Result<Password, String> {
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(
            "--password-stdin reads the password from a pipe, not a terminal. Leave it out to be asked for the password"
                .to_owned(),
        );
    }
    let mut text = String::new();
    stdin
        .read_to_string(&mut text)
        .map_err(|error| format!("Reading the password from standard input failed: {error}"))?;
    password_from(text)
}

/// `text` without one trailing line end (LF or CRLF); an empty password is an error.
fn password_from(mut text: String) -> Result<Password, String> {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    if text.is_empty() {
        return Err("--password-stdin read an empty password".to_owned());
    }
    Ok(Password(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::Profile;

    fn args(line: &[&str]) -> Result<Command, String> {
        parse(line.iter().map(|&arg| arg.to_owned()))
    }

    fn run(line: &[&str]) -> Run {
        match args(line) {
            Ok(Command::Run(run)) => *run,
            other => panic!("{line:?}: {other:?}"),
        }
    }

    fn error(line: &[&str]) -> String {
        match args(line) {
            Err(message) => message,
            other => panic!("{line:?} should fail: {other:?}"),
        }
    }

    #[test]
    fn options_take_values_either_way() {
        let spaced = run(&["--user", "alice", "--monitors", "all", "host"]);
        let joined = run(&["--user=alice", "--monitors=all", "host"]);
        for parsed in [spaced, joined] {
            assert_eq!(parsed.options.overrides.username.as_deref(), Some("alice"));
            assert_eq!(parsed.options.overrides.monitors, Some(Monitors::All));
            assert_eq!(parsed.target.as_deref(), Some("host"));
        }
        let password = run(&["--password=a=b", "h"]).options.password.unwrap();
        assert_eq!(password.0, "a=b", "only the first = separates");
    }

    #[test]
    fn the_last_sign_in_option_wins() {
        let entra = run(&["--login-screen", "--entra", "pc"]);
        assert_eq!(entra.options.overrides.sign_in, Some(SignIn::Entra));
        let screen = run(&["--entra", "--login-screen", "pc"]);
        assert_eq!(screen.options.overrides.sign_in, Some(SignIn::LoginScreen));
    }

    #[test]
    fn flags_without_values_refuse_one() {
        assert_eq!(
            error(&["--connect=yes", "h"]),
            "--connect doesn't take a value"
        );
        assert_eq!(error(&["--user="]), "--user expects a name");
        assert_eq!(error(&["--user"]), "--user expects a name");
    }

    #[test]
    fn udp_options_override_the_profile() {
        assert_eq!(run(&["--no-udp", "h"]).options.overrides.udp, Some(false));
        assert_eq!(run(&["--udp", "h"]).options.overrides.udp, Some(true));
        assert_eq!(
            error(&["--no-udp=yes", "h"]),
            "--no-udp doesn't take a value"
        );
    }

    #[test]
    fn help_version_and_list() {
        assert!(matches!(args(&["--connect", "-h"]), Ok(Command::Help)));
        assert!(matches!(args(&["--version"]), Ok(Command::Version)));
        assert!(matches!(args(&["--list"]), Ok(Command::List)));
        assert!(matches!(
            args(&["--entra-redirect", "ms-appx-web://x?state=s"]),
            Ok(Command::EntraRedirect(address)) if address == "ms-appx-web://x?state=s"
        ));
        assert_eq!(
            error(&["--entra-redirect", "a", "host"]),
            "--entra-redirect takes no other arguments"
        );
        assert_eq!(
            error(&["--list", "host"]),
            "--list takes no other arguments"
        );
        assert_eq!(
            error(&["--list", "--version"]),
            "--list and --version can't be combined"
        );
    }

    #[test]
    fn mistakes_are_named() {
        assert_eq!(error(&["--nope"]), "Unknown option --nope");
        assert_eq!(
            error(&["--connect"]),
            "--connect needs a connection name, .rdp file or host"
        );
        assert!(error(&["a", "b"]).starts_with("Only one"));
        assert!(error(&[""]).contains("empty"));
        assert!(error(&["--password", "x", "--password-stdin", "h"]).contains("can't be combined"));
        assert_eq!(
            error(&["--entra", "--password", "x", "h"]),
            "--password and --entra can't be combined: --entra uses no password"
        );
        assert!(error(&["--password-stdin", "--login-screen", "h"]).contains("can't be combined"));
        assert!(error(&["--monitors", ""]).starts_with("--monitors expects"));
    }

    #[test]
    fn shares_existing_folders_as_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let parsed = run(&["--share", path, "--share=.", "h"]);
        assert_eq!(
            parsed.options.overrides.share,
            [
                dir.path().to_owned(),
                std::env::current_dir().unwrap().join(".")
            ]
        );
        let missing = dir.path().join("missing");
        assert!(error(&["--share", missing.to_str().unwrap(), "h"]).starts_with("No folder at"));
    }

    #[test]
    fn a_double_dash_ends_the_options() {
        assert_eq!(
            run(&["--", "-odd name"]).target.as_deref(),
            Some("-odd name")
        );
    }

    fn store_with(names: &[&str]) -> (tempfile::TempDir, ProfileStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::at(dir.path());
        for name in names {
            let profile = Profile {
                name: (*name).to_owned(),
                host: "10.0.0.5".to_owned(),
                ..Profile::default()
            };
            store.save(None, &profile).unwrap();
        }
        (dir, store)
    }

    #[test]
    fn targets_are_files_then_names_then_hosts() {
        let (dir, store) = store_with(&["Test VM", "Office"]);
        let file = dir.path().join("work.RDP");
        std::fs::write(&file, "full address:s:h\n").unwrap();
        let resolve = |arg: &str| resolve(arg, Some(&store));

        assert!(matches!(
            resolve(file.to_str().unwrap()),
            Ok(Target::File(_))
        ));
        assert!(
            resolve("missing.rdp")
                .unwrap_err()
                .starts_with("No .rdp file")
        );
        assert!(matches!(resolve("test vm"), Ok(Target::Saved(s)) if s.profile.name == "Test VM"));
        assert!(matches!(resolve("server1:3390"), Ok(Target::Host(h)) if h == "server1:3390"));
    }

    #[test]
    fn a_misspelt_name_is_an_error_with_suggestions() {
        let (_dir, store) = store_with(&["Test VM", "Office"]);
        let message = resolve("Tset VM", Some(&store)).unwrap_err();
        assert!(
            message.contains("host names can't contain spaces"),
            "{message}"
        );
        assert!(message.ends_with("Did you mean \"Test VM\"?"), "{message}");
        let unrelated = resolve("Somewhere else", Some(&store)).unwrap_err();
        assert!(unrelated.ends_with("remotini --list"), "{unrelated}");
    }

    #[test]
    fn close_names_and_distance() {
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("", "ab"), 2);
        let names = ["Test VM".to_owned(), "Office PC".to_owned(), "x".to_owned()];
        assert_eq!(close_names("tset vm", &names), ["Test VM"]);
        assert_eq!(close_names("office", &names), ["Office PC"]);
        assert!(close_names("zzzzzz", &names).is_empty());
    }

    #[test]
    fn a_piped_password_loses_one_line_end() {
        assert_eq!(password_from("pw\n".into()).unwrap().0, "pw");
        assert_eq!(password_from("pw\r\n".into()).unwrap().0, "pw");
        assert_eq!(password_from("pw".into()).unwrap().0, "pw");
        assert_eq!(password_from(" pw \n\n".into()).unwrap().0, " pw \n");
        assert!(password_from("\n".into()).is_err());
    }

    #[test]
    fn overrides_change_only_what_was_given() {
        let saved = Profile {
            username: "bob".into(),
            fullscreen: true,
            shared_folders: vec![crate::session::SharedFolder {
                name: "Docs".into(),
                path: "/a/Docs".into(),
            }],
            ..Profile::default()
        };
        let mut profile = saved.clone();
        Overrides::default().apply(&mut profile);
        assert_eq!(profile, saved);

        let overrides = Overrides {
            username: Some("alice".into()),
            sign_in: Some(SignIn::LoginScreen),
            monitors: Some(Monitors::All),
            fullscreen: Some(false),
            udp: Some(false),
            share: vec!["/a/Docs".into(), "/b/Docs".into()],
        };
        assert!(!overrides.is_empty());
        overrides.apply(&mut profile);
        assert_eq!(profile.username, "alice");
        assert_eq!(profile.sign_in, SignIn::LoginScreen);
        assert_eq!(profile.monitors, Monitors::All);
        assert!(!profile.fullscreen);
        assert!(!profile.udp);
        let names: Vec<&str> = profile
            .shared_folders
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(
            names,
            ["Docs", "Docs 2"],
            "an already shared folder is not added again"
        );
        assert_eq!(profile.host, saved.host);
    }
}
