//! The connection form: its General, Display and Advanced pages, filling them from a profile
//! and reading them back, saving and deleting.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::folders::FolderRows;
use super::{ConnectWindow, LIST_TAG};
use crate::capture::DeviceKind;
use crate::profiles::{Monitors, Profile, Saved, ShortcutMode, SignIn, parse_endpoint, secrets};
use crate::session::{Effects, Reconnect, VisualEffects};
use crate::ui::devices::DeviceRows;
use crate::ui::remote;
use crate::ui::widgets::confirm_destructive;

/// The "Sign in with" choices in list order, each with the subtitle it shows.
const SIGN_IN_CHOICES: [(SignIn, &str, &str); 2] = [
    (SignIn::Password, "Password", ""),
    (
        SignIn::LoginScreen,
        "Remote login screen",
        "Sign in on the remote computer",
    ),
];

/// Position of the first entry of a choice table that `matches`; 0 if none does.
fn position_in<T>(table: &[T], matches: impl FnMut(&T) -> bool) -> u32 {
    table
        .iter()
        .position(matches)
        .map_or(0, |index| index as u32)
}

pub(super) fn sign_in_index(sign_in: SignIn) -> u32 {
    position_in(&SIGN_IN_CHOICES, |&(choice, _, _)| choice == sign_in)
}

fn sign_in_for_index(index: u32) -> SignIn {
    SIGN_IN_CHOICES
        .get(index as usize)
        .map_or_else(SignIn::default, |&(sign_in, _, _)| sign_in)
}

/// The "Visual effects" choices in list order, each with the subtitle it shows. `None` is Custom,
/// whose effects come from the switches.
const VISUAL_EFFECTS: [(Option<VisualEffects>, &str, &str); 5] = [
    (
        Some(VisualEffects::Automatic),
        "Automatic",
        "Windows picks them for the network",
    ),
    (Some(VisualEffects::Full), "Full", "All effects"),
    (
        Some(VisualEffects::Balanced),
        "Balanced",
        "No background or animations",
    ),
    (
        Some(VisualEffects::Minimal),
        "Minimal",
        "No effects, for slow networks",
    ),
    (None, "Custom", "Chosen below"),
];
/// Bounds of the "Keep trying for" spin row, in minutes.
const MIN_MINUTES: f64 = 1.0;
const MAX_MINUTES: f64 = Reconnect::MAX_MINUTES as f64;

/// Position of a choice in the "Visual effects" list.
fn visual_effects_index(visual_effects: VisualEffects) -> u32 {
    let preset = match visual_effects {
        VisualEffects::Custom(_) => None,
        preset => Some(preset),
    };
    position_in(&VISUAL_EFFECTS, |&(choice, _, _)| choice == preset)
}

/// The preset at a list position; `None` for Custom, whose effects come from the switches.
fn preset_for_index(index: u32) -> Option<VisualEffects> {
    VISUAL_EFFECTS
        .get(index as usize)
        .and_then(|&(preset, _, _)| preset)
}

/// The "Send system shortcuts" choices in list order: when they go to the remote computer.
const SHORTCUT_CHOICES: [(ShortcutMode, &str); 3] = [
    (ShortcutMode::Fullscreen, "Only in full screen"),
    (ShortcutMode::Remote, "Always"),
    (ShortcutMode::Local, "Never"),
];

/// Position of a mode in the "Send system shortcuts" list.
fn shortcut_index(mode: ShortcutMode) -> u32 {
    position_in(&SHORTCUT_CHOICES, |&(choice, _)| choice == mode)
}

fn shortcut_for_index(index: u32) -> ShortcutMode {
    SHORTCUT_CHOICES
        .get(index as usize)
        .map_or_else(ShortcutMode::default, |&(mode, _)| mode)
}

/// The "Monitors" choices in list order; the last one lists the monitors to choose from.
const MONITOR_CHOICES: [&str; 3] = ["Single monitor", "All monitors", "Chosen monitors"];
const CHOSEN_MONITORS_INDEX: u32 = 2;

/// Position of `monitors` in the "Monitors" list.
fn monitors_index(monitors: &Monitors) -> u32 {
    match monitors {
        Monitors::Single => 0,
        Monitors::All => 1,
        Monitors::Chosen(_) => CHOSEN_MONITORS_INDEX,
    }
}

/// The "Keep trying for" spin value as whole minutes within the allowed range.
fn minutes_from(value: f64) -> u32 {
    value.round().clamp(MIN_MINUTES, MAX_MINUTES) as u32
}

/// The visual effect switches of the Display page.
pub(super) struct EffectRows {
    wallpaper: adw::SwitchRow,
    font_smoothing: adw::SwitchRow,
    desktop_composition: adw::SwitchRow,
    full_window_drag: adw::SwitchRow,
    menu_animations: adw::SwitchRow,
    themes: adw::SwitchRow,
    cursor_shadow: adw::SwitchRow,
}

impl EffectRows {
    fn new() -> Self {
        let row = |title: &str| adw::SwitchRow::builder().title(title).build();
        Self {
            wallpaper: row("Desktop background"),
            font_smoothing: row("Font smoothing"),
            desktop_composition: row("Desktop composition"),
            full_window_drag: row("Show window contents while dragging"),
            menu_animations: row("Menu and window animations"),
            themes: row("Visual styles"),
            cursor_shadow: row("Cursor shadow"),
        }
    }

    fn all(&self) -> [&adw::SwitchRow; 7] {
        [
            &self.wallpaper,
            &self.font_smoothing,
            &self.desktop_composition,
            &self.full_window_drag,
            &self.menu_animations,
            &self.themes,
            &self.cursor_shadow,
        ]
    }

    fn read(&self) -> Effects {
        Effects {
            wallpaper: self.wallpaper.is_active(),
            font_smoothing: self.font_smoothing.is_active(),
            desktop_composition: self.desktop_composition.is_active(),
            full_window_drag: self.full_window_drag.is_active(),
            menu_animations: self.menu_animations.is_active(),
            themes: self.themes.is_active(),
            cursor_shadow: self.cursor_shadow.is_active(),
        }
    }

    fn show(&self, effects: &Effects) {
        self.wallpaper.set_active(effects.wallpaper);
        self.font_smoothing.set_active(effects.font_smoothing);
        self.desktop_composition
            .set_active(effects.desktop_composition);
        self.full_window_drag.set_active(effects.full_window_drag);
        self.menu_animations.set_active(effects.menu_animations);
        self.themes.set_active(effects.themes);
        self.cursor_shadow.set_active(effects.cursor_shadow);
    }
}

pub(super) struct GeneralRows {
    pub(super) host: adw::EntryRow,
    pub(super) name: adw::EntryRow,
    pub(super) sign_in: adw::ComboRow,
    pub(super) username: adw::EntryRow,
    /// Shown only while a password is saved for the connection.
    pub(super) saved_password: adw::ActionRow,
    pub(super) forget_password: gtk::Button,
    /// "Delete connection", shown only for a saved connection.
    pub(super) delete_group: adw::PreferencesGroup,
    pub(super) delete: gtk::Button,
}

/// What to connect to, and how to sign in. The password is not here: it is asked for when
/// connecting, and can be saved from there.
pub(super) fn general_page() -> (GeneralRows, gtk::ScrolledWindow) {
    let host = adw::EntryRow::builder().title("Host").build();
    let name = adw::EntryRow::builder().title("Name (optional)").build();
    let target_group = adw::PreferencesGroup::new();
    target_group.add(&host);
    target_group.add(&name);

    let labels: Vec<&str> = SIGN_IN_CHOICES.iter().map(|&(_, label, _)| label).collect();
    let sign_in = adw::ComboRow::builder()
        .title("Sign in with")
        .model(&gtk::StringList::new(&labels))
        .build();
    let username = adw::EntryRow::builder().title("Username").build();
    let forget_password = gtk::Button::builder()
        .label("Forget")
        .valign(gtk::Align::Center)
        .build();
    let saved_password = adw::ActionRow::builder()
        .title("Saved password")
        .subtitle("Stored in the system keyring")
        .visible(false)
        .build();
    saved_password.add_suffix(&forget_password);
    let sign_in_group = adw::PreferencesGroup::builder().title("Sign in").build();
    sign_in_group.add(&sign_in);
    sign_in_group.add(&username);
    sign_in_group.add(&saved_password);

    // A button rather than a button row: assistive tools can press it (GTK exposes no action for
    // rows).
    let delete = gtk::Button::builder()
        .label("Delete connection")
        .halign(gtk::Align::Center)
        .css_classes(["destructive-action", "pill"])
        .build();
    let delete_group = adw::PreferencesGroup::new();
    delete_group.add(&delete);
    delete_group.set_visible(false);

    let page = form_page(&[&target_group, &sign_in_group, &delete_group]);
    (
        GeneralRows {
            host,
            name,
            sign_in,
            username,
            saved_password,
            forget_password,
            delete_group,
            delete,
        },
        page,
    )
}

/// The rows of the Display page.
pub(super) struct DisplayRows {
    pub(super) monitors: adw::ComboRow,
    pub(super) fullscreen: adw::SwitchRow,
    /// The monitors to choose from, shown only for "Chosen monitors".
    chosen_group: adw::PreferencesGroup,
    /// One switch per monitor in `chosen_group`, with its connector name.
    chosen_rows: RefCell<Vec<(String, adw::SwitchRow)>>,
    /// Runs when a monitor switch changes; set by `track_changes`.
    chosen_changed: RefCell<Option<Rc<dyn Fn()>>>,
    pub(super) visual_effects: adw::ComboRow,
    pub(super) effects: EffectRows,
    /// The effect switches, shown only for Custom.
    pub(super) effects_group: adw::PreferencesGroup,
}

/// Monitors and visual effects; the monitor switches show only for "Chosen monitors", the effect
/// switches only for Custom.
pub(super) fn display_page() -> (DisplayRows, gtk::ScrolledWindow) {
    let monitors = adw::ComboRow::builder()
        .title("Monitors")
        .model(&gtk::StringList::new(&MONITOR_CHOICES))
        .build();
    let fullscreen = adw::SwitchRow::builder()
        .title("Start in full screen")
        .subtitle("Ctrl+Alt+Enter switches during the session")
        .build();
    let chosen_group = adw::PreferencesGroup::builder()
        .title("Use these monitors")
        .description("Each one shows a monitor of the remote desktop")
        .visible(false)
        .build();
    let initial = VisualEffects::default();
    let labels: Vec<&str> = VISUAL_EFFECTS.iter().map(|&(_, label, _)| label).collect();
    let index = visual_effects_index(initial);
    let visual_effects = adw::ComboRow::builder()
        .title("Visual effects")
        .subtitle(VISUAL_EFFECTS[index as usize].2)
        .model(&gtk::StringList::new(&labels))
        .selected(index)
        .build();
    let group = adw::PreferencesGroup::new();
    group.add(&monitors);
    group.add(&fullscreen);
    group.add(&visual_effects);
    let effects = EffectRows::new();
    effects.show(&initial.effects());
    let effects_group = adw::PreferencesGroup::builder()
        .title("Allow the following")
        .visible(false)
        .build();
    for row in effects.all() {
        effects_group.add(row);
    }
    let page = form_page(&[&group, &chosen_group, &effects_group]);
    (
        DisplayRows {
            monitors,
            fullscreen,
            chosen_group,
            chosen_rows: RefCell::default(),
            chosen_changed: RefCell::default(),
            visual_effects,
            effects,
            effects_group,
        },
        page,
    )
}

pub(super) struct AdvancedRows {
    pub(super) clipboard: adw::SwitchRow,
    pub(super) audio: adw::SwitchRow,
    pub(super) microphone: DeviceRows,
    pub(super) camera: DeviceRows,
    pub(super) folders: Rc<FolderRows>,
    pub(super) shortcuts: adw::ComboRow,
    pub(super) prevent_lock: adw::SwitchRow,
    pub(super) reconnect: adw::SwitchRow,
    pub(super) minutes: adw::SpinRow,
}

/// Local resources, system shortcuts and reconnection.
pub(super) fn advanced_page() -> (AdvancedRows, gtk::ScrolledWindow) {
    let clipboard = adw::SwitchRow::builder()
        .title("Share clipboard")
        .subtitle("Copy and paste text and images between both computers")
        .active(true)
        .build();
    let audio = adw::SwitchRow::builder()
        .title("Play remote audio")
        .subtitle("Play sounds from the remote computer on this computer")
        .active(true)
        .build();
    let resources_group = adw::PreferencesGroup::builder()
        .title("Local resources")
        .build();
    resources_group.add(&clipboard);
    resources_group.add(&audio);
    let microphone = DeviceRows::new(DeviceKind::Microphone);
    let camera = DeviceRows::new(DeviceKind::Camera);
    let devices_group = adw::PreferencesGroup::builder()
        .title("Microphone and camera")
        .build();
    microphone.add_to(&devices_group);
    camera.add_to(&devices_group);
    let folders = FolderRows::new();

    let labels: Vec<&str> = SHORTCUT_CHOICES.iter().map(|&(_, label)| label).collect();
    let shortcuts = adw::ComboRow::builder()
        .title("Send system shortcuts")
        .subtitle("Super, Alt+Tab and similar keys")
        .model(&gtk::StringList::new(&labels))
        .selected(shortcut_index(ShortcutMode::default()))
        .build();
    let prevent_lock = adw::SwitchRow::builder()
        .title("Prevent screen lock")
        .subtitle("Keep the remote computer from locking or showing you as away while idle")
        .build();
    let input_group = adw::PreferencesGroup::builder().title("Input").build();
    input_group.add(&shortcuts);
    input_group.add(&prevent_lock);

    let defaults = Reconnect::default();
    let reconnect = adw::SwitchRow::builder()
        .title("Reconnect automatically")
        .subtitle("Try again when the network connection drops")
        .active(defaults.enabled)
        .build();
    let minutes = adw::SpinRow::with_range(MIN_MINUTES, MAX_MINUTES, 1.0);
    minutes.set_title("Keep trying for");
    minutes.set_subtitle("Minutes, not counting time without a network");
    minutes.set_value(f64::from(defaults.minutes));
    reconnect
        .bind_property("active", &minutes, "sensitive")
        .sync_create()
        .build();
    let reconnect_group = adw::PreferencesGroup::builder()
        .title("Reconnection")
        .build();
    reconnect_group.add(&reconnect);
    reconnect_group.add(&minutes);
    let page = form_page(&[
        &resources_group,
        &devices_group,
        &folders.group,
        &input_group,
        &reconnect_group,
    ]);
    let rows = AdvancedRows {
        clipboard,
        audio,
        microphone,
        camera,
        folders,
        shortcuts,
        prevent_lock,
        reconnect,
        minutes,
    };
    (rows, page)
}

/// A scrollable form page holding `groups` one below the other.
///
/// Not `adw::PreferencesPage`: its margins are narrower at the sides and taller at the top, and at
/// the window's default size the Advanced page would no longer fit without scrolling.
fn form_page(groups: &[&adw::PreferencesGroup]) -> gtk::ScrolledWindow {
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(24)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(24)
        .margin_end(24)
        .build();
    for group in groups {
        content.append(*group);
    }
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&content)
        .build()
}

/// What the form is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FormMode {
    /// Editing a saved connection, or a new one: Save, no Connect.
    Edit,
    /// Connecting once: Connect, no Save; nothing is kept.
    Once,
}

impl ConnectWindow {
    /// Shows the form to edit `saved`, or a new connection.
    pub(super) fn open_form(self: &Rc<Self>, saved: Option<&Saved>) {
        self.load_into_form(saved);
        self.show_form(FormMode::Edit);
        if saved.is_none() {
            self.general.host.grab_focus();
        }
    }

    /// Shows the form to connect once, starting from the defaults.
    pub(super) fn open_once(self: &Rc<Self>) {
        self.load_into_form(None);
        self.show_form(FormMode::Once);
        self.general.host.grab_focus();
    }

    /// Switches the form to `mode` and shows it, on its first tab.
    pub(super) fn show_form(&self, mode: FormMode) {
        self.mode.set(mode);
        let editing = self
            .editing
            .borrow()
            .as_ref()
            .map(|s| s.profile.name.clone());
        self.form_page.set_title(match (mode, &editing) {
            (FormMode::Once, _) => "Connect once",
            (FormMode::Edit, Some(name)) => name,
            (FormMode::Edit, None) => "New connection",
        });
        self.save_button.set_visible(mode == FormMode::Edit);
        // A name only labels a saved connection.
        self.general.name.set_visible(mode == FormMode::Edit);
        self.connect_button.set_visible(mode == FormMode::Once);
        self.general
            .delete_group
            .set_visible(mode == FormMode::Edit && editing.is_some());
        self.update_save_state();
        self.tabs.set_visible_child_name("general");
        if !self.on_form() {
            self.nav.push(&self.form_page);
        }
    }

    /// Whether the form holds something Save would keep: a new connection that isn't blank, or a
    /// saved one that was changed.
    fn has_changes(&self) -> bool {
        let profile = self.read_profile();
        match &*self.editing.borrow() {
            Some(saved) => profile != saved.profile,
            None => profile != Profile::default(),
        }
    }

    /// Enables Save for a valid host with something to save, and marks a malformed host.
    pub(super) fn update_save_state(&self) {
        let text = self.general.host.text();
        let parsed = parse_endpoint(&text);
        // A blank host isn't marked: nothing was typed yet.
        match parsed.as_ref().err().filter(|_| !text.trim().is_empty()) {
            Some(message) => {
                self.general.host.set_title(&format!("Host: {message}"));
                self.general.host.add_css_class("error");
            }
            None => {
                self.general.host.set_title("Host");
                self.general.host.remove_css_class("error");
            }
        }
        self.save_button.set_sensitive(
            parsed.is_ok() && self.mode.get() == FormMode::Edit && self.has_changes(),
        );
    }

    /// Back: leaves the form, asking first when an edit would be lost.
    pub(super) fn leave_form(self: &Rc<Self>) {
        if self.mode.get() == FormMode::Once || !self.has_changes() {
            self.nav.pop_to_tag(LIST_TAG);
            return;
        }
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            if confirm_destructive(
                &this.window,
                "Discard changes?",
                "The changes to this connection have not been saved.",
                "Keep editing",
                "Discard",
            )
            .await
            {
                this.nav.pop_to_tag(LIST_TAG);
            }
        });
    }

    /// Updates Save whenever any row changes.
    pub(super) fn track_changes(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        let changed = move || {
            if let Some(this) = weak.upgrade() {
                this.update_save_state();
            }
        };
        for row in [
            &self.general.host,
            &self.general.name,
            &self.general.username,
        ] {
            let changed = changed.clone();
            row.connect_changed(move |_| changed());
        }
        for row in [
            &self.general.sign_in,
            &self.display.monitors,
            &self.display.visual_effects,
            &self.advanced.shortcuts,
            &self.advanced.microphone.device,
            &self.advanced.camera.device,
        ] {
            let changed = changed.clone();
            row.connect_selected_notify(move |_| changed());
        }
        let changed: Rc<dyn Fn()> = Rc::new(changed);
        for (_, row) in &*self.display.chosen_rows.borrow() {
            let changed = Rc::clone(&changed);
            row.connect_active_notify(move |_| changed());
        }
        *self.display.chosen_changed.borrow_mut() = Some(Rc::clone(&changed));
        self.advanced.folders.set_changed(Rc::clone(&changed));
        let switches = self.display.effects.all().into_iter().chain([
            &self.display.fullscreen,
            &self.advanced.clipboard,
            &self.advanced.audio,
            &self.advanced.microphone.switch,
            &self.advanced.camera.switch,
            &self.advanced.prevent_lock,
            &self.advanced.reconnect,
        ]);
        for row in switches {
            let changed = changed.clone();
            row.connect_active_notify(move |_| changed());
        }
        self.advanced
            .minutes
            .connect_value_notify(move |_| changed());
    }

    /// Fills the form from `saved` (or the defaults) without showing it.
    pub(super) fn load_into_form(&self, saved: Option<&Saved>) {
        // A password from the command line is only for the saved connection named there. One for
        // connecting once was for the form as it opened, which this replaces.
        self.launch_password.borrow_mut().take_if(|launch| {
            saved.is_none_or(|saved| launch.connection.as_deref() != Some(saved.id.as_str()))
        });
        *self.editing.borrow_mut() = saved.cloned();
        let default = Profile::default();
        self.fill_rows(saved.map_or(&default, |s| &s.profile));
        self.import_banner.set_revealed(false);
        self.update_save_state();
    }

    /// Sets every row from `profile`.
    pub(super) fn fill_rows(&self, profile: &Profile) {
        self.general.name.set_text(&profile.name);
        self.general.host.set_text(&profile.host);
        self.general.username.set_text(&profile.username);
        self.general
            .sign_in
            .set_selected(sign_in_index(profile.sign_in));
        self.update_sign_in_rows();
        self.show_monitors(&profile.monitors);
        self.display.fullscreen.set_active(profile.fullscreen);
        self.show_visual_effects(profile.visual_effects);
        self.advanced.clipboard.set_active(profile.clipboard);
        self.advanced.audio.set_active(profile.audio);
        self.advanced
            .microphone
            .show(profile.microphone, &profile.microphone_device);
        self.advanced
            .camera
            .show(profile.camera, &profile.camera_device);
        self.advanced.folders.show(&profile.shared_folders);
        self.advanced.prevent_lock.set_active(profile.prevent_lock);
        self.advanced
            .shortcuts
            .set_selected(shortcut_index(profile.shortcuts));
        self.advanced
            .reconnect
            .set_active(profile.reconnect.enabled);
        self.advanced
            .minutes
            .set_value(f64::from(profile.reconnect.minutes));
    }

    /// Selects `monitors` in the list and lists this computer's monitors to choose from, with any
    /// chosen ones that aren't connected after them.
    pub(super) fn show_monitors(&self, monitors: &Monitors) {
        let chosen: &[String] = match monitors {
            Monitors::Chosen(names) => names,
            Monitors::Single | Monitors::All => &[],
        };
        let mut entries: Vec<(String, String, String)> = remote::local_monitors()
            .into_iter()
            .map(|monitor| {
                let (width, height) = monitor.size;
                let size = format!("{width} × {height}");
                // The make and model when known, else the connector name alone.
                let (title, subtitle) = match monitor.description {
                    Some(description) => (description, format!("{} · {size}", monitor.connector)),
                    None => (monitor.connector.clone(), size),
                };
                (monitor.connector, title, subtitle)
            })
            .collect();
        for name in chosen {
            if !entries.iter().any(|(connector, _, _)| connector == name) {
                entries.push((name.clone(), name.clone(), "Not connected".to_owned()));
            }
        }

        let group = &self.display.chosen_group;
        let old_rows = std::mem::take(&mut *self.display.chosen_rows.borrow_mut());
        for (_, row) in old_rows {
            group.remove(&row);
        }
        let changed = self.display.chosen_changed.borrow().clone();
        let rows: Vec<(String, adw::SwitchRow)> = entries
            .into_iter()
            .map(|(connector, title, subtitle)| {
                let row = adw::SwitchRow::builder()
                    .use_markup(false)
                    .title(title)
                    .subtitle(subtitle)
                    .active(chosen.contains(&connector))
                    .build();
                if let Some(changed) = &changed {
                    let changed = Rc::clone(changed);
                    row.connect_active_notify(move |_| changed());
                }
                group.add(&row);
                (connector, row)
            })
            .collect();
        *self.display.chosen_rows.borrow_mut() = rows;

        let index = monitors_index(monitors);
        self.display.monitors.set_selected(index);
        group.set_visible(index == CHOSEN_MONITORS_INDEX);
    }

    /// The "Monitors" choice; "Chosen monitors" with none switched on is a single monitor.
    fn read_monitors(&self) -> Monitors {
        match self.display.monitors.selected() {
            1 => Monitors::All,
            CHOSEN_MONITORS_INDEX => Monitors::chosen(
                self.display
                    .chosen_rows
                    .borrow()
                    .iter()
                    .filter(|(_, row)| row.is_active())
                    .map(|(connector, _)| connector),
            ),
            _ => Monitors::Single,
        }
    }

    /// Selects `visual_effects` in the list; for Custom, also sets the switches.
    fn show_visual_effects(&self, visual_effects: VisualEffects) {
        self.display
            .visual_effects
            .set_selected(visual_effects_index(visual_effects));
        if let VisualEffects::Custom(effects) = visual_effects {
            self.display.effects.show(&effects);
        }
    }

    /// The form as a profile (the password is not part of it). An empty name becomes the host.
    pub(super) fn read_profile(&self) -> Profile {
        let (microphone, microphone_device) = self.advanced.microphone.read();
        let (camera, camera_device) = self.advanced.camera.read();
        let host = self.general.host.text().trim().to_owned();
        let name = self.general.name.text().trim().to_owned();
        Profile {
            name: if name.is_empty() { host.clone() } else { name },
            host,
            username: self.general.username.text().trim().to_owned(),
            sign_in: self.selected_sign_in(),
            monitors: self.read_monitors(),
            fullscreen: self.display.fullscreen.is_active(),
            visual_effects: preset_for_index(self.display.visual_effects.selected())
                .unwrap_or_else(|| VisualEffects::Custom(self.display.effects.read())),
            clipboard: self.advanced.clipboard.is_active(),
            audio: self.advanced.audio.is_active(),
            microphone,
            microphone_device,
            camera,
            camera_device,
            shortcuts: shortcut_for_index(self.advanced.shortcuts.selected()),
            reconnect: Reconnect {
                enabled: self.advanced.reconnect.is_active(),
                minutes: minutes_from(self.advanced.minutes.value()),
            },
            prevent_lock: self.advanced.prevent_lock.is_active(),
            shared_folders: self.advanced.folders.read(),
            password_saved: self.password_saved(),
        }
    }

    pub(super) fn selected_sign_in(&self) -> SignIn {
        sign_in_for_index(self.general.sign_in.selected())
    }

    /// Shows the rows the sign-in choice uses: the user name and, when one is saved, the saved
    /// password.
    pub(super) fn update_sign_in_rows(&self) {
        let index = self.general.sign_in.selected();
        let with_password = sign_in_for_index(index) == SignIn::Password;
        if let Some(&(_, _, subtitle)) = SIGN_IN_CHOICES.get(index as usize) {
            self.general.sign_in.set_subtitle(subtitle);
        }
        self.general.username.set_visible(with_password);
        self.general
            .saved_password
            .set_visible(with_password && self.password_saved());
    }

    /// Saves the form as the connection it edits (or a new one), then returns to the list. A saved
    /// password stays saved.
    pub(super) fn save(self: &Rc<Self>) {
        let Some(store) = &self.store else {
            self.toast("Connections can't be saved: no configuration directory");
            return;
        };
        if let Err(message) = parse_endpoint(&self.general.host.text()) {
            self.toast(message);
            return;
        }
        let profile = self.read_profile();
        let editing = self.editing.borrow().clone();
        let id = match store.save(editing.as_ref().map(|s| s.id.as_str()), &profile) {
            Ok(id) => id,
            Err(error) => {
                tracing::error!(error = %format!("{error:#}"), "saving a connection failed");
                self.toast(&format!("Could not save the connection: {error}"));
                return;
            }
        };
        self.toast(&format!("Saved {}", profile.name));
        *self.editing.borrow_mut() = Some(Saved { id, profile });
        self.refresh_list();
        self.nav.pop_to_tag(LIST_TAG);
    }

    /// Asks, then deletes `saved` and its saved password, and returns to the list.
    pub(super) fn confirm_delete(self: &Rc<Self>, saved: Saved) {
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let confirmed = confirm_destructive(
                &this.window,
                &format!("Delete {}?", saved.profile.name),
                "The connection and its saved password are removed.",
                "Cancel",
                "Delete",
            )
            .await;
            if !confirmed {
                return;
            }
            if let Some(store) = &this.store
                && let Err(error) = store.delete(&saved.id)
            {
                this.toast(&format!("Could not delete the connection: {error}"));
                return;
            }
            let editing_it = this
                .editing
                .borrow()
                .as_ref()
                .is_some_and(|editing| editing.id == saved.id);
            if editing_it {
                *this.editing.borrow_mut() = None;
            }
            this.refresh_list();
            this.nav.pop_to_tag(LIST_TAG);
            this.toast(&format!("Deleted {}", saved.profile.name));
            if let Err(error) = secrets::forget(&saved.id).await {
                tracing::warn!(%error, "removing a saved password failed");
            }
        });
    }

    /// Shows the rows the sign-in choice uses, and the effect switches only for Custom. Every other
    /// visual effects choice sets the switches to its own effects, so switching to Custom starts
    /// from the choice made before.
    pub(super) fn connect_choice_signals(self: &Rc<Self>) {
        self.general.sign_in.connect_selected_notify(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| this.update_sign_in_rows()
        ));
        // Choosing "Chosen monitors" with none on starts from the first (primary) one.
        self.display.monitors.connect_selected_notify(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |combo| {
                let chosen = combo.selected() == CHOSEN_MONITORS_INDEX;
                let rows = this.display.chosen_rows.borrow().clone();
                if chosen
                    && !rows.iter().any(|(_, row)| row.is_active())
                    && let Some((_, first)) = rows.first()
                {
                    first.set_active(true);
                }
                this.display.chosen_group.set_visible(chosen);
            }
        ));
        self.display
            .visual_effects
            .connect_selected_notify(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |combo| {
                    let index = combo.selected();
                    if let Some(&(_, _, subtitle)) = VISUAL_EFFECTS.get(index as usize) {
                        combo.set_subtitle(subtitle);
                    }
                    let preset = preset_for_index(index);
                    if let Some(preset) = preset {
                        this.display.effects.show(&preset.effects());
                    }
                    this.display.effects_group.set_visible(preset.is_none());
                }
            ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_effects_indices_round_trip() {
        for visual_effects in [
            VisualEffects::Automatic,
            VisualEffects::Full,
            VisualEffects::Balanced,
            VisualEffects::Minimal,
        ] {
            assert_eq!(
                preset_for_index(visual_effects_index(visual_effects)),
                Some(visual_effects)
            );
        }
        let custom = visual_effects_index(VisualEffects::Custom(Effects::MINIMAL));
        assert_eq!(preset_for_index(custom), None);
        assert_eq!(VISUAL_EFFECTS[custom as usize].1, "Custom");
    }

    #[test]
    fn shortcut_indices_round_trip() {
        for mode in [
            ShortcutMode::Fullscreen,
            ShortcutMode::Remote,
            ShortcutMode::Local,
        ] {
            assert_eq!(shortcut_for_index(shortcut_index(mode)), mode);
        }
    }

    #[test]
    fn monitor_choices_match_the_list() {
        assert_eq!(monitors_index(&Monitors::Single), 0);
        assert_eq!(
            MONITOR_CHOICES[monitors_index(&Monitors::All) as usize],
            "All monitors"
        );
        assert_eq!(
            MONITOR_CHOICES[monitors_index(&Monitors::Chosen(vec!["DP-1".into()])) as usize],
            "Chosen monitors"
        );
    }

    #[test]
    fn sign_in_indices_round_trip() {
        for sign_in in [SignIn::Password, SignIn::LoginScreen] {
            assert_eq!(sign_in_for_index(sign_in_index(sign_in)), sign_in);
        }
    }

    #[test]
    fn minutes_stay_in_range() {
        assert_eq!(minutes_from(0.0), 1);
        assert_eq!(minutes_from(4.6), 5);
        assert_eq!(minutes_from(99.0), 60);
    }
}
