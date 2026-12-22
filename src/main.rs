mod capture;
mod cli;
mod profiles;
mod session;
mod storage;
mod sync;
mod ui;

use gtk::glib;
use gtk::prelude::*;
use tracing_subscriber::EnvFilter;

const APP_ID: &str = "io.github.dpedigo.Remotini";

/// The most heaps glibc's allocator keeps.
const MAX_HEAPS: libc::c_int = 2;

fn main() -> glib::ExitCode {
    limit_heaps();
    init_logging();
    let run = match cli::parse(std::env::args().skip(1)) {
        Ok(cli::Command::Run(run)) => *run,
        Ok(cli::Command::Help) => {
            println!("{}", cli::USAGE);
            return glib::ExitCode::SUCCESS;
        }
        Ok(cli::Command::Version) => {
            println!("remotini {}", env!("CARGO_PKG_VERSION"));
            return glib::ExitCode::SUCCESS;
        }
        Ok(cli::Command::EntraRedirect(address)) => {
            return match session::deliver_entra_redirect(&address) {
                Ok(()) => glib::ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("remotini: {error:#}");
                    glib::ExitCode::FAILURE
                }
            };
        }
        Ok(cli::Command::List) => {
            for name in cli::saved_names() {
                println!("{name}");
            }
            return glib::ExitCode::SUCCESS;
        }
        Err(message) => {
            eprintln!("remotini: {message}\nTry \"remotini --help\".");
            return glib::ExitCode::FAILURE;
        }
    };
    let options = match cli::prepare(run) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("remotini: {message}");
            return glib::ExitCode::FAILURE;
        }
    };

    // Each launch is its own process, so command-line options always apply and sessions run side by side.
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_startup(|_| ui::start());
    app.connect_activate(move |app| ui::present_connect_window(app, &options));
    // Arguments are handled above; GApplication would treat a host as a file to open.
    app.run_with_args::<&str>(&[])
}

/// Limits the allocator to [`MAX_HEAPS`] heaps instead of up to 8 per core. Threads otherwise get heaps
/// of their own, and each heap keeps its free end up to a threshold, which glibc raises to twice the
/// size of the largest block it unmapped, here a frame. The short-lived tile decoding threads left up
/// to a frame's worth of free memory behind in several heaps.
fn limit_heaps() {
    // SAFETY: `mallopt` only sets a parameter of the allocator; no other thread runs yet.
    if unsafe { libc::mallopt(libc::M_ARENA_MAX, MAX_HEAPS) } == 0 {
        // Logging isn't set up yet, and the session works without the limit.
        eprintln!("remotini: could not limit the allocator's heaps");
    }
}

fn init_logging() {
    let filter = EnvFilter::try_from_env("REMOTINI_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    // Standard error, so `--list` and `--version` print only their answer.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}
