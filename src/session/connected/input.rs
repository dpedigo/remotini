//! Input to the server: keys, pointer, lock keys, key combinations, and the idle nudge that keeps
//! the remote session from locking.

use std::time::Duration;

use anyhow::Context as _;
use ironrdp::input::{Database, Operation, Scancode, synchronize_event};
use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp::pdu::input::mouse::{MousePdu, PointerFlags};
use tokio::time::Instant;

use super::{Flow, Session};
use crate::session::KeyCombo;

/// How long without input before `prevent_lock` nudges the pointer. Under a minute, the shortest
/// lock and screen-saver timeout Windows offers.
pub(in crate::session) const IDLE_NUDGE_AFTER: Duration = Duration::from_secs(50);

/// Keys that key combinations and Pause press.
const SCANCODE_LCTRL: Scancode = Scancode::from_u8(false, 0x1D);
const SCANCODE_RCTRL: Scancode = Scancode::from_u8(true, 0x1D);
const SCANCODE_LALT: Scancode = Scancode::from_u8(false, 0x38);
const SCANCODE_DELETE: Scancode = Scancode::from_u8(true, 0x53);
const SCANCODE_LSHIFT: Scancode = Scancode::from_u8(false, 0x2A);
const SCANCODE_ESC: Scancode = Scancode::from_u8(false, 0x01);
const SCANCODE_TAB: Scancode = Scancode::from_u8(false, 0x0F);
const SCANCODE_LWIN: Scancode = Scancode::from_u8(true, 0x5B);
const SCANCODE_PRINT_SCREEN: Scancode = Scancode::from_u8(true, 0x37);

/// Keeps the remote session from locking or going idle (`prevent_lock`).
pub(super) struct IdleNudge {
    enabled: bool,
    /// When input was last sent, by the user or by a nudge.
    last_input: Instant,
    /// Whether the pointer was ever moved, so its position is where the server's pointer is.
    pointer_placed: bool,
}

impl IdleNudge {
    pub(super) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last_input: Instant::now(),
            pointer_placed: false,
        }
    }

    /// When to nudge next, if nudging is on and the pointer position is known.
    pub(super) fn deadline(&self) -> Option<Instant> {
        (self.enabled && self.pointer_placed).then(|| self.last_input + IDLE_NUDGE_AFTER)
    }
}

/// Applies `operations` to `input`. A press of a key already down is an auto-repeat: a keyboard
/// repeats the key-down alone, and Windows expects that (repeated `WM_KEYDOWN`, one `WM_KEYUP`).
/// `Database::apply` would send a release before it, so it is sent directly.
fn input_events(input: &mut Database, operations: Vec<Operation>) -> Vec<FastPathInputEvent> {
    let mut events = Vec::new();
    for operation in operations {
        match operation {
            Operation::KeyPressed(scancode) if input.is_key_pressed(scancode) => {
                events.push(key_event(scancode, KeyboardFlags::empty()));
            }
            operation => events.extend(input.apply([operation])),
        }
    }
    events
}

fn key_event(scancode: Scancode, flags: KeyboardFlags) -> FastPathInputEvent {
    let (extended, code) = scancode.as_u8();
    let flags = if extended {
        flags | KeyboardFlags::EXTENDED
    } else {
        flags
    };
    FastPathInputEvent::KeyboardEvent(flags, code)
}

/// Pause as MS-RDPBCGR prescribes: Ctrl (`0x1D`, with `EXTENDED1`) down, NumLock (`0x45`) down,
/// Ctrl up, NumLock up. With Ctrl held, the key is Break (`E0 46`) instead. The sequence leaves
/// nothing pressed, so it bypasses the input database.
pub(super) fn pause_events(input: &Database) -> Vec<FastPathInputEvent> {
    let ctrl_held = [SCANCODE_LCTRL, SCANCODE_RCTRL]
        .into_iter()
        .any(|ctrl| input.is_key_pressed(ctrl));
    if ctrl_held {
        let brk = Scancode::from_u8(true, 0x46);
        return vec![
            key_event(brk, KeyboardFlags::empty()),
            key_event(brk, KeyboardFlags::RELEASE),
        ];
    }
    vec![
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1, 0x1D),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x45),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE, 0x1D),
        FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x45),
    ]
}

/// `combo` as one batch: its keys pressed in order, then released in reverse.
pub(super) fn combo_operations(combo: KeyCombo) -> Vec<Operation> {
    let keys: &[Scancode] = match combo {
        KeyCombo::CtrlAltDel => &[SCANCODE_LCTRL, SCANCODE_LALT, SCANCODE_DELETE],
        KeyCombo::Windows => &[SCANCODE_LWIN],
        KeyCombo::AltTab => &[SCANCODE_LALT, SCANCODE_TAB],
        KeyCombo::CtrlShiftEsc => &[SCANCODE_LCTRL, SCANCODE_LSHIFT, SCANCODE_ESC],
        KeyCombo::PrintScreen => &[SCANCODE_PRINT_SCREEN],
    };
    let presses = keys.iter().map(|&key| Operation::KeyPressed(key));
    let releases = keys.iter().rev().map(|&key| Operation::KeyReleased(key));
    presses.chain(releases).collect()
}

impl Session<'_> {
    pub(super) async fn send_operations(
        &mut self,
        operations: Vec<Operation>,
    ) -> anyhow::Result<Flow> {
        if operations
            .iter()
            .any(|operation| matches!(operation, Operation::MouseMove(_)))
        {
            self.idle.pointer_placed = true;
        }
        let events = input_events(&mut self.input, operations);
        self.send_input(&events).await
    }

    /// Moves the pointer to where it already is: Windows counts it as input, so the idle timer
    /// that locks the session or shows the user as away starts over, and nothing visible happens.
    pub(super) async fn nudge(&mut self) -> anyhow::Result<Flow> {
        tracing::debug!("no input for a while; nudging the pointer to keep the session awake");
        let position = self.input.mouse_position();
        let event = FastPathInputEvent::MouseEvent(MousePdu {
            flags: PointerFlags::MOVE,
            number_of_wheel_rotation_units: 0,
            x_position: position.x,
            y_position: position.y,
        });
        self.send_input(&[event]).await
    }

    pub(super) async fn apply_sync_locks(
        &mut self,
        caps: bool,
        num: bool,
        scroll: bool,
    ) -> anyhow::Result<Flow> {
        let event = synchronize_event(scroll, num, caps, false);
        self.send_input(&[event]).await
    }

    pub(super) async fn send_input(
        &mut self,
        events: &[FastPathInputEvent],
    ) -> anyhow::Result<Flow> {
        if events.is_empty() {
            return Ok(Flow::Continue);
        }
        self.idle.last_input = Instant::now();
        if !self.desktop.fastpath_input {
            tracing::debug!(
                count = events.len(),
                "dropping input: fast-path input not allowed by the server"
            );
            return Ok(Flow::Continue);
        }
        let outputs = self
            .stage
            .process_fastpath_input(&mut self.desktop.image, events)
            .context("Encoding input failed")?;
        self.handle_outputs(outputs).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY_A: Scancode = Scancode::from_u8(false, 0x1E);

    fn key(flags: KeyboardFlags, code: u8) -> FastPathInputEvent {
        FastPathInputEvent::KeyboardEvent(flags, code)
    }

    #[test]
    fn auto_repeat_sends_key_down_only() {
        let mut input = Database::new();
        let pressed = input_events(&mut input, vec![Operation::KeyPressed(KEY_A)]);
        assert_eq!(pressed, [key(KeyboardFlags::empty(), 0x1E)]);
        let repeated = input_events(&mut input, vec![Operation::KeyPressed(KEY_A)]);
        assert_eq!(repeated, [key(KeyboardFlags::empty(), 0x1E)]);
        let released = input_events(&mut input, vec![Operation::KeyReleased(KEY_A)]);
        assert_eq!(released, [key(KeyboardFlags::RELEASE, 0x1E)]);
    }

    #[test]
    fn repeat_of_an_extended_key_keeps_the_flag() {
        let mut input = Database::new();
        input_events(&mut input, vec![Operation::KeyPressed(SCANCODE_DELETE)]);
        let repeated = input_events(&mut input, vec![Operation::KeyPressed(SCANCODE_DELETE)]);
        assert_eq!(repeated, [key(KeyboardFlags::EXTENDED, 0x53)]);
    }

    #[test]
    fn combos_press_in_order_and_release_in_reverse() {
        let mut input = Database::new();
        let events = input_events(&mut input, combo_operations(KeyCombo::CtrlShiftEsc));
        assert_eq!(
            events,
            [
                key(KeyboardFlags::empty(), 0x1D),
                key(KeyboardFlags::empty(), 0x2A),
                key(KeyboardFlags::empty(), 0x01),
                key(KeyboardFlags::RELEASE, 0x01),
                key(KeyboardFlags::RELEASE, 0x2A),
                key(KeyboardFlags::RELEASE, 0x1D),
            ]
        );
    }

    #[test]
    fn pause_sequence() {
        let input = Database::new();
        assert_eq!(
            pause_events(&input),
            [
                key(KeyboardFlags::EXTENDED1, 0x1D),
                key(KeyboardFlags::empty(), 0x45),
                key(KeyboardFlags::EXTENDED1 | KeyboardFlags::RELEASE, 0x1D),
                key(KeyboardFlags::RELEASE, 0x45),
            ]
        );
    }

    #[test]
    fn ctrl_pause_is_break() {
        let mut input = Database::new();
        input_events(&mut input, vec![Operation::KeyPressed(SCANCODE_LCTRL)]);
        assert_eq!(
            pause_events(&input),
            [
                key(KeyboardFlags::EXTENDED, 0x46),
                key(KeyboardFlags::EXTENDED | KeyboardFlags::RELEASE, 0x46),
            ]
        );
    }
}
