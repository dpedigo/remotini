//! GTK4 / libadwaita user interface.

mod connect;
mod devices;
mod remote;
mod style;
mod widgets;

use crate::cli::LaunchOptions;

/// Loads the app's stylesheets. Call once at startup.
pub fn install_css() {
    style::install();
}

pub fn present_connect_window(app: &adw::Application, options: &LaunchOptions) {
    connect::present(app, options);
}
