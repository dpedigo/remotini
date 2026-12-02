//! GTK4 / libadwaita user interface.

mod connect;
mod devices;
mod remote;
mod style;
mod widgets;

use std::path::PathBuf;

use crate::profiles::{Monitors, Saved};

/// How the app was asked to start.
#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    /// The connection given on the command line.
    pub target: Option<Target>,
    /// Selects "Sign in with: Remote login screen".
    pub login_screen: bool,
    /// Connects right away instead of waiting for the Connect button.
    pub connect: bool,
    /// Selects the monitors to use; `None` keeps the form's (or the saved connection's).
    pub monitors: Option<Monitors>,
    /// Sets "Start in full screen"; `None` keeps the form's (or the saved connection's).
    pub fullscreen: Option<bool>,
    /// Pre-fills the username.
    pub username: Option<String>,
    /// Used for the first connection to `target` instead of asking for the password.
    pub password: Option<Password>,
    /// Ask for classic bitmap updates instead of the graphics pipeline (H.264).
    pub classic_graphics: bool,
    /// Folders to add to the form's shared folders.
    pub share: Vec<PathBuf>,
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

/// A password that never appears in `Debug` output.
#[derive(Clone)]
pub struct Password(pub String);

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password(<redacted>)")
    }
}

/// Loads the app's stylesheets. Call once at startup.
pub fn install_css() {
    style::install();
}

pub fn present_connect_window(app: &adw::Application, options: &LaunchOptions) {
    connect::present(app, options);
}
