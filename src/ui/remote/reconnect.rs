//! The reconnect overlay: a dimming scrim over the last frame with a card that shows where
//! reconnecting stands, why, and what the user can do about it.

use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::glib;

use crate::session::ReconnectStatus;
use crate::ui::widgets::Timer;

/// The status line of the card, `remaining` being the time left while waiting.
fn status_label(status: ReconnectStatus, remaining: Duration) -> Option<String> {
    match status {
        ReconnectStatus::Waiting(_) => {
            // Rounded up, so the line never reads "in 0 s" while still waiting.
            let seconds = remaining.as_millis().div_ceil(1000).max(1);
            Some(format!("Trying again in {seconds} s"))
        }
        ReconnectStatus::Offline => Some("Waiting for the network".to_owned()),
        ReconnectStatus::Connecting => Some("Connecting".to_owned()),
        ReconnectStatus::Stopped | ReconnectStatus::Locked => None,
    }
}

/// The dimming scrim with the reconnect card, shown over the desktop view.
#[derive(Clone)]
pub struct ReconnectOverlay {
    scrim: gtk::Box,
    spinner: adw::Spinner,
    icon: gtk::Image,
    title: gtk::Label,
    status: gtk::Label,
    reason: gtk::Label,
    actions: gtk::Box,
    retry: gtk::Button,
    cancel: gtk::Button,
    /// Updates the "Trying again in" countdown every second while waiting.
    countdown: Timer,
}

impl ReconnectOverlay {
    pub fn new() -> Self {
        let spinner = adw::Spinner::builder()
            .width_request(48)
            .height_request(48)
            .halign(gtk::Align::Center)
            .build();
        let icon = gtk::Image::builder()
            .pixel_size(48)
            .css_classes(["dim-label"])
            .visible(false)
            .build();
        let title = gtk::Label::builder().css_classes(["title-2"]).build();
        let status = gtk::Label::new(None);
        let reason = gtk::Label::builder()
            .css_classes(["caption", "dim-label"])
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .lines(3)
            .max_width_chars(48)
            .justify(gtk::Justification::Center)
            .build();
        let retry = gtk::Button::builder()
            .action_name("win.retry-now")
            .css_classes(["pill"])
            .build();
        let cancel = gtk::Button::builder()
            .action_name("win.disconnect")
            .css_classes(["pill"])
            .build();
        let actions = gtk::Box::builder()
            .spacing(12)
            .halign(gtk::Align::Center)
            .margin_top(6)
            .homogeneous(true)
            .build();
        actions.append(&retry);
        actions.append(&cancel);
        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .css_classes(["remotini-reconnect-card"])
            // The scrim is a horizontal box: only an expanding child is centred in it.
            .hexpand(true)
            .build();
        for widget in [
            spinner.upcast_ref::<gtk::Widget>(),
            icon.upcast_ref(),
            title.upcast_ref(),
            status.upcast_ref(),
            reason.upcast_ref(),
            actions.upcast_ref(),
        ] {
            card.append(widget);
        }
        // Targetable so it swallows the pointer; focusable so keyboard focus can leave the view.
        let scrim = gtk::Box::builder()
            .css_classes(["remotini-scrim"])
            .hexpand(true)
            .vexpand(true)
            .focusable(true)
            .visible(false)
            .build();
        // Fullscreen may have hidden the pointer or set a remote shape on the view; the card is for the user.
        scrim.set_cursor_from_name(Some("default"));
        scrim.append(&card);
        Self {
            scrim,
            spinner,
            icon,
            title,
            status,
            reason,
            actions,
            retry,
            cancel,
            countdown: Timer::default(),
        }
    }

    /// The scrim, to add as an overlay over the desktop view.
    pub fn widget(&self) -> &gtk::Box {
        &self.scrim
    }

    /// Shows the card, or updates it when already shown; true when it was just shown.
    ///
    /// Showing it moves keyboard focus to the scrim, not to a button (reachable with Tab): a stray
    /// Enter or Space at the moment of a drop must not act. `with_actions` shows the buttons.
    pub fn show(&self, status: ReconnectStatus, reason: &str, with_actions: bool) -> bool {
        self.stop_countdown();
        let stopped = matches!(status, ReconnectStatus::Stopped | ReconnectStatus::Locked);
        let icon = match status {
            ReconnectStatus::Offline => Some("network-offline-symbolic"),
            // In both Adwaita and Breeze; Breeze has no network-error-symbolic.
            ReconnectStatus::Stopped => Some("computer-fail-symbolic"),
            ReconnectStatus::Locked => Some("system-lock-screen-symbolic"),
            ReconnectStatus::Waiting(_) | ReconnectStatus::Connecting => None,
        };
        self.spinner.set_visible(icon.is_none());
        self.icon.set_visible(icon.is_some());
        self.icon.set_icon_name(icon);
        self.title.set_label(match status {
            ReconnectStatus::Locked => "Session locked",
            ReconnectStatus::Stopped => "Connection lost",
            _ => "Reconnecting…",
        });
        let remaining = match status {
            ReconnectStatus::Waiting(delay) => delay,
            _ => Duration::ZERO,
        };
        self.set_status(status, remaining);
        if !remaining.is_zero() {
            self.start_countdown(status, Instant::now() + remaining);
        }
        self.reason.set_label(reason);
        self.reason.set_tooltip_text(Some(reason));
        self.reason.set_visible(!reason.is_empty());

        self.actions.set_visible(with_actions);
        self.retry
            .set_visible(status != ReconnectStatus::Connecting);
        self.retry
            .set_label(if stopped { "Reconnect" } else { "Try Now" });
        if stopped {
            self.retry.add_css_class("suggested-action");
        } else {
            self.retry.remove_css_class("suggested-action");
        }
        self.cancel
            .set_label(if stopped { "Close" } else { "Cancel" });

        if self.scrim.is_visible() {
            return false;
        }
        self.scrim.set_visible(true);
        self.scrim.grab_focus();
        true
    }

    pub fn hide(&self) {
        self.stop_countdown();
        self.scrim.set_visible(false);
    }

    fn set_status(&self, status: ReconnectStatus, remaining: Duration) {
        let label = status_label(status, remaining);
        self.status.set_visible(label.is_some());
        self.status.set_label(label.as_deref().unwrap_or_default());
    }

    fn start_countdown(&self, status: ReconnectStatus, deadline: Instant) {
        let overlay = self.clone();
        self.countdown.start_every(Duration::from_secs(1), move || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            overlay.set_status(status, remaining);
            if remaining.is_zero() {
                // The engine announces Connecting next.
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    fn stop_countdown(&self) {
        self.countdown.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_reads_naturally() {
        let waiting = ReconnectStatus::Waiting(Duration::from_secs(8));
        assert_eq!(
            status_label(waiting, Duration::from_millis(7200)).as_deref(),
            Some("Trying again in 8 s")
        );
        assert_eq!(
            status_label(waiting, Duration::ZERO).as_deref(),
            Some("Trying again in 1 s")
        );
        assert_eq!(
            status_label(ReconnectStatus::Offline, Duration::ZERO).as_deref(),
            Some("Waiting for the network")
        );
        assert_eq!(status_label(ReconnectStatus::Stopped, Duration::ZERO), None);
        assert_eq!(status_label(ReconnectStatus::Locked, Duration::ZERO), None);
    }
}
