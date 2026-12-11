//! The local keyboard layout, as the session names it to the server
//! ([`crate::session::ConnectParams::keyboard_layout`]).
//!
//! On Wayland, GDK learns the layout from the compositor's keymap, which arrives a few
//! milliseconds after the display opens; until then it reports a placeholder ("English (US)").
//! [`watch`] notes the arrival, and [`ready`] waits for it, so connecting just after launch
//! (`--connect`) doesn't announce the placeholder.

use std::cell::Cell;
use std::time::Duration;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;

/// How long [`ready`] waits for the compositor's keymap.
const KEYMAP_WAIT: Duration = Duration::from_millis(500);

thread_local! {
    /// Whether [`layout_name`] can be used: the compositor's keymap has arrived, or [`ready`] gave
    /// up waiting for it.
    static READY: Cell<bool> = const { Cell::new(false) };
}

/// Starts noting the keymap's arrival. Call once at startup, before the main loop runs.
pub fn watch() {
    // Other backends (X11) know the layout as soon as the display opens.
    let wayland = gdk::Display::default()
        .is_some_and(|display| display.type_().name() == "GdkWaylandDisplay");
    match keyboard() {
        Some(keyboard) if wayland => {
            keyboard.connect_notify_local(Some("layout-names"), |_, _| READY.set(true));
        }
        // No keyboard: no keymap will arrive.
        _ => READY.set(true),
    }
}

/// Whether [`layout_name`] can be used without waiting for [`ready`].
pub fn is_ready() -> bool {
    READY.get()
}

/// Waits until the keymap has arrived, or [`KEYMAP_WAIT`].
pub async fn ready() {
    if READY.get() {
        return;
    }
    // Without a keyboard there is no keymap to wait for.
    if let Some(keyboard) = keyboard() {
        let (sender, receiver) = async_channel::bounded::<()>(1);
        let handler = keyboard.connect_notify_local(Some("layout-names"), move |_, _| {
            let _ = sender.try_send(());
        });
        if glib::future_with_timeout(KEYMAP_WAIT, receiver.recv())
            .await
            .is_err()
        {
            tracing::debug!("no keymap from the compositor; using the keyboard layout GDK reports");
        }
        keyboard.disconnect(handler);
    }
    READY.set(true);
}

/// The active layout's XKB description ("German (Neo 2)").
pub fn layout_name() -> Option<String> {
    let keyboard = keyboard()?;
    let active = usize::try_from(keyboard.active_layout_index()).ok()?;
    keyboard.layout_names().get(active).map(ToString::to_string)
}

fn keyboard() -> Option<gdk::Device> {
    gdk::Display::default()?.default_seat()?.keyboard()
}
