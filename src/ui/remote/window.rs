//! One window of a session: a header bar with the menu and a view of its slice of the desktop.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;

use super::capture::{CaptureControls, CaptureState, icon};
use super::geometry::WindowDesc;
use super::header::{
    FULLSCREEN_BAR_CLASS, FULLSCREEN_TOOLBAR_CLASS, TopBarReveal, build_header_bar,
    shortcuts_tooltip,
};
use super::plan::monitor_rect;
use super::reconnect::ReconnectOverlay;
use super::texture::DesktopTexture;
use super::view::{DesktopView, should_inhibit};
use crate::capture::{DeviceKind, PerKind};
use crate::profiles::ShortcutMode;
use crate::session::ReconnectStatus;

pub const DEFAULT_WIDTH: i32 = 1280;
pub const DEFAULT_HEIGHT: i32 = 800;

/// Shown briefly each time a window enters fullscreen.
const FULLSCREEN_HINT: &str =
    "Press Ctrl+Alt+Enter to leave full screen · Ctrl+Alt+Home to minimize";
const FULLSCREEN_HINT_SECONDS: u32 = 4;

/// A session window. Cloning is cheap (GObject references).
#[derive(Clone)]
pub struct MonitorWindow {
    pub window: adw::ApplicationWindow,
    pub view: DesktopView,
    pub overlay: adw::ToastOverlay,
    toolbar: adw::ToolbarView,
    bar: adw::HeaderBar,
    spinner: adw::Spinner,
    unavailable: gtk::Label,
    reconnect: ReconnectOverlay,
    shortcuts_button: gtk::ToggleButton,
    reveal: Rc<TopBarReveal>,
    capture: PerKind<Option<CaptureControls>>,
    /// Top centre in fullscreen while a device sends; see [`Self::set_capture_live`].
    pill: gtk::Box,
    pill_icons: PerKind<gtk::Image>,
    live: Cell<PerKind<bool>>,
    hint: Rc<RefCell<Option<adw::Toast>>>,
}

impl MonitorWindow {
    /// `multi_window` adds the "Fullscreen All Windows" entry to the menu, and `offer` the
    /// microphone and camera buttons.
    pub fn new(
        app: &adw::Application,
        title: &str,
        texture: Rc<DesktopTexture>,
        multi_window: bool,
        offer: PerKind<bool>,
    ) -> Self {
        let view = DesktopView::new(texture);
        let spinner = adw::Spinner::builder()
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .width_request(48)
            .height_request(48)
            .can_target(false)
            .build();
        let unavailable = gtk::Label::builder()
            .label("Monitor not applied by the server")
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .css_classes(["title-2", "dim-label"])
            .can_target(false)
            .visible(false)
            .build();
        let content = gtk::Overlay::new();
        content.set_child(Some(&view));
        content.add_overlay(&spinner);
        content.add_overlay(&unavailable);
        let reconnect = ReconnectOverlay::new();
        content.add_overlay(reconnect.widget());
        let dot = gtk::Box::builder()
            .css_classes(["remotini-capture-dot"])
            .valign(gtk::Align::Center)
            .build();
        let pill_icons = PerKind::new(pill_icon);
        let pill = gtk::Box::builder()
            .spacing(6)
            // Top centre: the top corners hold the remote windows' buttons.
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Start)
            .margin_top(6)
            .css_classes(["remotini-capture-pill"])
            .can_target(false)
            .visible(false)
            .build();
        pill.append(&dot);
        for (_, image) in pill_icons.iter() {
            pill.append(image);
        }
        content.add_overlay(&pill);
        let overlay = adw::ToastOverlay::new();
        overlay.set_child(Some(&content));

        let toolbar = adw::ToolbarView::new();
        let header = build_header_bar(title, multi_window, offer);
        toolbar.add_top_bar(&header.bar);
        toolbar.set_content(Some(&overlay));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .default_width(DEFAULT_WIDTH)
            .default_height(DEFAULT_HEIGHT)
            .title(title)
            .content(&toolbar)
            .build();
        // The extra buttons only make sense while the bar is a fullscreen overlay.
        for button in &header.fullscreen_buttons {
            window
                .bind_property("fullscreened", button, "visible")
                .sync_create()
                .build();
        }
        let popover_buttons: Vec<&gtk::MenuButton> = header
            .capture
            .iter()
            .filter_map(|(_, controls)| controls.as_ref())
            .map(CaptureControls::button)
            .chain([&header.menu_button])
            .collect();
        let reveal = TopBarReveal::install(&toolbar, &header.bar, &window, &popover_buttons);
        // Keys must keep going to the remote computer once a popover closes.
        for (_, controls) in header.capture.iter() {
            let Some(controls) = controls else {
                continue;
            };
            let view = view.downgrade();
            controls.popover().connect_closed(move |_| {
                if let Some(view) = view.upgrade() {
                    view.grab_focus();
                }
            });
        }
        Self {
            window,
            view,
            overlay,
            toolbar,
            bar: header.bar,
            spinner,
            unavailable,
            reconnect,
            shortcuts_button: header.shortcuts_button,
            reveal,
            capture: header.capture,
            pill,
            pill_icons,
            live: Cell::default(),
            hint: Rc::default(),
        }
    }

    /// The compositor has suspended the window: it is minimized, or otherwise not drawn.
    pub fn is_suspended(&self) -> bool {
        self.window
            .surface()
            .and_downcast::<gtk::gdk::Toplevel>()
            .is_some_and(|toplevel| {
                toplevel
                    .state()
                    .contains(gtk::gdk::ToplevelState::SUSPENDED)
            })
    }

    /// Matches the header bar to the fullscreen state and shows the hint on entering fullscreen.
    ///
    /// Fullscreen extends the content under the (hidden) bar, so revealing it later overlays the
    /// desktop instead of resizing it.
    pub fn apply_fullscreen_state(&self) {
        let fullscreen = self.window.is_fullscreen();
        self.reveal.reset();
        self.set_bar_overlay(fullscreen);
        self.view.refresh_shortcut_inhibit();
        self.update_pill();
        if let Some(previous) = self.hint.take() {
            previous.dismiss();
        }
        if fullscreen {
            let toast = adw::Toast::builder()
                .title(FULLSCREEN_HINT)
                .timeout(FULLSCREEN_HINT_SECONDS)
                .build();
            self.overlay.add_toast(toast.clone());
            *self.hint.borrow_mut() = Some(toast);
        }
    }

    /// Applies the session's shortcut mode to this window: the view's inhibit policy, the state of the
    /// `win.send-shortcuts` action (button and menu check) and the button's tooltip.
    pub fn apply_shortcut_mode(&self, mode: ShortcutMode) {
        self.view.set_shortcut_mode(mode);
        let fullscreen = self.window.is_fullscreen();
        if let Some(action) = self
            .window
            .lookup_action("send-shortcuts")
            .and_then(|action| action.downcast::<gio::SimpleAction>().ok())
        {
            action.set_state(&should_inhibit(mode, true, fullscreen).to_variant());
        }
        self.shortcuts_button
            .set_tooltip_text(Some(shortcuts_tooltip(mode, fullscreen)));
    }

    /// The header controls of `kind`, if the session offers it.
    pub fn capture_controls(&self, kind: DeviceKind) -> Option<&CaptureControls> {
        self.capture[kind].as_ref()
    }

    pub fn show_capture(&self, kind: DeviceKind, state: &CaptureState) {
        if let Some(controls) = self.capture_controls(kind) {
            controls.show(state);
        }
    }

    /// Which devices are sending now. In fullscreen, where the header is hidden, a small
    /// indicator at the top centre shows it.
    pub fn set_capture_live(&self, live: PerKind<bool>) {
        self.live.set(live);
        self.update_pill();
    }

    fn update_pill(&self) {
        let live = self.live.get();
        let mut any = false;
        for (kind, image) in self.pill_icons.iter() {
            image.set_visible(live[kind]);
            any |= live[kind];
        }
        self.pill.set_visible(self.window.is_fullscreen() && any);
    }

    /// Hides the header bar (for a window that opens fullscreen).
    pub fn hide_header_bar(&self) {
        self.reveal.reset();
        self.set_bar_overlay(true);
    }

    /// Fullscreen: bar hidden, content under it, and when revealed a narrow centred bar over the
    /// desktop (its look is `FULLSCREEN_BAR_CLASS`). Windowed: a normal full-width bar.
    fn set_bar_overlay(&self, overlay: bool) {
        self.toolbar.set_extend_content_to_top_edge(overlay);
        self.bar.set_halign(if overlay {
            gtk::Align::Center
        } else {
            gtk::Align::Fill
        });
        if overlay {
            self.bar.add_css_class(FULLSCREEN_BAR_CLASS);
            self.toolbar.add_css_class(FULLSCREEN_TOOLBAR_CLASS);
        } else {
            self.bar.remove_css_class(FULLSCREEN_BAR_CLASS);
            self.toolbar.remove_css_class(FULLSCREEN_TOOLBAR_CLASS);
        }
        self.toolbar.set_reveal_top_bars(!overlay);
    }

    /// Hands the keyboard shortcuts back to the compositor and hides the revealed bar.
    pub fn release_keyboard(&self) {
        self.view.restore_system_shortcuts();
        self.reveal.hide_now();
    }

    pub fn hide_spinner(&self) {
        self.spinner.set_visible(false);
    }

    /// Marks that the server gave this window no monitor rectangle.
    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable.set_visible(unavailable);
    }

    /// Dims the desktop and shows the reconnect card, or updates it when already shown.
    ///
    /// Keyboard focus moves off the desktop view to the scrim (the buttons stay reachable with Tab)
    /// and the system shortcuts are handed back. `with_actions` shows the buttons.
    pub fn show_reconnecting(&self, status: ReconnectStatus, reason: &str, with_actions: bool) {
        if self.reconnect.show(status, reason, with_actions) {
            self.view.restore_system_shortcuts();
        }
    }

    /// Removes the reconnect overlay. The caller gives the view focus again.
    pub fn hide_reconnecting(&self) {
        self.reconnect.hide();
    }

    /// The size, scale and (when fullscreen on a known monitor) monitor of this window for the layout.
    pub fn describe(&self) -> WindowDesc {
        let mut desc = self.describe_widget();
        if self.window.is_fullscreen()
            && let Some(monitor) = self.view.current_monitor()
        {
            let (rect, scale) = monitor_rect(&monitor);
            desc.scale = scale;
            desc.monitor = Some(rect);
        }
        desc
    }

    /// Like [`Self::describe`] but only from the widget, ignoring fullscreen monitor geometry.
    pub fn describe_widget(&self) -> WindowDesc {
        WindowDesc {
            logical_size: (self.view.width(), self.view.height()),
            scale: self.view.effective_scale(),
            monitor: None,
        }
    }
}

/// An icon of the fullscreen indicator, shown only while its device sends.
fn pill_icon(kind: DeviceKind) -> gtk::Image {
    gtk::Image::builder()
        .gicon(&icon(kind, true))
        .visible(false)
        .build()
}
