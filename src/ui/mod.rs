//! GTK4 / libadwaita user interface.

mod connect;
mod devices;
mod keyboard;
mod remote;
mod style;
mod widgets;

use crate::cli::LaunchOptions;

/// Loads the app's stylesheets and starts watching the keyboard layout. Call once at startup.
pub fn start() {
    style::install();
    keyboard::watch();
}

pub fn present_connect_window(app: &adw::Application, options: &LaunchOptions) {
    connect::present(app, options);
}
