//! The session windows: one per remote monitor, driven by a controller that follows the session's
//! events.

mod capture;
mod controller;
mod dialogs;
mod geometry;
mod header;
mod input;
mod keymap;
mod plan;
mod reconnect;
mod texture;
mod view;
mod window;

pub use controller::{Closed, open};
pub use plan::{SessionPlan, local_monitors};
