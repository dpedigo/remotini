//! Input controllers for [`DesktopView`]: keyboard, pointer, scroll and focus.

use std::cell::Cell;
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use gtk::{gdk, gio};
use ironrdp::input::{MouseButton, MousePosition, Operation, WheelRotations};

use super::keymap::{KEY_PAUSE, evdev_to_scancode};
use super::view::DesktopView;
use crate::session::SessionCommand;

/// Offset between GDK hardware keycodes (X11/XKB) and evdev codes.
const EVDEV_KEYCODE_OFFSET: u32 = 8;
/// RDP wheel units per notch of a discrete wheel.
const UNITS_PER_WHEEL_NOTCH: f64 = 120.0;
/// RDP wheel units per surface pixel of smooth scrolling (50 px is roughly one notch).
const UNITS_PER_SMOOTH_PIXEL: f64 = UNITS_PER_WHEEL_NOTCH / 50.0;

pub(super) fn install(view: &DesktopView) {
    install_keyboard(view);
    install_buttons(view);
    install_motion(view);
    install_scroll(view);
    install_focus(view);
}

/// Runs `f` with the view if it is still alive.
fn with_view<T>(
    weak: &glib::WeakRef<DesktopView>,
    default: T,
    f: impl FnOnce(&DesktopView) -> T,
) -> T {
    weak.upgrade().map_or(default, |view| f(&view))
}

fn install_keyboard(view: &DesktopView) {
    let controller = gtk::EventControllerKey::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);

    let weak = view.downgrade();
    controller.connect_key_pressed(move |_, keyval, keycode, state| {
        with_view(&weak, glib::Propagation::Proceed, |view| {
            on_key_pressed(view, keyval, keycode, state)
        })
    });
    let weak = view.downgrade();
    controller.connect_key_released(move |_, _, keycode, _| {
        with_view(&weak, (), |view| on_key_released(view, keycode));
    });
    view.add_controller(controller);
}

/// The window action (a detailed name) a local Ctrl+Alt chord runs instead of sending it to the
/// server: Ctrl+Alt+Enter toggles fullscreen, Ctrl+Alt+Home hands the keyboard back to the
/// desktop and minimizes the session windows, and Ctrl+Alt+End sends Ctrl+Alt+Del, as in mstsc.
/// The actions are installed by the session controller.
fn chord_action(keyval: gdk::Key, state: gdk::ModifierType) -> Option<&'static str> {
    if !state.contains(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK) {
        return None;
    }
    match keyval {
        gdk::Key::Return | gdk::Key::KP_Enter => Some("win.toggle-all-fullscreen"),
        gdk::Key::Home | gdk::Key::KP_Home => Some("win.minimize-all"),
        gdk::Key::End | gdk::Key::KP_End => Some("win.send-keys::ctrl-alt-del"),
        _ => None,
    }
}

fn on_key_pressed(
    view: &DesktopView,
    keyval: gdk::Key,
    keycode: u32,
    state: gdk::ModifierType,
) -> glib::Propagation {
    if let Some(action) = chord_action(keyval, state) {
        // Auto-repeat of the chord must not run it again.
        if !view.is_swallowed_key(keycode) {
            view.swallow_key(keycode);
            // Ctrl and Alt were already forwarded; release them remotely so they do not stay stuck.
            view.send(SessionCommand::ReleaseAll);
            match gio::Action::parse_detailed_name(action) {
                Ok((name, target)) => {
                    let _ = view.activate_action(&name, target.as_ref());
                }
                Err(error) => tracing::warn!(action, %error, "invalid chord action"),
            }
        }
        return glib::Propagation::Stop;
    }
    if keycode.checked_sub(EVDEV_KEYCODE_OFFSET) == Some(KEY_PAUSE) {
        // The sequence presses and releases it, so its release is swallowed. Pause doesn't
        // auto-repeat on a real keyboard, so neither does it here.
        if !view.is_swallowed_key(keycode) {
            view.swallow_key(keycode);
            view.send(SessionCommand::Pause);
        }
        return glib::Propagation::Stop;
    }
    // Repeated presses are forwarded as presses, like a real keyboard would.
    send_key(view, keycode, Operation::KeyPressed);
    glib::Propagation::Stop
}

fn on_key_released(view: &DesktopView, keycode: u32) {
    if !view.take_swallowed_key(keycode) {
        send_key(view, keycode, Operation::KeyReleased);
    }
}

/// Translates a GDK keycode and sends it; unmapped keys are ignored.
fn send_key(
    view: &DesktopView,
    keycode: u32,
    operation: fn(ironrdp::input::Scancode) -> Operation,
) {
    let scancode = keycode
        .checked_sub(EVDEV_KEYCODE_OFFSET)
        .and_then(evdev_to_scancode);
    if let Some(scancode) = scancode {
        view.send(SessionCommand::Input(vec![operation(scancode)]));
    }
}

/// The GDK buttons forwarded to the server, and what they are there.
const FORWARDED_BUTTONS: [(u32, MouseButton); 5] = [
    (gdk::BUTTON_PRIMARY, MouseButton::Left),
    (gdk::BUTTON_MIDDLE, MouseButton::Middle),
    (gdk::BUTTON_SECONDARY, MouseButton::Right),
    (8, MouseButton::X1),
    (9, MouseButton::X2),
];

/// The operation that moves the remote pointer to a widget position, if it maps onto the desktop.
fn move_operation(view: &DesktopView, x: f64, y: f64) -> Option<Operation> {
    let (x, y) = view.desktop_point(x, y)?;
    Some(Operation::MouseMove(MousePosition { x, y }))
}

fn send_button(view: &DesktopView, button: MouseButton, x: f64, y: f64, pressed: bool) {
    // Move first so the click lands where the pointer is, even without a preceding motion event.
    let mut operations: Vec<_> = move_operation(view, x, y).into_iter().collect();
    operations.push(if pressed {
        Operation::MouseButtonPressed(button)
    } else {
        Operation::MouseButtonReleased(button)
    });
    view.send(SessionCommand::Input(operations));
}

/// One click gesture per button. A single gesture for every button (`set_button(0)`) follows one
/// button at a time: GTK resets it and drops the press when another button goes down meanwhile, so
/// a right click during a held left button would never reach the server.
fn install_buttons(view: &DesktopView) {
    for (gdk_button, button) in FORWARDED_BUTTONS {
        let gesture = gtk::GestureClick::new();
        gesture.set_button(gdk_button);

        let weak = view.downgrade();
        gesture.connect_pressed(move |_, _, x, y| {
            with_view(&weak, (), |view| {
                view.grab_focus();
                send_button(view, button, x, y, true);
            });
        });
        let weak = view.downgrade();
        gesture.connect_released(move |_, _, x, y| {
            with_view(&weak, (), |view| send_button(view, button, x, y, false));
        });
        // Another button going down resets this gesture, so the release of a press it saw arrives
        // as unpaired. Every idle gesture sees every release: each forwards only its own button.
        let weak = view.downgrade();
        gesture.connect_unpaired_release(move |_, x, y, released, _| {
            if released == gdk_button {
                with_view(&weak, (), |view| send_button(view, button, x, y, false));
            }
        });
        view.add_controller(gesture);
    }
}

fn install_motion(view: &DesktopView) {
    let controller = gtk::EventControllerMotion::new();
    let weak = view.downgrade();
    // Several events can map to one desktop pixel (a scaled-down desktop, a high-rate mouse).
    let last = Cell::new(None);
    controller.connect_motion(move |_, x, y| {
        with_view(&weak, (), |view| {
            let Some(point) = view.desktop_point(x, y) else {
                return;
            };
            if last.replace(Some(point)) != Some(point) {
                let (x, y) = point;
                view.send(SessionCommand::Input(vec![Operation::MouseMove(
                    MousePosition { x, y },
                )]));
            }
        });
    });
    view.add_controller(controller);
}

fn install_scroll(view: &DesktopView) {
    let controller = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    // Fractional units left over between events (smooth scrolling, high-resolution wheels).
    let remainder = Rc::new(Cell::new((0.0_f64, 0.0_f64)));
    let weak = view.downgrade();
    controller.connect_scroll(move |controller, dx, dy| {
        with_view(&weak, glib::Propagation::Proceed, |view| {
            let per_delta = match controller.unit() {
                gdk::ScrollUnit::Wheel => UNITS_PER_WHEEL_NOTCH,
                _ => UNITS_PER_SMOOTH_PIXEL,
            };
            // GTK: positive dy scrolls down, positive dx right. RDP: positive vertical is up, positive horizontal right.
            let (rest_x, rest_y) = remainder.get();
            let (units_x, rest_x) = take_whole_units(rest_x + dx * per_delta);
            let (units_y, rest_y) = take_whole_units(rest_y - dy * per_delta);
            remainder.set((rest_x, rest_y));
            let operations: Vec<_> = wheel_rotations(false, units_x)
                .chain(wheel_rotations(true, units_y))
                .collect();
            if !operations.is_empty() {
                view.send(SessionCommand::Input(operations));
            }
            glib::Propagation::Stop
        })
    });
    view.add_controller(controller);
}

/// The most wheel units one RDP pointer event carries in each direction (a 9-bit signed field).
const MAX_UNITS_PER_EVENT: i16 = 255;

/// `units` as wheel events of at most [`MAX_UNITS_PER_EVENT`] each; IronRDP clamps a larger
/// value, which would lose distance on a fast scroll or a raised scroll speed.
fn wheel_rotations(is_vertical: bool, units: i16) -> impl Iterator<Item = Operation> {
    let mut left = units;
    std::iter::from_fn(move || {
        if left == 0 {
            return None;
        }
        let rotation_units = left.clamp(-MAX_UNITS_PER_EVENT, MAX_UNITS_PER_EVENT);
        left -= rotation_units;
        Some(Operation::WheelRotations(WheelRotations {
            is_vertical,
            rotation_units,
        }))
    })
}

/// Splits `value` into whole wheel units (saturating to `i16`) and the fractional remainder.
fn take_whole_units(value: f64) -> (i16, f64) {
    let whole = value.trunc();
    // Truncation is intended: the value is clamped to the i16 range first.
    (
        whole.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
        value - whole,
    )
}

fn install_focus(view: &DesktopView) {
    let controller = gtk::EventControllerFocus::new();
    let weak = view.downgrade();
    controller.connect_enter(move |_| {
        with_view(&weak, (), |view| {
            view.set_focused(true);
            view.sync_lock_keys();
        });
    });
    let weak = view.downgrade();
    controller.connect_leave(move |_| {
        with_view(&weak, (), |view| {
            view.set_focused(false);
            view.send(SessionCommand::ReleaseAll);
        });
    });
    view.add_controller(controller);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(operations: impl Iterator<Item = Operation>) -> Vec<i16> {
        operations
            .map(|operation| match operation {
                Operation::WheelRotations(rotations) => rotations.rotation_units,
                other => panic!("unexpected {other:?}"),
            })
            .collect()
    }

    #[test]
    fn large_wheel_deltas_are_split_without_loss() {
        assert_eq!(units(wheel_rotations(true, 0)), Vec::<i16>::new());
        assert_eq!(units(wheel_rotations(true, 120)), [120]);
        assert_eq!(units(wheel_rotations(true, 600)), [255, 255, 90]);
        assert_eq!(units(wheel_rotations(false, -360)), [-255, -105]);
        let all = units(wheel_rotations(true, i16::MIN));
        assert_eq!(
            all.iter().map(|&u| i32::from(u)).sum::<i32>(),
            i32::from(i16::MIN)
        );
    }

    #[test]
    fn whole_units_keep_the_fraction() {
        let (units, rest) = take_whole_units(2.5);
        assert_eq!(units, 2);
        assert!((rest - 0.5).abs() < f64::EPSILON);
        assert_eq!(take_whole_units(-240.0).0, -240);
        assert_eq!(take_whole_units(1.0e9).0, i16::MAX);
    }
}
