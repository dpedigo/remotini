//! Microphone and camera pickers shared by the connect form and the session header: the entries
//! to offer for a device kind, and following the list of attached devices.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::capture::{Capture, DeviceChoice, DeviceKind, DeviceList};

/// The first entry of every device list.
pub const SYSTEM_DEFAULT: &str = "System default";

/// The devices attached now; empty when PipeWire can't be reached.
pub fn current_devices() -> DeviceList {
    Capture::shared()
        .map(|capture| capture.devices())
        .unwrap_or_default()
}

/// What to list for `kind`: the system default, each attached device, and `selected` last when it
/// names a device that isn't attached (so it isn't lost by saving).
pub fn entries(
    kind: DeviceKind,
    devices: &DeviceList,
    selected: &DeviceChoice,
) -> Vec<(DeviceChoice, String)> {
    let mut entries = vec![(DeviceChoice::Default, SYSTEM_DEFAULT.to_owned())];
    entries.extend(
        devices
            .devices(kind)
            .iter()
            .map(|device| (DeviceChoice::Device(device.id.clone()), device.name.clone())),
    );
    if !entries.iter().any(|(choice, _)| choice == selected)
        && let DeviceChoice::Device(id) = selected
    {
        entries.push((selected.clone(), format!("{id} (not connected)")));
    }
    entries
}

/// Calls `on_change` with `widget` after every change of the attached devices, until `widget` is
/// destroyed. Does nothing when PipeWire can't be reached.
pub fn watch_devices<W: IsA<gtk::Widget>>(widget: &W, on_change: impl Fn(&W) + 'static) {
    let Some(capture) = Capture::shared() else {
        return;
    };
    let changes = capture.watch();
    // Closing the channel ends the task and unsubscribes from the device list.
    widget.connect_destroy({
        let changes = changes.clone();
        move |_| {
            changes.close();
        }
    });
    let weak = widget.downgrade();
    glib::spawn_future_local(async move {
        while changes.recv().await.is_ok() {
            let Some(widget) = weak.upgrade() else {
                break;
            };
            on_change(&widget);
        }
    });
}

fn selected_choice(row: &adw::ComboRow, choices: &RefCell<Vec<DeviceChoice>>) -> DeviceChoice {
    choices
        .borrow()
        .get(row.selected() as usize)
        .cloned()
        .unwrap_or_default()
}

/// Lists the attached devices in `row` and selects `selected`.
fn refresh_combo(
    row: &adw::ComboRow,
    kind: DeviceKind,
    choices: &RefCell<Vec<DeviceChoice>>,
    selected: &DeviceChoice,
) {
    let entries = entries(kind, &current_devices(), selected);
    let labels: Vec<&str> = entries.iter().map(|(_, label)| label.as_str()).collect();
    let index = entries
        .iter()
        .position(|(choice, _)| choice == selected)
        .unwrap_or(0);
    *choices.borrow_mut() = entries.iter().map(|(choice, _)| choice.clone()).collect();
    row.set_model(Some(&gtk::StringList::new(&labels)));
    row.set_selected(u32::try_from(index).unwrap_or(0));
}

/// The form rows of one device kind: whether to offer it, and which device.
#[derive(Clone)]
pub struct DeviceRows {
    pub switch: adw::SwitchRow,
    pub device: adw::ComboRow,
    kind: DeviceKind,
    choices: Rc<RefCell<Vec<DeviceChoice>>>,
}

impl DeviceRows {
    pub fn new(kind: DeviceKind) -> Self {
        let switch = adw::SwitchRow::builder()
            .title(kind.title())
            .subtitle("Offered to the remote computer, off until turned on in the session")
            .build();
        let device = adw::ComboRow::builder()
            .title(format!("{} device", kind.title()))
            .build();
        switch
            .bind_property("active", &device, "sensitive")
            .sync_create()
            .build();
        let rows = Self {
            switch,
            device,
            kind,
            choices: Rc::default(),
        };
        refresh_combo(&rows.device, kind, &rows.choices, &DeviceChoice::Default);
        // Follows the devices as they come and go, keeping the selection.
        // The closure must not own the row, or the row would never be destroyed.
        let choices = Rc::clone(&rows.choices);
        watch_devices(&rows.device, move |row| {
            let selected = selected_choice(row, &choices);
            refresh_combo(row, kind, &choices, &selected);
        });
        rows
    }

    pub fn choice(&self) -> DeviceChoice {
        selected_choice(&self.device, &self.choices)
    }

    pub fn show(&self, enabled: bool, device: &DeviceChoice) {
        self.switch.set_active(enabled);
        refresh_combo(&self.device, self.kind, &self.choices, device);
    }

    pub fn read(&self) -> (bool, DeviceChoice) {
        (self.switch.is_active(), self.choice())
    }

    pub fn add_to(&self, group: &adw::PreferencesGroup) {
        group.add(&self.switch);
        group.add(&self.device);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Device;

    fn devices() -> DeviceList {
        DeviceList {
            microphones: vec![Device {
                id: "usb-mic".into(),
                name: "USB Mic".into(),
            }],
            ..DeviceList::default()
        }
    }

    #[test]
    fn lists_default_then_devices() {
        let list = entries(DeviceKind::Microphone, &devices(), &DeviceChoice::Default);
        let labels: Vec<_> = list.iter().map(|(_, label)| label.as_str()).collect();
        assert_eq!(labels, [SYSTEM_DEFAULT, "USB Mic"]);
        assert!(entries(DeviceKind::Camera, &devices(), &DeviceChoice::Default).len() == 1);
    }

    #[test]
    fn keeps_a_device_that_is_not_attached() {
        let gone = DeviceChoice::Device("old-mic".into());
        let list = entries(DeviceKind::Microphone, &devices(), &gone);
        assert_eq!(list.last().unwrap().0, gone);
        assert_eq!(list.last().unwrap().1, "old-mic (not connected)");
        let attached = DeviceChoice::Device("usb-mic".into());
        assert_eq!(
            entries(DeviceKind::Microphone, &devices(), &attached).len(),
            2
        );
    }
}
