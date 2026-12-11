//! The header controls for a microphone or camera the session offers: a button showing its state,
//! with a popover to turn it on and off and pick the device. The state itself belongs to the
//! controller and is shared by every window.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::gio;

use crate::capture::{DeviceChoice, DeviceKind};
use crate::session::CaptureActivity;
use crate::ui::devices::{current_devices, entries, watch_devices};
use crate::ui::widgets::activatable_row;

/// Where the "a remote app wants your ..." notification stands.
#[derive(Debug, Clone, Default)]
pub enum Prompt {
    /// Nothing asked, or the request ended.
    #[default]
    Idle,
    /// The notification is up.
    Shown(adw::Toast),
    /// The user closed the notification or turned the device off: no new one until the request
    /// ends.
    Answered,
}

/// What the session shows of one device kind. Lives only as long as the session: nothing here is
/// saved to the connection.
#[derive(Debug, Clone)]
pub struct CaptureState {
    /// Turned on by the user. Every session starts with it off.
    pub on: bool,
    pub device: DeviceChoice,
    /// What the remote computer and the local device are doing.
    pub activity: CaptureActivity,
    pub prompt: Prompt,
}

impl CaptureState {
    pub fn new(kind: DeviceKind, device: DeviceChoice) -> Self {
        Self {
            on: false,
            device,
            activity: CaptureActivity {
                kind,
                requested: false,
                live: false,
                problem: None,
            },
            prompt: Prompt::Idle,
        }
    }

    /// The device is on and its data is going to the remote computer.
    pub fn is_live(&self) -> bool {
        self.on && self.activity.live
    }

    /// A remote app has the device open while the user has it off.
    pub fn asks(&self) -> bool {
        self.activity.requested && !self.on
    }
}

/// What the button shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Off, nobody asking: dimmed.
    Off,
    /// Off, but a remote application is asking for it: a dot.
    Asked,
    /// On, but no remote application uses it yet.
    Waiting,
    /// On and sending: red.
    Live,
    /// On, but the device can't be used (missing, failed to open, stopped): amber.
    Problem,
}

const CLASS_OFF: &str = "remotini-capture-off";
const CLASS_LIVE: &str = "remotini-capture-live";
const CLASS_PROBLEM: &str = "remotini-capture-problem";
const MARK_CLASSES: [&str; 3] = [CLASS_OFF, CLASS_LIVE, CLASS_PROBLEM];

impl Mark {
    fn css_class(self) -> Option<&'static str> {
        match self {
            Self::Off => Some(CLASS_OFF),
            Self::Live => Some(CLASS_LIVE),
            Self::Problem => Some(CLASS_PROBLEM),
            Self::Asked | Self::Waiting => None,
        }
    }
}

/// How the button shows a [`CaptureState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    pub mark: Mark,
    pub tooltip: String,
}

impl Look {
    /// Shows the "on" icon.
    pub fn on(&self) -> bool {
        !matches!(self.mark, Mark::Off | Mark::Asked)
    }
}

pub fn look(kind: DeviceKind, state: &CaptureState) -> Look {
    let title = kind.title();
    let activity = &state.activity;
    // Also while no remote app asks for it: a missing camera isn't offered, so it is never asked for.
    let problem = state.on && !activity.live && activity.problem.is_some();
    let (mark, tooltip) = if state.is_live() {
        (
            Mark::Live,
            format!("{title} on, sending to the remote computer"),
        )
    } else if problem {
        let reason = activity.problem.as_deref().unwrap_or_default();
        (
            Mark::Problem,
            format!("{title} on, but not working: {reason}"),
        )
    } else if state.on {
        (
            Mark::Waiting,
            format!("{title} on. No remote app is using it yet"),
        )
    } else if state.asks() {
        (
            Mark::Asked,
            format!("{title} off. A remote app is asking for it"),
        )
    } else {
        (Mark::Off, format!("{title} off"))
    };
    Look { mark, tooltip }
}

/// Icon names to try in order: Adwaita has the "disabled" ones, Breeze does not.
fn icon_names(kind: DeviceKind, on: bool) -> &'static [&'static str] {
    match (kind, on) {
        (DeviceKind::Microphone, true) => &["audio-input-microphone-symbolic"],
        (DeviceKind::Microphone, false) => &[
            "microphone-disabled-symbolic",
            "microphone-sensitivity-muted-symbolic",
            "audio-input-microphone-symbolic",
        ],
        (DeviceKind::Camera, true) => &["camera-web-symbolic"],
        (DeviceKind::Camera, false) => &["camera-disabled-symbolic", "camera-web-symbolic"],
    }
}

/// The icon for a device kind, for the button and the fullscreen indicator.
pub fn icon(kind: DeviceKind, on: bool) -> gio::ThemedIcon {
    gio::ThemedIcon::from_names(icon_names(kind, on))
}

type Changed = Rc<dyn Fn(bool, DeviceChoice)>;

struct Inner {
    kind: DeviceKind,
    button: gtk::MenuButton,
    image: gtk::Image,
    /// The dot that marks a remote application asking for the device.
    badge: gtk::Box,
    /// What assistive tools show for the button: the menu button's inner toggle.
    toggle: gtk::Widget,
    /// The look last applied, so an unchanged state touches no widget.
    shown: RefCell<Option<Look>>,
    popover: gtk::Popover,
    switch: adw::SwitchRow,
    list: gtk::ListBox,
    /// The device of each row of `list`, with its check mark.
    rows: RefCell<Vec<(DeviceChoice, gtk::Image)>>,
    selected: RefCell<DeviceChoice>,
    changed: RefCell<Option<Changed>>,
    /// Set while [`CaptureControls::show`] sets the widgets, which must not report a change.
    showing: Cell<bool>,
}

/// One window's button and popover for one device kind. Cloning is cheap.
#[derive(Clone)]
pub struct CaptureControls(Rc<Inner>);

impl CaptureControls {
    pub fn new(kind: DeviceKind) -> Self {
        let image = gtk::Image::new();
        let badge = gtk::Box::builder()
            .css_classes(["remotini-capture-badge"])
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .can_target(false)
            .visible(false)
            .build();
        let face = gtk::Overlay::new();
        face.set_child(Some(&image));
        face.add_overlay(&badge);
        let button = gtk::MenuButton::builder().child(&face).build();
        // The menu button's own toggle button is what assistive tools see.
        let toggle = button
            .first_child()
            .unwrap_or_else(|| button.clone().upcast());
        toggle.update_property(&[gtk::accessible::Property::Label(kind.title())]);
        let switch = adw::SwitchRow::builder().title(kind.title()).build();
        let switch_list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        switch_list.append(&switch);
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_top(12)
            .build();
        switch
            .bind_property("active", &list, "sensitive")
            .sync_create()
            .build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .width_request(320)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        content.append(&switch_list);
        content.append(&list);
        let popover = gtk::Popover::builder().child(&content).build();
        button.set_popover(Some(&popover));

        let inner = Rc::new(Inner {
            kind,
            button,
            image,
            badge,
            toggle,
            shown: RefCell::default(),
            popover,
            switch,
            list,
            rows: RefCell::default(),
            selected: RefCell::default(),
            changed: RefCell::default(),
            showing: Cell::new(false),
        });
        inner.switch.connect_active_notify({
            let inner = Rc::downgrade(&inner);
            move |switch| {
                if let Some(inner) = inner.upgrade() {
                    let device = inner.selected.borrow().clone();
                    inner.report(switch.is_active(), device);
                }
            }
        });
        inner.rebuild_rows();
        // Follows the devices as they come and go.
        watch_devices(&inner.button, {
            let inner = Rc::downgrade(&inner);
            move |_| {
                if let Some(inner) = inner.upgrade() {
                    inner.rebuild_rows();
                }
            }
        });
        Self(inner)
    }

    pub fn button(&self) -> &gtk::MenuButton {
        &self.0.button
    }

    pub fn popover(&self) -> &gtk::Popover {
        &self.0.popover
    }

    /// Calls `f(on, device)` when the user changes the switch or the device.
    pub fn connect_changed(&self, f: impl Fn(bool, DeviceChoice) + 'static) {
        *self.0.changed.borrow_mut() = Some(Rc::new(f));
    }

    /// Shows `state`, without reporting a change.
    pub fn show(&self, state: &CaptureState) {
        let inner = &self.0;
        let kind = inner.kind;
        inner.showing.set(true);
        inner.switch.set_active(state.on);
        if *inner.selected.borrow() != state.device {
            *inner.selected.borrow_mut() = state.device.clone();
            inner.rebuild_rows();
        }
        inner.showing.set(false);

        let look = look(kind, state);
        if inner.shown.borrow().as_ref() == Some(&look) {
            return;
        }
        inner.image.set_from_gicon(&icon(kind, look.on()));
        for class in MARK_CLASSES {
            inner.image.remove_css_class(class);
        }
        if let Some(class) = look.mark.css_class() {
            inner.image.add_css_class(class);
        }
        inner.badge.set_visible(look.mark == Mark::Asked);
        inner.button.set_tooltip_text(Some(&look.tooltip));
        inner
            .toggle
            .update_property(&[gtk::accessible::Property::Description(&look.tooltip)]);
        *inner.shown.borrow_mut() = Some(look);
    }
}

impl Inner {
    fn report(&self, on: bool, device: DeviceChoice) {
        if self.showing.get() {
            return;
        }
        let changed = self.changed.borrow().clone();
        if let Some(changed) = changed {
            changed(on, device);
        }
    }

    /// Lists the attached devices, with the selected one checked.
    fn rebuild_rows(self: &Rc<Self>) {
        let selected = self.selected.borrow().clone();
        let entries = entries(self.kind, &current_devices(), &selected);
        let same = {
            let rows = self.rows.borrow();
            rows.len() == entries.len() && rows.iter().zip(&entries).all(|(row, e)| row.0 == e.0)
        };
        if !same {
            self.list.remove_all();
            let mut rows = Vec::new();
            for (choice, label) in entries {
                let mark = gtk::Image::from_icon_name("object-select-symbolic");
                let button = gtk::Button::builder()
                    .child(&mark)
                    .valign(gtk::Align::Center)
                    .css_classes(["flat", "circular"])
                    .build();
                button.connect_clicked({
                    let inner = Rc::downgrade(self);
                    let choice = choice.clone();
                    move |_| {
                        let Some(inner) = inner.upgrade() else {
                            return;
                        };
                        *inner.selected.borrow_mut() = choice.clone();
                        inner.update_marks();
                        inner.report(inner.switch.is_active(), choice.clone());
                    }
                });
                let row = activatable_row(&label, "", &button);
                row.add_suffix(&button);
                self.list.append(&row);
                rows.push((choice, mark));
            }
            *self.rows.borrow_mut() = rows;
        }
        self.update_marks();
    }

    fn update_marks(&self) {
        let selected = self.selected.borrow();
        for (choice, mark) in &*self.rows.borrow() {
            mark.set_opacity(if choice == &*selected { 1.0 } else { 0.0 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> CaptureState {
        CaptureState::new(DeviceKind::Microphone, DeviceChoice::Default)
    }

    fn with_activity(
        mut state: CaptureState,
        requested: bool,
        live: bool,
        problem: Option<&str>,
    ) -> CaptureState {
        state.activity.requested = requested;
        state.activity.live = live;
        state.activity.problem = problem.map(str::to_owned);
        state
    }

    #[test]
    fn off_is_plain_unless_a_remote_app_asks() {
        let off = look(DeviceKind::Microphone, &state());
        assert_eq!(off.mark, Mark::Off);
        assert!(!off.on());
        let asked = look(
            DeviceKind::Microphone,
            &with_activity(state(), true, false, None),
        );
        assert_eq!(asked.mark, Mark::Asked);
        assert!(!asked.on());
        assert!(asked.tooltip == "Microphone off. A remote app is asking for it");
    }

    #[test]
    fn asks_only_while_off() {
        let requested = with_activity(state(), true, false, None);
        assert!(requested.asks());
        assert!(
            !CaptureState {
                on: true,
                ..requested
            }
            .asks()
        );
        assert!(!state().asks());
    }

    #[test]
    fn live_needs_on() {
        let sending = with_activity(state(), false, true, None);
        assert_eq!(look(DeviceKind::Camera, &sending).mark, Mark::Off);
        let on = CaptureState {
            on: true,
            ..sending
        };
        let look = look(DeviceKind::Camera, &on);
        assert_eq!(look.mark, Mark::Live);
        assert!(look.on());
    }

    #[test]
    fn a_problem_shows_while_on() {
        let broken = CaptureState {
            on: true,
            ..with_activity(state(), true, false, Some("device missing"))
        };
        let look_on = look(DeviceKind::Camera, &broken);
        assert!(look_on.mark == Mark::Problem && look_on.tooltip.contains("device missing"));
        // A missing camera is not offered to the remote computer, so nothing asks for it.
        let unasked = with_activity(broken.clone(), false, false, Some("device missing"));
        assert_eq!(look(DeviceKind::Camera, &unasked).mark, Mark::Problem);
        let off = CaptureState {
            on: false,
            ..unasked
        };
        assert_eq!(look(DeviceKind::Camera, &off).mark, Mark::Off);
    }
}
