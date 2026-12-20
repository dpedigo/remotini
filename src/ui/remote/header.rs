//! The session window's header bar, and revealing it in fullscreen when the pointer rests on the
//! top edge above it.
//!
//! The bar is revealed with the toolbar view's content extended to the top edge, so it slides over the
//! desktop instead of resizing it and the remote layout is not recomputed. In fullscreen the bar is
//! only as wide as its contents and centred, and only the top edge above it reveals it: the top
//! corners and most of the edge stay free for the remote windows' buttons and tabs.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::gdk;
use gtk::{gio, glib};

use super::capture::CaptureControls;
use crate::capture::{KINDS, PerKind};
use crate::profiles::ShortcutMode;
use crate::session::KeyCombo;
use crate::ui::widgets::Timer;

/// Height of the trigger strip at the top of the window, in logical pixels.
const EDGE_HEIGHT: f64 = 2.0;
/// How long the pointer must rest on the edge before the bar appears.
const DWELL: Duration = Duration::from_millis(500);
/// Width of the fullscreen bar at least, so a short title still leaves a target on the edge.
const MIN_BAR_WIDTH: f64 = 360.0;
/// Style class of the bar while it is a fullscreen overlay.
pub const FULLSCREEN_BAR_CLASS: &str = "remotini-fullscreen-bar";
/// On the session's toolbar view while the bar hangs over the desktop in full screen.
pub const FULLSCREEN_TOOLBAR_CLASS: &str = "remotini-fullscreen";
/// How long the pointer must stay away from the bar before it is hidden again.
const HIDE_DELAY: Duration = Duration::from_millis(500);

/// The bar's extent along the top edge, in toolbar coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Span {
    left: f64,
    right: f64,
    height: f64,
}

impl Span {
    /// A bar of `width` and `height`, centred in a window `window_width` wide.
    fn centred(window_width: f64, width: f64, height: f64) -> Self {
        let width = width.min(window_width);
        let left = (window_width - width) / 2.0;
        Self {
            left,
            right: left + width,
            height,
        }
    }

    fn spans(&self, x: f64) -> bool {
        (self.left..=self.right).contains(&x)
    }

    /// Whether a pointer at (`x`, `y`) is in the trigger strip above the bar. A held button means
    /// a drag, which must never reveal the bar.
    fn in_edge_zone(&self, x: f64, y: f64, button_down: bool) -> bool {
        !button_down && self.spans(x) && (0.0..=EDGE_HEIGHT).contains(&y)
    }

    /// Whether a pointer at (`x`, `y`) is off the revealed bar: below it or beside it.
    fn off_bar(&self, x: f64, y: f64) -> bool {
        y >= self.height || !self.spans(x)
    }
}

/// What to do with the dwell timer after a pointer event.
#[derive(Debug, PartialEq, Eq)]
enum TimerAction {
    Start,
    Cancel,
    Keep,
}

/// The pointer entering the strip starts the dwell timer, leaving it cancels the timer.
fn dwell_action(in_zone: bool, pending: bool, revealed: bool) -> TimerAction {
    match (in_zone, pending) {
        (true, false) if !revealed => TimerAction::Start,
        (false, true) => TimerAction::Cancel,
        _ => TimerAction::Keep,
    }
}

/// The pointer leaving the bar starts the hide timer, coming back cancels it.
fn hide_action(revealed: bool, off: bool, pending: bool) -> TimerAction {
    match (revealed, off, pending) {
        (true, true, false) => TimerAction::Start,
        (_, false, true) | (false, _, true) => TimerAction::Cancel,
        _ => TimerAction::Keep,
    }
}

/// Reveal/hide state of one window's top bar. Holds only weak widget references, so it never keeps
/// a window alive.
pub struct TopBarReveal {
    toolbar: glib::WeakRef<adw::ToolbarView>,
    bar: glib::WeakRef<adw::HeaderBar>,
    window: glib::WeakRef<adw::ApplicationWindow>,
    /// Buttons whose popover steals the pointer from the bar while open.
    menu_buttons: Vec<glib::WeakRef<gtk::MenuButton>>,
    revealed: Cell<bool>,
    /// Last pointer position in toolbar coordinates; infinite when the pointer is outside the
    /// window.
    pointer: Cell<(f64, f64)>,
    dwell: Timer,
    hide: Timer,
}

impl TopBarReveal {
    pub fn install(
        toolbar: &adw::ToolbarView,
        bar: &adw::HeaderBar,
        window: &adw::ApplicationWindow,
        menu_buttons: &[&gtk::MenuButton],
    ) -> Rc<Self> {
        let reveal = Rc::new(Self {
            toolbar: toolbar.downgrade(),
            bar: bar.downgrade(),
            window: window.downgrade(),
            menu_buttons: menu_buttons.iter().map(|b| b.downgrade()).collect(),
            revealed: Cell::new(false),
            pointer: Cell::new((f64::INFINITY, f64::INFINITY)),
            dwell: Timer::default(),
            hide: Timer::default(),
        });

        // Capture phase: sees the motion even over the desktop view, and never claims the event.
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = Rc::clone(&reveal);
        motion.connect_motion(move |controller, x, y| {
            let buttons = gdk::ModifierType::BUTTON1_MASK
                | gdk::ModifierType::BUTTON2_MASK
                | gdk::ModifierType::BUTTON3_MASK;
            let button_down = controller.current_event_state().intersects(buttons);
            this.on_motion(x, y, button_down);
        });
        let this = Rc::clone(&reveal);
        motion.connect_leave(move |_| this.on_motion(f64::INFINITY, f64::INFINITY, false));
        toolbar.add_controller(motion);

        let this = Rc::clone(&reveal);
        window.connect_destroy(move |_| this.reset());
        reveal
    }

    /// Cancels pending timers and forgets the revealed state (the caller sets the bar's visibility).
    pub fn reset(&self) {
        self.cancel_dwell();
        self.cancel_hide();
        self.revealed.set(false);
    }

    /// Hides a revealed bar right away.
    pub fn hide_now(&self) {
        self.reset();
        self.set_revealed(false);
    }

    fn fullscreen(&self) -> bool {
        self.window.upgrade().is_some_and(|w| w.is_fullscreen())
    }

    /// Where the bar is, or would be once revealed. Measured rather than read from the bar's
    /// allocation, which is stale while the bar is hidden.
    fn span(&self) -> Span {
        let (Some(toolbar), Some(bar)) = (self.toolbar.upgrade(), self.bar.upgrade()) else {
            return Span::centred(0.0, 0.0, 0.0);
        };
        let (_, natural, _, _) = bar.measure(gtk::Orientation::Horizontal, -1);
        Span::centred(
            f64::from(toolbar.width()),
            f64::from(natural).max(MIN_BAR_WIDTH),
            f64::from(toolbar.top_bar_height()),
        )
    }

    fn set_revealed(&self, revealed: bool) {
        self.revealed.set(revealed);
        if let Some(toolbar) = self.toolbar.upgrade() {
            toolbar.set_reveal_top_bars(revealed);
        }
    }

    fn on_motion(self: &Rc<Self>, x: f64, y: f64, button_down: bool) {
        self.pointer.set((x, y));
        if !self.fullscreen() {
            return;
        }
        let span = self.span();
        let revealed = self.revealed.get();
        let pending = self.dwell.is_pending();
        match dwell_action(span.in_edge_zone(x, y, button_down), pending, revealed) {
            TimerAction::Start => self.start_dwell(),
            TimerAction::Cancel => self.cancel_dwell(),
            TimerAction::Keep => {}
        }
        let pending = self.hide.is_pending();
        match hide_action(revealed, span.off_bar(x, y), pending) {
            TimerAction::Start => self.start_hide(),
            TimerAction::Cancel => self.cancel_hide(),
            TimerAction::Keep => {}
        }
    }

    fn start_dwell(self: &Rc<Self>) {
        let this = Rc::clone(self);
        self.dwell.start_once(DWELL, move || {
            if this.fullscreen() {
                this.set_revealed(true);
            }
        });
    }

    fn start_hide(self: &Rc<Self>) {
        let this = Rc::clone(self);
        self.hide.start_once(HIDE_DELAY, move || {
            let menu_open = this
                .menu_buttons
                .iter()
                .any(|b| b.upgrade().is_some_and(|b| b.is_active()));
            if menu_open {
                // A popover steals the pointer from the bar; wait until it closes.
                this.start_hide();
            } else {
                let (x, y) = this.pointer.get();
                if this.span().off_bar(x, y) {
                    this.set_revealed(false);
                }
            }
        });
    }

    fn cancel_dwell(&self) {
        self.dwell.cancel();
    }

    fn cancel_hide(&self) {
        self.hide.cancel();
    }
}

/// Describes where shortcuts go right now and what clicking the button does.
pub fn shortcuts_tooltip(mode: ShortcutMode, fullscreen: bool) -> &'static str {
    match (mode, fullscreen) {
        (ShortcutMode::Remote, _) => {
            "System shortcuts go to the remote computer. Click to keep them on this computer."
        }
        (ShortcutMode::Local, _) => {
            "System shortcuts stay on this computer. Click to send them to the remote computer."
        }
        (ShortcutMode::Fullscreen, true) => {
            "System shortcuts go to the remote computer in full screen. Click to keep them on this computer."
        }
        (ShortcutMode::Fullscreen, false) => {
            "System shortcuts go to the remote computer only in full screen. Click to send them now."
        }
    }
}

pub struct Header {
    pub bar: adw::HeaderBar,
    pub menu_button: gtk::MenuButton,
    /// Present for each device kind the session offers.
    pub capture: PerKind<Option<CaptureControls>>,
    /// Sends system shortcuts to the remote computer while active; always visible.
    pub shortcuts_button: gtk::ToggleButton,
    /// Leave-fullscreen and minimize buttons, shown only in fullscreen.
    pub fullscreen_buttons: [gtk::Button; 2],
}

/// The "Send Keys" menu: each combination, the `win.send-keys` target that sends it, and its label.
pub const SEND_KEYS: [(KeyCombo, &str, &str); 5] = [
    (KeyCombo::CtrlAltDel, "ctrl-alt-del", "Ctrl+Alt+Del"),
    (KeyCombo::Windows, "windows", "Windows Key"),
    (KeyCombo::AltTab, "alt-tab", "Alt+Tab"),
    (KeyCombo::CtrlShiftEsc, "ctrl-shift-esc", "Ctrl+Shift+Esc"),
    (KeyCombo::PrintScreen, "print-screen", "Print Screen"),
];

pub fn build_header_bar(title: &str, multi_window: bool, offer: PerKind<bool>) -> Header {
    let menu = gio::Menu::new();
    menu.append(Some("Fullscreen"), Some("win.fullscreen"));
    if multi_window {
        menu.append(Some("Fullscreen All Windows"), Some("win.fullscreen-all"));
    }
    menu.append(Some("Minimize All"), Some("win.minimize-all"));
    menu.append(Some("Send System Shortcuts"), Some("win.send-shortcuts"));
    let send_keys = gio::Menu::new();
    for (_, id, label) in SEND_KEYS {
        send_keys.append(Some(label), Some(&format!("win.send-keys::{id}")));
    }
    menu.append_submenu(Some("Send Keys"), &send_keys);
    menu.append(Some("Disconnect"), Some("win.disconnect"));
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .primary(true)
        .build();

    let shortcuts_button = gtk::ToggleButton::builder()
        .icon_name("input-keyboard-symbolic")
        .action_name("win.send-shortcuts")
        .build();

    let leave = fullscreen_button(
        "view-restore-symbolic",
        "Leave Full Screen",
        "win.toggle-all-fullscreen",
    );
    let minimize = fullscreen_button(
        "window-minimize-symbolic",
        "Minimize All",
        "win.minimize-all",
    );

    let bar = adw::HeaderBar::new();
    bar.set_title_widget(Some(&adw::WindowTitle::new(title, "")));
    bar.pack_end(&menu_button);
    pack_button(&bar, Side::End, &shortcuts_button);
    // Packed from the right: the microphone ends up left of the camera.
    let capture = PerKind::new(|kind| offer[kind].then(|| CaptureControls::new(kind)));
    for kind in KINDS.into_iter().rev() {
        if let Some(controls) = &capture[kind] {
            pack_button(&bar, Side::End, controls.button());
        }
    }
    pack_button(&bar, Side::Start, &leave);
    pack_button(&bar, Side::Start, &minimize);
    Header {
        bar,
        menu_button,
        capture,
        shortcuts_button,
        fullscreen_buttons: [leave, minimize],
    }
}

/// A button shown only while the window is fullscreen: `MonitorWindow` binds its visibility.
fn fullscreen_button(icon: &str, tooltip: &str, action: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .action_name(action)
        .build()
}

#[derive(Clone, Copy)]
enum Side {
    Start,
    End,
}

/// Packs `button` into the bar so that clicking it doesn't take keyboard focus: focus would leave
/// the desktop view, and keys would stop reaching the remote computer. Every button in the bar
/// goes through here, except the menu button, whose menu takes focus while it is open. The device
/// buttons' popovers take focus too; the window hands it back when they close.
fn pack_button(bar: &adw::HeaderBar, side: Side, button: &impl IsA<gtk::Widget>) {
    button.set_focus_on_click(false);
    match side {
        Side::Start => bar.pack_start(button),
        Side::End => bar.pack_end(button),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_is_centred_and_fits_the_window() {
        let span = Span::centred(1000.0, 400.0, 47.0);
        assert_eq!((span.left, span.right), (300.0, 700.0));
        let narrow = Span::centred(300.0, 400.0, 47.0);
        assert_eq!((narrow.left, narrow.right), (0.0, 300.0));
    }

    #[test]
    fn only_the_top_strip_above_the_bar_triggers() {
        let span = Span::centred(1000.0, 400.0, 47.0);
        assert!(span.in_edge_zone(500.0, 0.0, false));
        assert!(span.in_edge_zone(300.0, 2.0, false));
        assert!(!span.in_edge_zone(500.0, 2.5, false));
        assert!(!span.in_edge_zone(500.0, -1.0, false));
        assert!(!span.in_edge_zone(500.0, f64::INFINITY, false));
        // The corners stay free for the remote windows' buttons.
        assert!(!span.in_edge_zone(299.0, 0.0, false));
        assert!(!span.in_edge_zone(990.0, 0.0, false));
    }

    #[test]
    fn dragging_never_triggers() {
        let span = Span::centred(1000.0, 400.0, 47.0);
        assert!(!span.in_edge_zone(500.0, 0.0, true));
    }

    #[test]
    fn dwell_starts_once_and_cancels_on_leaving() {
        assert_eq!(dwell_action(true, false, false), TimerAction::Start);
        assert_eq!(dwell_action(true, true, false), TimerAction::Keep);
        assert_eq!(dwell_action(false, true, false), TimerAction::Cancel);
        assert_eq!(dwell_action(false, false, false), TimerAction::Keep);
        // Already revealed: nothing to wait for.
        assert_eq!(dwell_action(true, false, true), TimerAction::Keep);
    }

    #[test]
    fn hide_follows_the_pointer_leaving_the_bar() {
        let span = Span::centred(1000.0, 400.0, 47.0);
        assert!(span.off_bar(500.0, 60.0));
        assert!(span.off_bar(100.0, 10.0));
        assert!(!span.off_bar(500.0, 10.0));
        assert_eq!(hide_action(true, true, false), TimerAction::Start);
        assert_eq!(hide_action(true, true, true), TimerAction::Keep);
        assert_eq!(hide_action(true, false, true), TimerAction::Cancel);
        assert_eq!(hide_action(true, false, false), TimerAction::Keep);
        assert_eq!(hide_action(false, true, false), TimerAction::Keep);
    }

    #[test]
    fn tooltips_differ_per_state() {
        let tips = [
            shortcuts_tooltip(ShortcutMode::Remote, false),
            shortcuts_tooltip(ShortcutMode::Local, false),
            shortcuts_tooltip(ShortcutMode::Fullscreen, true),
            shortcuts_tooltip(ShortcutMode::Fullscreen, false),
        ];
        for (i, a) in tips.iter().enumerate() {
            assert!(tips[i + 1..].iter().all(|b| a != b));
        }
    }
}
