//! Drives one session: its event loop, shared frame texture and the list of monitor windows.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use super::capture::{CaptureState, Prompt};
use super::dialogs::{self, CertificateDialog, EntraSignInDialog};
use super::geometry;
use super::header::SEND_KEYS;
use super::plan::SessionPlan;
use super::texture::DesktopTexture;
use super::view::{self, Slot};
use super::window::MonitorWindow;
use crate::capture::{DeviceChoice, DeviceKind, KINDS, PerKind};
use crate::profiles::ShortcutMode;
use crate::session::{
    self, Authentication, CertificateDecision, CertificateInfo, ConnectParams, MonitorSpec,
    Password, Rect, SessionCommand, SessionEvent, SessionHandle,
};
use crate::ui::widgets::Timer;

const RECONNECTED_TOAST_SECONDS: u32 = 3;
/// How long to wait for the session to end after asking it to disconnect.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// A pending frame not taken for this long means no window is being drawn (see `watch_for_stall`).
const HIDDEN_AFTER: Duration = Duration::from_secs(1);

/// How a session's windows closed, for whoever opened them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    /// Ended, disconnected or failed; a failure was already shown.
    Done,
    /// The server rejected the password. Nothing was shown: the caller asks for it again.
    CredentialsRejected,
}

/// Opens the session windows and starts connecting. `on_connected` runs when the first connection
/// is established (with NLA, the server has accepted the credentials by then),
/// `on_sign_in_kept`, if given, with each refresh token of a kept Entra sign-in
/// ([`SessionEvent::EntraSignInKept`]), and `on_closed` once the windows are gone.
///
/// `shortcuts` is the initial [`ShortcutMode`]; the header bar toggle can change it during the session.
///
/// Fails, without creating a window, if the session thread cannot be started.
pub fn open(
    app: &adw::Application,
    params: ConnectParams,
    plan: &SessionPlan,
    shortcuts: ShortcutMode,
    on_connected: impl FnOnce() + 'static,
    on_sign_in_kept: Option<Box<dyn Fn(Password)>>,
    on_closed: impl Fn(Closed) + 'static,
) -> std::io::Result<()> {
    let host = params.host.clone();
    let initial_monitors = params.monitors.clone();
    let login_screen = params.authentication == Authentication::LoginScreen;
    let capture = PerKind::new(|kind| {
        let device = match kind {
            DeviceKind::Microphone => &params.microphone,
            DeviceKind::Camera => &params.camera,
        };
        RefCell::new(device.clone().map(|device| CaptureState::new(kind, device)))
    });
    let offer = PerKind::new(|kind| capture[kind].borrow().is_some());
    let (handle, events) = session::start(params)?;
    let texture = Rc::new(DesktopTexture::default());
    let multi = plan.is_multi_window();

    let windows: Vec<MonitorWindow> = plan
        .windows
        .iter()
        .enumerate()
        .map(|(index, monitor)| {
            let title = if multi {
                format!("{host} — Monitor {}", index + 1)
            } else {
                host.clone()
            };
            let window = MonitorWindow::new(app, &title, Rc::clone(&texture), multi, offer);
            if plan.fullscreen
                && let Some(monitor) = monitor
            {
                window.hide_header_bar();
                window.window.fullscreen_on_monitor(monitor);
            }
            window
        })
        .collect();

    let connecting_toast = adw::Toast::builder()
        .title(format!("Connecting to {host}…"))
        .timeout(0)
        .build();
    if let Some(first) = windows.first() {
        first.overlay.add_toast(connecting_toast.clone());
    }

    let tick_armed = windows.iter().map(|_| Cell::new(false)).collect();
    let controller = Rc::new(Controller {
        windows,
        monitors: plan.windows.clone(),
        texture,
        handle,
        multi,
        shortcut_mode: Cell::new(shortcuts),
        capture,
        login_screen,
        phase: Cell::new(Phase::Connecting),
        last_resize: Cell::new(None),
        last_specs: RefCell::new(initial_monitors),
        connecting_toast: RefCell::new(Some(connecting_toast)),
        certificate_dialog: RefCell::new(None),
        entra_dialog: RefCell::new(None),
        disconnecting: Cell::new(false),
        finished: Cell::new(false),
        on_connected: RefCell::new(Some(Box::new(on_connected))),
        on_sign_in_kept,
        on_closed: Box::new(on_closed),
        credentials_rejected: Cell::new(false),
        frame_pending: Cell::new(false),
        stall_check: Timer::default(),
        reported_hidden: Cell::new(false),
        tick_armed,
        all_suspended: Cell::new(false),
        network_handler: RefCell::new(None),
    });
    controller.install_handlers();
    controller.watch_network();
    controller.sync_shortcuts();
    controller.sync_capture();
    // Window 0 last, so the primary window ends up on top and focused.
    for window in controller.windows.iter().rev() {
        window.window.present();
    }
    glib::spawn_future_local(Rc::clone(&controller).run_events(events));
    Ok(())
}

/// Where the session is in its life; decides what the layout and the overlay do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The first connection is being set up.
    Connecting,
    Connected,
    /// The connection dropped and the engine is trying again. Layout requests are still sent (the
    /// engine keeps the latest one for the next connect); input is not.
    Reconnecting,
}

struct Controller {
    windows: Vec<MonitorWindow>,
    /// Per window, the local monitor it goes fullscreen on ([`SessionPlan::windows`]).
    monitors: Vec<Option<gdk::Monitor>>,
    texture: Rc<DesktopTexture>,
    handle: SessionHandle,
    /// More than one window: the layout is sent as monitors instead of a plain resize.
    multi: bool,
    /// Where system shortcuts go for the whole session; starts as the connect form's choice and is
    /// replaced by Remote or Local when the user clicks the header bar toggle.
    shortcut_mode: Cell<ShortcutMode>,
    /// The microphone and camera, when the session offers them. Shared by every window's header
    /// buttons; never saved to the connection.
    capture: PerKind<RefCell<Option<CaptureState>>>,
    phase: Cell<Phase>,
    /// The session started at the remote login screen, so a reconnect lands there again.
    login_screen: bool,
    /// The last (width, height, scale percent) sent as a resize (single window).
    last_resize: Cell<Option<(u32, u32, u32)>>,
    /// The last monitor list requested (multi window).
    last_specs: RefCell<Option<Vec<MonitorSpec>>>,
    connecting_toast: RefCell<Option<adw::Toast>>,
    certificate_dialog: RefCell<Option<CertificateDialog>>,
    entra_dialog: RefCell<Option<EntraSignInDialog>>,
    disconnecting: Cell<bool>,
    finished: Cell<bool>,
    /// Taken at the first `Connected`.
    on_connected: RefCell<Option<Box<dyn FnOnce()>>>,
    on_sign_in_kept: Option<Box<dyn Fn(Password)>>,
    on_closed: Box<dyn Fn(Closed)>,
    /// Set when the server rejected the password; passed to `on_closed`.
    credentials_rejected: Cell<bool>,
    /// `FrameReady` arrived and the frame has not been taken yet.
    frame_pending: Cell<bool>,
    /// The stall check for the pending frame; see `watch_for_stall`.
    stall_check: Timer,
    /// The engine was told no window shows the desktop (`SetVisible(false)`).
    reported_hidden: Cell<bool>,
    /// Per window: a tick callback is registered and has not run yet.
    tick_armed: Vec<Cell<bool>>,
    /// Every window was suspended at once; see `follow_suspended`.
    all_suspended: Cell<bool>,
    /// The `network-changed` handler on the default network monitor, removed in `finish`.
    network_handler: RefCell<Option<glib::SignalHandlerId>>,
}

impl Controller {
    /// Wires actions, close requests and geometry/fullscreen notifications of every window.
    fn install_handlers(self: &Rc<Self>) {
        for (index, window) in self.windows.iter().enumerate() {
            self.install_actions(&window.window);
            window.window.connect_close_request(glib::clone!(
                #[weak(rename_to = controller)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_| {
                    if controller.finished.get() {
                        return glib::Propagation::Proceed;
                    }
                    controller.request_disconnect();
                    glib::Propagation::Stop
                }
            ));
            window.window.connect_fullscreened_notify(glib::clone!(
                #[weak(rename_to = controller)]
                self,
                move |_| {
                    controller.windows[index].apply_fullscreen_state();
                    controller.sync_shortcuts();
                    controller.update_layout();
                }
            ));
            for kind in KINDS {
                if let Some(controls) = window.capture_controls(kind) {
                    controls.connect_changed(glib::clone!(
                        #[weak(rename_to = controller)]
                        self,
                        move |on, device| controller.set_capture(kind, on, device)
                    ));
                }
            }
            window.view.connect_geometry_changed(glib::clone!(
                #[weak(rename_to = controller)]
                self,
                move || controller.update_layout()
            ));
            window.window.connect_realize(glib::clone!(
                #[weak(rename_to = controller)]
                self,
                move |window| {
                    let Some(toplevel) = window.surface().and_downcast::<gdk::Toplevel>() else {
                        return;
                    };
                    toplevel.connect_state_notify(glib::clone!(
                        #[weak]
                        controller,
                        move |_| controller.follow_suspended(index)
                    ));
                }
            ));
        }
    }

    /// Tells the session about the local network: its state now, then every change.
    fn watch_network(self: &Rc<Self>) {
        let monitor = gio::NetworkMonitor::default();
        self.handle.send(SessionCommand::NetworkChanged {
            available: monitor.is_network_available(),
        });
        let handle = self.handle.clone();
        let id = monitor.connect_network_changed(move |_, available| {
            tracing::debug!(available, "the network changed");
            handle.send(SessionCommand::NetworkChanged { available });
        });
        *self.network_handler.borrow_mut() = Some(id);
    }

    /// Restores the session's windows together. Once every window was suspended (minimized
    /// together, or the desktop shown), the first one brought back brings back the others, and then
    /// keeps the focus. The compositor only restores the one the user picked.
    fn follow_suspended(&self, index: usize) {
        if !self.multi {
            return;
        }
        let suspended: Vec<bool> = self
            .windows
            .iter()
            .map(MonitorWindow::is_suspended)
            .collect();
        if suspended.iter().all(|&s| s) {
            self.all_suspended.set(true);
            return;
        }
        if suspended[index] || !self.all_suspended.replace(false) {
            return;
        }
        tracing::debug!(window = index, "restoring the other session windows");
        for (_, window) in suspended.iter().zip(&self.windows).filter(|&(&s, _)| s) {
            window.window.present();
        }
        self.windows[index].window.present();
    }

    fn install_actions(self: &Rc<Self>, window: &adw::ApplicationWindow) {
        let add = |name: &str, handler: fn(&Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(glib::clone!(
                #[weak(rename_to = controller)]
                self,
                move |_, _| handler(&controller)
            ));
            window.add_action(&action);
        };
        add("toggle-all-fullscreen", |c| c.toggle_all_fullscreen());
        add("fullscreen-all", |c| c.fullscreen_all());
        add("minimize-all", |c| c.minimize_all());

        add("disconnect", Self::request_disconnect);
        add("retry-now", |c| c.handle.send(SessionCommand::RetryNow));

        // The "Send Keys" menu and the Ctrl+Alt+End chord; the target names the combination.
        let action = gio::SimpleAction::new("send-keys", Some(glib::VariantTy::STRING));
        action.connect_activate(glib::clone!(
            #[weak(rename_to = controller)]
            self,
            move |_, target| {
                let id = target.and_then(glib::Variant::str);
                match SEND_KEYS.iter().find(|&&(_, known, _)| Some(known) == id) {
                    Some(&(combo, _, _)) => controller.handle.send(SessionCommand::SendKeys(combo)),
                    None => tracing::warn!(?id, "unknown key combination"),
                }
            }
        ));
        window.add_action(&action);

        // Toggles only this window.
        let action = gio::SimpleAction::new("fullscreen", None);
        let weak_window = window.downgrade();
        action.connect_activate(move |_, _| {
            if let Some(window) = weak_window.upgrade() {
                window.set_fullscreened(!window.is_fullscreen());
            }
        });
        window.add_action(&action);

        // The initial state is set by `sync_shortcuts`. Every window's copy is updated together.
        let action = gio::SimpleAction::new_stateful("send-shortcuts", None, &false.to_variant());
        action.connect_change_state(glib::clone!(
            #[weak(rename_to = controller)]
            self,
            move |_, state| {
                let remote = state.and_then(|state| state.get::<bool>()).unwrap_or(false);
                // An explicit click always wins over the configured mode: on means Remote ("now",
                // in or out of full screen), off means Local.
                controller.shortcut_mode.set(if remote {
                    ShortcutMode::Remote
                } else {
                    ShortcutMode::Local
                });
                controller.sync_shortcuts();
            }
        ));
        window.add_action(&action);
    }

    /// Applies the session's shortcut mode to every window (policy, button state and tooltip).
    fn sync_shortcuts(&self) {
        let mode = self.shortcut_mode.get();
        for window in &self.windows {
            window.apply_shortcut_mode(mode);
        }
    }

    /// The user turned a device on or off, or chose another one, in some window's header.
    fn set_capture(self: &Rc<Self>, kind: DeviceKind, on: bool, device: DeviceChoice) {
        {
            let mut state = self.capture[kind].borrow_mut();
            let Some(state) = state.as_mut() else {
                return;
            };
            if state.on == on && state.device == device {
                return;
            }
            state.on = on;
            state.device = device.clone();
            // Turned off while a remote app uses it: that answers the request, so it isn't
            // prompted for until the app lets go and asks again.
            if state.asks() && matches!(state.prompt, Prompt::Idle) {
                state.prompt = Prompt::Answered;
            }
        }
        self.handle
            .send(SessionCommand::SetCapture { kind, on, device });
        self.sync_capture();
    }

    /// Shows the microphone and camera state on every window (header buttons and the fullscreen
    /// indicator) and brings the "a remote app wants your ..." notifications in line with it.
    fn sync_capture(self: &Rc<Self>) {
        let mut live = PerKind::<bool>::default();
        for kind in KINDS {
            {
                let state = self.capture[kind].borrow();
                let Some(state) = state.as_ref() else {
                    continue;
                };
                live[kind] = state.is_live();
                for window in &self.windows {
                    window.show_capture(kind, state);
                }
            }
            self.reconcile_prompt(kind);
        }
        for window in &self.windows {
            window.set_capture_live(live);
        }
    }

    /// Offers to turn a device on when a remote app asks for it while it is off. The toast stays
    /// until the user answers or closes it, or until the request ends.
    fn reconcile_prompt(self: &Rc<Self>, kind: DeviceKind) {
        let stale = {
            let mut state = self.capture[kind].borrow_mut();
            let Some(state) = state.as_mut() else {
                return;
            };
            match (state.asks(), &state.prompt) {
                (true, Prompt::Idle) => None,
                (false, Prompt::Shown(_) | Prompt::Answered) => {
                    match std::mem::take(&mut state.prompt) {
                        Prompt::Shown(toast) => Some(toast),
                        _ => return,
                    }
                }
                _ => return,
            }
        };
        if let Some(toast) = stale {
            // Outside the borrow: dismissing runs the toast's `dismissed` handler. The prompt is
            // already `Idle`, so the handler changes nothing.
            toast.dismiss();
            return;
        }
        let Some(primary) = self.primary() else {
            return;
        };
        let toast = adw::Toast::builder()
            .title(format!("A remote app wants your {}", kind.noun()))
            .button_label("Turn On")
            .timeout(0)
            .priority(adw::ToastPriority::High)
            .build();
        let weak = Rc::downgrade(self);
        toast.connect_button_clicked(move |_| {
            let Some(controller) = weak.upgrade() else {
                return;
            };
            let device = controller.capture[kind]
                .borrow()
                .as_ref()
                .map(|state| state.device.clone());
            if let Some(device) = device {
                controller.set_capture(kind, true, device);
            }
            // Keys go back to the remote computer.
            if let Some(primary) = controller.primary() {
                primary.view.grab_focus();
            }
        });
        let weak = Rc::downgrade(self);
        toast.connect_dismissed(move |toast| {
            let Some(controller) = weak.upgrade() else {
                return;
            };
            if let Some(state) = controller.capture[kind].borrow_mut().as_mut()
                && matches!(&state.prompt, Prompt::Shown(shown) if shown == toast)
            {
                state.prompt = Prompt::Answered;
            }
        });
        if let Some(state) = self.capture[kind].borrow_mut().as_mut() {
            state.prompt = Prompt::Shown(toast.clone());
        }
        primary.overlay.add_toast(toast);
    }

    /// Puts every window fullscreen, each on its own monitor in order, or restores them all.
    fn toggle_all_fullscreen(&self) {
        if self.windows.iter().all(|w| w.window.is_fullscreen()) {
            for window in &self.windows {
                window.window.unfullscreen();
            }
        } else {
            self.fullscreen_all();
        }
    }

    /// Releases the system shortcuts and minimizes every session window; fullscreen is kept.
    fn minimize_all(&self) {
        for window in &self.windows {
            window.release_keyboard();
            window.window.minimize();
        }
    }

    /// Puts every window fullscreen: several windows each on their own monitor (wherever the
    /// compositor puts it if that monitor is gone), a single window on the monitor it is on.
    fn fullscreen_all(&self) {
        for (window, monitor) in self.windows.iter().zip(&self.monitors) {
            match monitor.as_ref().filter(|m| self.multi && m.is_valid()) {
                Some(monitor) => window.window.fullscreen_on_monitor(monitor),
                None => window.window.fullscreen(),
            }
        }
    }

    /// Tells the server about the current window layout, only when it changed.
    fn update_layout(&self) {
        if self.phase.get() == Phase::Connecting {
            return;
        }
        if self.multi {
            self.update_monitors();
        } else {
            self.update_resize();
        }
    }

    /// Single window: the whole desktop follows the view size.
    fn update_resize(&self) {
        let Some(window) = self.windows.first() else {
            return;
        };
        let desc = window.describe_widget();
        let (width, height) = desc.logical_size;
        if width <= 0 || height <= 0 {
            return;
        }
        let report = (
            geometry::to_physical(width, desc.scale),
            geometry::to_physical(height, desc.scale),
            geometry::scale_percent(desc.scale),
        );
        if self.last_resize.replace(Some(report)) == Some(report) {
            return;
        }
        let (width, height, scale_factor) = report;
        self.handle.send(SessionCommand::Resize {
            width,
            height,
            scale_factor,
        });
    }

    /// Several windows: one monitor per window.
    fn update_monitors(&self) {
        let descs: Vec<_> = self.windows.iter().map(MonitorWindow::describe).collect();
        let Some(specs) = geometry::compute_specs(&descs) else {
            return;
        };
        if self.last_specs.borrow().as_ref() == Some(&specs) {
            return;
        }
        tracing::debug!(?specs, "requesting monitor layout");
        *self.last_specs.borrow_mut() = Some(specs.clone());
        self.handle.send(SessionCommand::SetMonitors(specs));
    }

    /// Asks the session to end; finishes when it does, or after a timeout.
    fn request_disconnect(self: &Rc<Self>) {
        self.handle.send(SessionCommand::Disconnect);
        if self.disconnecting.replace(true) {
            return;
        }
        glib::timeout_add_local_once(
            DISCONNECT_TIMEOUT,
            glib::clone!(
                #[weak(rename_to = controller)]
                self,
                move || {
                    tracing::warn!("session did not end in time; closing the windows");
                    controller.finish();
                }
            ),
        );
    }

    async fn run_events(self: Rc<Self>, events: async_channel::Receiver<SessionEvent>) {
        while let Ok(event) = events.recv().await {
            match event {
                SessionEvent::Ended {
                    reason,
                    error,
                    credentials_rejected,
                } => {
                    self.credentials_rejected.set(credentials_rejected);
                    return self.on_ended(&reason, error).await;
                }
                other => self.on_event(other),
            }
        }
        // The session thread always sends Ended last, so a bare close means it died.
        tracing::error!("session event channel closed without an Ended event");
        self.on_ended("The session ended unexpectedly", true).await;
    }

    /// Takes the new frame at the next frame clock tick instead of now, so the texture is rebuilt at
    /// most once per displayed frame however often the server sends updates (it can send hundreds of
    /// small ones a second). Damage keeps accumulating in the shared frame until then.
    ///
    /// Every window gets a one-shot tick callback (at most one each at a time) and the first to tick
    /// takes the frame. A window the compositor is not drawing (minimized, or the screen is locked)
    /// does not tick, so frames are only taken while someone can see them; damage piles up in the
    /// shared frame meanwhile (bounded there) and the first tick afterwards shows the latest pixels.
    fn schedule_frame(self: &Rc<Self>) {
        if !self.frame_pending.replace(true) {
            self.watch_for_stall();
        }
        for (index, window) in self.windows.iter().enumerate() {
            if self.tick_armed[index].replace(true) {
                continue;
            }
            let controller = Rc::downgrade(self);
            window.window.add_tick_callback(move |_, _| {
                if let Some(controller) = controller.upgrade() {
                    controller.tick_armed[index].set(false);
                    controller.present_frame();
                }
                glib::ControlFlow::Break
            });
        }
    }

    /// If the frame now pending is still not taken after [`HIDDEN_AFTER`], no window is being drawn
    /// (all minimized, on another virtual desktop, or the screen is locked): the compositor stops
    /// ticking windows it does not draw. The engine is then told to stop the server's graphics. The
    /// tick callbacks stay armed, so the first tick once a window is drawn again presents the frame
    /// and resumes them (see [`Self::present_frame`]).
    fn watch_for_stall(self: &Rc<Self>) {
        let controller = Rc::downgrade(self);
        self.stall_check.start_once(HIDDEN_AFTER, move || {
            let Some(controller) = controller.upgrade() else {
                return;
            };
            // Cancelled when the frame is taken, so the frame is still pending.
            if !controller.reported_hidden.replace(true) {
                tracing::debug!(
                    "no window has drawn a frame in a while; reporting the desktop hidden"
                );
                controller.handle.send(SessionCommand::SetVisible(false));
            }
        });
    }

    /// Updates the texture from the shared frame, if a frame is pending, and redraws the views.
    /// Called from a frame tick, so a window is being drawn: graphics resume if they were stopped.
    fn present_frame(&self) {
        if self.reported_hidden.replace(false) {
            self.handle.send(SessionCommand::SetVisible(true));
        }
        if !self.frame_pending.replace(false) {
            return;
        }
        self.stall_check.cancel();
        if self.texture.update_from(&self.handle.frame) {
            for window in &self.windows {
                window.view.queue_draw();
            }
        }
        if self.texture.has_frame() {
            for window in &self.windows {
                window.hide_spinner();
            }
        }
    }

    /// Handles every event except `Ended`, which ends [`Self::run_events`].
    fn on_event(self: &Rc<Self>, event: SessionEvent) {
        match event {
            SessionEvent::EntraSignInKept { refresh_token } => {
                if let Some(on_sign_in_kept) = &self.on_sign_in_kept {
                    on_sign_in_kept(refresh_token);
                }
            }
            SessionEvent::FoldersNotShared { names } => {
                if let Some(primary) = self.primary() {
                    let title = match names.as_slice() {
                        [name] => format!("Not sharing “{name}”: the folder isn't available"),
                        _ => format!(
                            "Not sharing {}: the folders aren't available",
                            names.join(", ")
                        ),
                    };
                    primary
                        .overlay
                        .add_toast(adw::Toast::builder().title(title).use_markup(false).build());
                }
            }
            SessionEvent::Capture(activity) => {
                let kind = activity.kind;
                if let Some(state) = self.capture[kind].borrow_mut().as_mut() {
                    state.activity = activity;
                }
                self.sync_capture();
            }
            SessionEvent::Connected { width, height } => {
                let reconnected = self.phase.replace(Phase::Connected) == Phase::Reconnecting;
                // `reported_hidden` is kept: the engine carries the visibility over to the new
                // connection, so the next tick must still send `SetVisible(true)`.
                for window in &self.windows {
                    window.hide_reconnecting();
                    // A hidden or custom pointer of the old session must not stick.
                    window.view.reset_cursor();
                    window.view.set_desktop_size(width, height);
                    window.view.attach_session(self.handle.clone());
                }
                if let Some(primary) = self.primary() {
                    primary.view.grab_focus();
                }
                self.dismiss_connecting_toast();
                let on_connected = self.on_connected.take();
                if let Some(on_connected) = on_connected {
                    on_connected();
                }
                self.last_resize.set(None);
                self.update_layout();
                if reconnected && let Some(primary) = self.primary() {
                    let title = if self.login_screen {
                        "Reconnected — sign in again"
                    } else {
                        "Reconnected"
                    };
                    primary.overlay.add_toast(
                        adw::Toast::builder()
                            .title(title)
                            .timeout(RECONNECTED_TOAST_SECONDS)
                            .build(),
                    );
                }
            }
            SessionEvent::Layout { desktop, monitors } => self.apply_layout(desktop, &monitors),
            SessionEvent::FrameReady => self.schedule_frame(),
            SessionEvent::CertificatePrompt { info, reply } => {
                glib::spawn_future_local(Rc::clone(self).ask_certificate(info, reply));
            }
            SessionEvent::EntraSignIn {
                url,
                problem,
                reply,
                settled,
            } => {
                glib::spawn_future_local(
                    Rc::clone(self).ask_entra_sign_in(url, problem, reply, settled),
                );
            }
            SessionEvent::PointerDefault => {
                self.windows.iter().for_each(|w| w.view.reset_cursor());
            }
            SessionEvent::PointerHidden => {
                self.windows.iter().for_each(|w| w.view.hide_cursor());
            }
            SessionEvent::PointerBitmap(shape) => {
                if let Some(cursor) = view::pointer_cursor(&shape) {
                    for window in &self.windows {
                        window.view.set_cursor(Some(&cursor));
                    }
                }
            }
            SessionEvent::Reconnecting { status, reason } => {
                self.phase.set(Phase::Reconnecting);
                self.dismiss_connecting_toast();
                // The engine drops input anyway; detaching also stops stuck-key and lock syncs.
                self.detach_views();
                for (index, window) in self.windows.iter().enumerate() {
                    window.show_reconnecting(status, &reason, index == 0);
                }
            }
            SessionEvent::Ended { .. } => unreachable!("handled by run_events"),
        }
    }

    /// Assigns each window its monitor rectangle. A single window always shows the whole desktop.
    fn apply_layout(&self, desktop: (u32, u32), monitors: &[Rect]) {
        for window in &self.windows {
            window.view.set_desktop_size(desktop.0, desktop.1);
        }
        if !self.multi {
            return;
        }
        if monitors.len() < self.windows.len() {
            tracing::warn!(
                requested = self.windows.len(),
                applied = monitors.len(),
                "the server did not apply every monitor"
            );
        }
        for (index, window) in self.windows.iter().enumerate() {
            match monitors.get(index) {
                Some(&rect) => {
                    window.view.set_slot(Slot::Rect(rect));
                    window.set_unavailable(false);
                }
                None => {
                    window.view.set_slot(Slot::Unavailable);
                    window.set_unavailable(true);
                }
            }
        }
    }

    /// Asks the user whether to trust the server certificate and sends the answer to the session.
    async fn ask_certificate(
        self: Rc<Self>,
        info: CertificateInfo,
        reply: async_channel::Sender<CertificateDecision>,
    ) {
        let dialog = CertificateDialog::new(&info);
        *self.certificate_dialog.borrow_mut() = Some(dialog.clone());
        let decision = dialog.choose(self.primary().map(|w| &w.window)).await;
        self.certificate_dialog.borrow_mut().take();
        let _ = reply.send(decision).await;
    }

    /// Asks the user to sign in in the browser. The browser usually hands the address back to the
    /// session itself, which closes `settled` and with it the dialog; otherwise the user pastes it
    /// and it goes to `reply`. Cancelling drops `reply`, which ends the session.
    async fn ask_entra_sign_in(
        self: Rc<Self>,
        url: String,
        problem: Option<String>,
        reply: async_channel::Sender<String>,
        settled: async_channel::Receiver<()>,
    ) {
        let dialog = EntraSignInDialog::new(url, problem.as_deref());
        *self.entra_dialog.borrow_mut() = Some(dialog.clone());
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[strong]
            dialog,
            async move {
                let _ = settled.recv().await;
                // Only if it is still open: the user may have answered.
                if this.release_entra_dialog(&dialog) {
                    dialog.force_close();
                }
            }
        ));
        let address = dialog.ask(self.primary().map(|w| &w.window)).await;
        self.release_entra_dialog(&dialog);
        if let Some(address) = address {
            let _ = reply.send(address).await;
        }
    }

    /// Forgets `dialog` if it is still the open sign-in dialog, which a later sign-in's dialog may
    /// have replaced. Returns whether it was.
    fn release_entra_dialog(&self, dialog: &EntraSignInDialog) -> bool {
        let mut slot = self.entra_dialog.borrow_mut();
        let mine = slot.as_ref().is_some_and(|d| d.is(dialog));
        if mine {
            slot.take();
        }
        mine
    }

    async fn on_ended(&self, reason: &str, error: bool) {
        // The session is gone, so an open question is moot.
        if let Some(dialog) = self.certificate_dialog.take() {
            dialog.force_close();
        }
        if let Some(dialog) = self.entra_dialog.take() {
            dialog.force_close();
        }
        self.detach_views();
        for window in &self.windows {
            window.hide_reconnecting();
        }
        // A requested disconnect needs no explanation, and the windows may already be closing.
        if self.credentials_rejected.get() {
            tracing::warn!(%reason, "the server rejected the password");
        } else if error && !self.disconnecting.get() && !self.finished.get() {
            tracing::error!(%reason, "session ended with an error");
            dialogs::session_ended(reason, self.primary().map(|w| &w.window)).await;
        } else {
            tracing::info!(%reason, error, "session ended");
        }
        self.finish();
    }

    /// The first window: it shows the connecting and reconnected toasts, and parents dialogs.
    fn primary(&self) -> Option<&MonitorWindow> {
        self.windows.first()
    }

    fn detach_views(&self) {
        for window in &self.windows {
            window.view.detach_session();
        }
    }

    fn dismiss_connecting_toast(&self) {
        if let Some(toast) = self.connecting_toast.take() {
            toast.dismiss();
        }
    }

    /// Closes the windows and hands control back, exactly once.
    fn finish(&self) {
        if self.finished.replace(true) {
            return;
        }
        self.dismiss_connecting_toast();
        self.detach_views();
        if let Some(id) = self.network_handler.take() {
            gio::NetworkMonitor::default().disconnect(id);
        }
        for window in &self.windows {
            window.window.destroy();
        }
        (self.on_closed)(if self.credentials_rejected.get() {
            Closed::CredentialsRejected
        } else {
            Closed::Done
        });
    }
}
