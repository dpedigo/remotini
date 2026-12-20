//! The connection form: its General, Display and Advanced pages, filling them from a profile
//! and reading them back, saving and deleting.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::folders::FolderRows;
use super::{ConnectWindow, LIST_TAG};
use crate::capture::DeviceKind;
use crate::profiles::secrets::{self, Secret};
use crate::profiles::{Monitors, Profile, Saved, ShortcutMode, SignIn, parse_endpoint};
use crate::session::{Effects, Reconnect, VisualEffects};
use crate::ui::devices::DeviceRows;
use crate::ui::remote;
use crate::ui::widgets::confirm_destructive;

/// One entry of a [`ChoiceRow`]: the value it stands for and its label.
struct Choice<T> {
    value: T,
    label: &'static str,
    /// The row's subtitle while this entry is chosen; empty shows the row's own subtitle.
    subtitle: &'static str,
}

const fn choice<T>(value: T, label: &'static str, subtitle: &'static str) -> Choice<T> {
    Choice {
        value,
        label,
        subtitle,
    }
}

/// Position of `value` in `choices`; 0 if it isn't there.
fn index_of<T: PartialEq>(choices: &[Choice<T>], value: &T) -> u32 {
    choices
        .iter()
        .position(|choice| choice.value == *value)
        .map_or(0, |index| index as u32)
}

/// The value at `index`; the first one if `index` is out of range.
fn value_at<T: Copy>(choices: &[Choice<T>], index: u32) -> T {
    choices.get(index as usize).unwrap_or(&choices[0]).value
}

/// A combo row that picks one value from a table of choices, and shows the chosen entry's
/// subtitle.
pub(super) struct ChoiceRow<T: 'static> {
    row: adw::ComboRow,
    choices: &'static [Choice<T>],
}

impl<T: Copy + PartialEq + 'static> ChoiceRow<T> {
    fn new(title: &str, subtitle: &str, choices: &'static [Choice<T>], initial: T) -> Self {
        let labels: Vec<&str> = choices.iter().map(|choice| choice.label).collect();
        let row = adw::ComboRow::builder()
            .title(title)
            .subtitle(subtitle)
            .model(&gtk::StringList::new(&labels))
            .selected(index_of(choices, &initial))
            .build();
        let own_subtitle = subtitle.to_owned();
        let show_subtitle = move |row: &adw::ComboRow| {
            let subtitle = choices
                .get(row.selected() as usize)
                .map_or("", |choice| choice.subtitle);
            row.set_subtitle(if subtitle.is_empty() {
                &own_subtitle
            } else {
                subtitle
            });
        };
        show_subtitle(&row);
        row.connect_selected_notify(show_subtitle);
        Self { row, choices }
    }

    pub(super) fn get(&self) -> T {
        value_at(self.choices, self.row.selected())
    }

    fn set(&self, value: T) {
        self.row.set_selected(index_of(self.choices, &value));
    }
}

const SIGN_IN_CHOICES: &[Choice<SignIn>] = &[
    choice(SignIn::Password, "Password", ""),
    choice(
        SignIn::LoginScreen,
        "Remote login screen",
        "Sign in on the remote computer",
    ),
    choice(
        SignIn::Entra,
        "Microsoft Entra ID",
        "Sign in in the browser",
    ),
];

/// `None` is Custom, whose effects come from the switches.
const VISUAL_EFFECTS_CHOICES: &[Choice<Option<VisualEffects>>] = &[
    choice(
        Some(VisualEffects::Automatic),
        "Automatic",
        "Windows picks them for the network",
    ),
    choice(Some(VisualEffects::Full), "Full", "All effects"),
    choice(
        Some(VisualEffects::Balanced),
        "Balanced",
        "No background or animations",
    ),
    choice(
        Some(VisualEffects::Minimal),
        "Minimal",
        "No effects, for slow networks",
    ),
    choice(None, "Custom", "Chosen below"),
];

/// The preset that `visual_effects` selects; `None` for Custom.
fn preset_of(visual_effects: VisualEffects) -> Option<VisualEffects> {
    match visual_effects {
        VisualEffects::Custom(_) => None,
        preset => Some(preset),
    }
}

/// When system shortcuts go to the remote computer.
const SHORTCUT_CHOICES: &[Choice<ShortcutMode>] = &[
    choice(ShortcutMode::Fullscreen, "Only in full screen", ""),
    choice(ShortcutMode::Remote, "Always", ""),
    choice(ShortcutMode::Local, "Never", ""),
];

/// The "Monitors" choice; [`Monitors::Chosen`] without its list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MonitorChoice {
    Single,
    All,
    Chosen,
}

impl MonitorChoice {
    fn of(monitors: &Monitors) -> Self {
        match monitors {
            Monitors::Single => Self::Single,
            Monitors::All => Self::All,
            Monitors::Chosen(_) => Self::Chosen,
        }
    }
}

const MONITOR_CHOICES: &[Choice<MonitorChoice>] = &[
    choice(MonitorChoice::Single, "Single monitor", ""),
    choice(MonitorChoice::All, "All monitors", ""),
    choice(MonitorChoice::Chosen, "Chosen monitors", ""),
];

/// Bounds of the "Keep trying for" spin row, in minutes.
const MIN_MINUTES: f64 = 1.0;
const MAX_MINUTES: f64 = Reconnect::MAX_MINUTES as f64;

/// The "Keep trying for" spin value as whole minutes within the allowed range.
fn minutes_from(value: f64) -> u32 {
    value.round().clamp(MIN_MINUTES, MAX_MINUTES) as u32
}

/// Runs `changed` whenever a row under `root` changes: every entry, switch, combo and spin row,
/// found by walking the widget tree, so a new row on the form is tracked without being listed.
fn watch_rows(root: &gtk::Widget, changed: &Rc<dyn Fn()>) {
    let mut child = root.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Some(row) = widget.downcast_ref::<adw::EntryRow>() {
            let changed = Rc::clone(changed);
            row.connect_changed(move |_| changed());
        } else if let Some(row) = widget.downcast_ref::<adw::SwitchRow>() {
            let changed = Rc::clone(changed);
            row.connect_active_notify(move |_| changed());
        } else if let Some(row) = widget.downcast_ref::<adw::ComboRow>() {
            let changed = Rc::clone(changed);
            row.connect_selected_notify(move |_| changed());
        } else if let Some(row) = widget.downcast_ref::<adw::SpinRow>() {
            let changed = Rc::clone(changed);
            row.connect_value_notify(move |_| changed());
        } else {
            watch_rows(&widget, changed);
        }
    }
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
        let Effects {
            wallpaper,
            font_smoothing,
            desktop_composition,
            full_window_drag,
            menu_animations,
            themes,
            cursor_shadow,
        } = *effects;
        self.wallpaper.set_active(wallpaper);
        self.font_smoothing.set_active(font_smoothing);
        self.desktop_composition.set_active(desktop_composition);
        self.full_window_drag.set_active(full_window_drag);
        self.menu_animations.set_active(menu_animations);
        self.themes.set_active(themes);
        self.cursor_shadow.set_active(cursor_shadow);
    }
}

pub(super) struct GeneralRows {
    pub(super) host: adw::EntryRow,
    pub(super) name: adw::EntryRow,
    pub(super) sign_in: ChoiceRow<SignIn>,
    pub(super) username: adw::EntryRow,
    /// Shown only for Microsoft Entra ID.
    pub(super) stay_signed_in: adw::SwitchRow,
    /// Shown only while the keyring holds the password or sign-in the sign-in choice uses.
    pub(super) saved_secret: adw::ActionRow,
    pub(super) forget_secret: gtk::Button,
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

    let sign_in = ChoiceRow::new("Sign in with", "", SIGN_IN_CHOICES, SignIn::default());
    let username = adw::EntryRow::builder().title("Username").build();
    let stay_signed_in = adw::SwitchRow::builder()
        .title("Stay signed in")
        .subtitle(
            "Keep the sign-in in the system keyring, so the next connection skips the browser",
        )
        .visible(false)
        .build();
    let forget_secret = gtk::Button::builder()
        .label("Forget")
        .valign(gtk::Align::Center)
        .build();
    let saved_secret = adw::ActionRow::builder()
        .subtitle("Stored in the system keyring")
        .visible(false)
        .build();
    saved_secret.add_suffix(&forget_secret);
    let sign_in_group = adw::PreferencesGroup::builder().title("Sign in").build();
    sign_in_group.add(&sign_in.row);
    sign_in_group.add(&username);
    sign_in_group.add(&stay_signed_in);
    sign_in_group.add(&saved_secret);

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
            stay_signed_in,
            saved_secret,
            forget_secret,
            delete_group,
            delete,
        },
        page,
    )
}

/// The rows of the Display page.
pub(super) struct DisplayRows {
    pub(super) monitors: ChoiceRow<MonitorChoice>,
    pub(super) fullscreen: adw::SwitchRow,
    /// The monitors to choose from, shown only for "Chosen monitors".
    chosen_group: adw::PreferencesGroup,
    /// One switch per monitor in `chosen_group`, with its connector name.
    chosen_rows: RefCell<Vec<(String, adw::SwitchRow)>>,
    /// Runs when a monitor switch changes; set by `track_changes`.
    chosen_changed: RefCell<Option<Rc<dyn Fn()>>>,
    pub(super) visual_effects: ChoiceRow<Option<VisualEffects>>,
    pub(super) effects: EffectRows,
    /// The effect switches, shown only for Custom.
    pub(super) effects_group: adw::PreferencesGroup,
}

/// Monitors and visual effects; the monitor switches show only for "Chosen monitors", the effect
/// switches only for Custom.
pub(super) fn display_page() -> (DisplayRows, gtk::ScrolledWindow) {
    let monitors = ChoiceRow::new("Monitors", "", MONITOR_CHOICES, MonitorChoice::Single);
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
    let visual_effects = ChoiceRow::new(
        "Visual effects",
        "",
        VISUAL_EFFECTS_CHOICES,
        preset_of(initial),
    );
    let group = adw::PreferencesGroup::new();
    group.add(&monitors.row);
    group.add(&fullscreen);
    group.add(&visual_effects.row);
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
    pub(super) udp: adw::SwitchRow,
    pub(super) microphone: DeviceRows,
    pub(super) camera: DeviceRows,
    pub(super) folders: Rc<FolderRows>,
    pub(super) shortcuts: ChoiceRow<ShortcutMode>,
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
    let udp = adw::SwitchRow::builder()
        .title("UDP transport")
        .subtitle("Use UDP when the server offers it, falling back to TCP")
        .active(Profile::default().udp)
        .build();
    let transport_group = adw::PreferencesGroup::builder().title("Connection").build();
    transport_group.add(&udp);
    let microphone = DeviceRows::new(DeviceKind::Microphone);
    let camera = DeviceRows::new(DeviceKind::Camera);
    let devices_group = adw::PreferencesGroup::builder()
        .title("Microphone and camera")
        .build();
    microphone.add_to(&devices_group);
    camera.add_to(&devices_group);
    let folders = FolderRows::new();

    let shortcuts = ChoiceRow::new(
        "Send system shortcuts",
        "Super, Alt+Tab and similar keys",
        SHORTCUT_CHOICES,
        ShortcutMode::default(),
    );
    let prevent_lock = adw::SwitchRow::builder()
        .title("Prevent screen lock")
        .subtitle("Keep the remote computer from locking or showing you as away while idle")
        .build();
    let input_group = adw::PreferencesGroup::builder().title("Input").build();
    input_group.add(&shortcuts.row);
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
        &transport_group,
        &devices_group,
        &folders.group,
        &input_group,
        &reconnect_group,
    ]);
    let rows = AdvancedRows {
        clipboard,
        audio,
        udp,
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
        let changed: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(this) = weak.upgrade() {
                this.update_save_state();
            }
        });
        watch_rows(self.tabs.upcast_ref(), &changed);
        // Rows added later have their own hooks.
        *self.display.chosen_changed.borrow_mut() = Some(Rc::clone(&changed));
        self.advanced.folders.set_changed(changed);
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
        // Every field, so a new one doesn't compile until the form shows it.
        let Profile {
            name,
            host,
            username,
            sign_in,
            monitors,
            fullscreen,
            visual_effects,
            clipboard,
            audio,
            udp,
            microphone,
            microphone_device,
            camera,
            camera_device,
            shortcuts,
            reconnect,
            prevent_lock,
            shared_folders,
            stay_signed_in,
            // Read from the saved connection: see `saved_secret`.
            password_saved: _,
            sign_in_saved: _,
        } = profile;
        self.general.name.set_text(name);
        self.general.host.set_text(host);
        self.general.username.set_text(username);
        self.general.sign_in.set(*sign_in);
        self.general.stay_signed_in.set_active(*stay_signed_in);
        self.update_sign_in_rows();
        self.show_monitors(monitors);
        self.display.fullscreen.set_active(*fullscreen);
        self.show_visual_effects(*visual_effects);
        self.advanced.clipboard.set_active(*clipboard);
        self.advanced.audio.set_active(*audio);
        self.advanced.udp.set_active(*udp);
        self.advanced
            .microphone
            .show(*microphone, microphone_device);
        self.advanced.camera.show(*camera, camera_device);
        self.advanced.folders.show(shared_folders);
        self.advanced.prevent_lock.set_active(*prevent_lock);
        self.advanced.shortcuts.set(*shortcuts);
        self.advanced.reconnect.set_active(reconnect.enabled);
        self.advanced
            .minutes
            .set_value(f64::from(reconnect.minutes));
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
                group.add(&row);
                (connector, row)
            })
            .collect();
        *self.display.chosen_rows.borrow_mut() = rows;
        if let Some(changed) = &changed {
            watch_rows(group.upcast_ref(), changed);
        }

        let choice = MonitorChoice::of(monitors);
        self.display.monitors.set(choice);
        group.set_visible(choice == MonitorChoice::Chosen);
    }

    /// The "Monitors" choice; "Chosen monitors" with none switched on is a single monitor.
    fn read_monitors(&self) -> Monitors {
        match self.display.monitors.get() {
            MonitorChoice::Single => Monitors::Single,
            MonitorChoice::All => Monitors::All,
            MonitorChoice::Chosen => Monitors::chosen(
                self.display
                    .chosen_rows
                    .borrow()
                    .iter()
                    .filter(|(_, row)| row.is_active())
                    .map(|(connector, _)| connector),
            ),
        }
    }

    /// Selects `visual_effects` in the list; for Custom, also sets the switches.
    fn show_visual_effects(&self, visual_effects: VisualEffects) {
        self.display.visual_effects.set(preset_of(visual_effects));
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
            sign_in: self.general.sign_in.get(),
            monitors: self.read_monitors(),
            fullscreen: self.display.fullscreen.is_active(),
            visual_effects: self
                .display
                .visual_effects
                .get()
                .unwrap_or_else(|| VisualEffects::Custom(self.display.effects.read())),
            clipboard: self.advanced.clipboard.is_active(),
            audio: self.advanced.audio.is_active(),
            udp: self.advanced.udp.is_active(),
            microphone,
            microphone_device,
            camera,
            camera_device,
            shortcuts: self.advanced.shortcuts.get(),
            reconnect: Reconnect {
                enabled: self.advanced.reconnect.is_active(),
                minutes: minutes_from(self.advanced.minutes.value()),
            },
            prevent_lock: self.advanced.prevent_lock.is_active(),
            shared_folders: self.advanced.folders.read(),
            password_saved: self.secret_saved(Secret::Password),
            stay_signed_in: self.general.stay_signed_in.is_active(),
            sign_in_saved: self.secret_saved(Secret::EntraSignIn),
        }
    }

    /// Shows the rows the sign-in choice uses: the user name (optional for Entra, where it suggests
    /// the account), "Stay signed in" for Entra, and the saved password or sign-in.
    pub(super) fn update_sign_in_rows(&self) {
        let sign_in = self.general.sign_in.get();
        self.general.username.set_visible(sign_in.uses_username());
        self.general
            .stay_signed_in
            .set_visible(sign_in == SignIn::Entra);
        let saved = self.saved_secret();
        self.general.saved_secret.set_visible(saved.is_some());
        if let Some(secret) = saved {
            let title = format!("Saved {}", secret.noun());
            self.general.saved_secret.set_title(&title);
        }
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
        let mut profile = self.read_profile();
        // A sign-in the new settings don't keep is forgotten.
        let forget_sign_in = profile.sign_in_saved && !profile.keeps_sign_in();
        if forget_sign_in {
            profile.sign_in_saved = false;
        }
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
        if forget_sign_in {
            let id = id.clone();
            glib::spawn_future_local(async move {
                if let Err(error) = secrets::forget(Secret::EntraSignIn, &id).await {
                    tracing::warn!(%error, "removing a saved sign-in failed");
                }
            });
        }
        *self.editing.borrow_mut() = Some(Saved { id, profile });
        self.refresh_list();
        self.nav.pop_to_tag(LIST_TAG);
    }

    /// Asks, then deletes `saved` with its saved password and sign-in, and returns to the list.
    pub(super) fn confirm_delete(self: &Rc<Self>, saved: Saved) {
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let confirmed = confirm_destructive(
                &this.window,
                &format!("Delete {}?", saved.profile.name),
                "The connection and its saved password or sign-in are removed.",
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
            for secret in [Secret::Password, Secret::EntraSignIn] {
                if let Err(error) = secrets::forget(secret, &saved.id).await {
                    tracing::warn!(%error, ?secret, "removing a saved secret failed");
                }
            }
        });
    }

    /// Shows the rows the sign-in choice uses, and the effect switches only for Custom. Every other
    /// visual effects choice sets the switches to its own effects, so switching to Custom starts
    /// from the choice made before.
    pub(super) fn connect_choice_signals(self: &Rc<Self>) {
        self.general
            .sign_in
            .row
            .connect_selected_notify(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| this.update_sign_in_rows()
            ));
        // Choosing "Chosen monitors" with none on starts from the first (primary) one.
        self.display
            .monitors
            .row
            .connect_selected_notify(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    let chosen = this.display.monitors.get() == MonitorChoice::Chosen;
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
            .row
            .connect_selected_notify(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| {
                    let preset = this.display.visual_effects.get();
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

    /// Every value of `table` selects its own entry.
    fn round_trips<T: Copy + PartialEq + std::fmt::Debug>(table: &[Choice<T>]) {
        for (index, choice) in table.iter().enumerate() {
            assert_eq!(index_of(table, &choice.value), index as u32);
            assert_eq!(value_at(table, index as u32), choice.value);
        }
    }

    #[test]
    fn choice_tables_round_trip() {
        round_trips(SIGN_IN_CHOICES);
        round_trips(VISUAL_EFFECTS_CHOICES);
        round_trips(SHORTCUT_CHOICES);
        round_trips(MONITOR_CHOICES);
    }

    #[test]
    fn unknown_values_and_indices_fall_back_to_the_first_choice() {
        assert_eq!(index_of(MONITOR_CHOICES, &MonitorChoice::Chosen), 2);
        assert_eq!(value_at(SHORTCUT_CHOICES, 99), ShortcutMode::Fullscreen);
    }

    #[test]
    fn custom_effects_select_the_custom_entry() {
        let custom = preset_of(VisualEffects::Custom(Effects::MINIMAL));
        let index = index_of(VISUAL_EFFECTS_CHOICES, &custom);
        assert_eq!(VISUAL_EFFECTS_CHOICES[index as usize].label, "Custom");
        assert_eq!(
            preset_of(VisualEffects::Balanced),
            Some(VisualEffects::Balanced)
        );
    }

    #[test]
    fn minutes_stay_in_range() {
        assert_eq!(minutes_from(0.0), 1);
        assert_eq!(minutes_from(4.6), 5);
        assert_eq!(minutes_from(99.0), 60);
    }
}
