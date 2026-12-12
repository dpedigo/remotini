//! The widget that displays one monitor's slice of the remote desktop and captures input for it.

use std::rc::Rc;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;

use super::texture::DesktopTexture;
use crate::profiles::ShortcutMode;
use crate::session::{PointerShape, Rect, SessionCommand, SessionHandle};

/// Which part of the desktop a view shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Slot {
    /// The whole desktop (single-window mode).
    #[default]
    Whole,
    /// One monitor's rectangle of the desktop.
    Rect(Rect),
    /// The server did not provide a rectangle for this window.
    Unavailable,
}

/// A rectangle in floating point: (x, y, width, height).
type Area = (f64, f64, f64, f64);

glib::wrapper! {
    /// Draws its slot of the remote framebuffer letterboxed and forwards input to the session.
    pub struct DesktopView(ObjectSubclass<imp::DesktopView>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl DesktopView {
    pub fn new(texture: Rc<DesktopTexture>) -> Self {
        let view: Self = glib::Object::new();
        // The cell is fresh, so this cannot fail.
        let _ = view.imp().texture.set(texture);
        view
    }

    /// Connects the view to a live session so input is forwarded.
    pub fn attach_session(&self, handle: SessionHandle) {
        *self.imp().handle.borrow_mut() = Some(handle);
        if self.imp().focused.get() {
            self.sync_lock_keys();
        }
    }

    /// Stops forwarding input (the session ended).
    pub fn detach_session(&self) {
        self.imp().handle.take();
    }

    pub fn set_desktop_size(&self, width: u32, height: u32) {
        self.imp().desktop_size.set((width, height));
        self.queue_resize();
    }

    pub fn set_slot(&self, slot: Slot) {
        if self.imp().slot.replace(slot) != slot {
            self.queue_resize();
            self.queue_draw();
        }
    }

    /// Runs `callback` whenever the size, scale or monitor of the view changes.
    pub fn connect_geometry_changed(&self, callback: impl Fn() + 'static) {
        assert!(
            self.imp().geometry_changed.set(Box::new(callback)).is_ok(),
            "geometry callback already connected"
        );
    }

    pub fn reset_cursor(&self) {
        self.set_cursor(None);
    }

    pub fn hide_cursor(&self) {
        self.set_cursor_from_name(Some("none"));
    }

    /// Sends a command to the attached session, if any.
    pub(super) fn send(&self, command: SessionCommand) {
        if let Some(handle) = self.imp().handle.borrow().as_ref() {
            handle.send(command);
        }
    }

    /// Sends the local lock-key state so the remote LEDs match the keyboard.
    pub(super) fn sync_lock_keys(&self) {
        let keyboard = self
            .display()
            .default_seat()
            .and_then(|seat| seat.keyboard());
        if let Some(keyboard) = keyboard {
            self.send(SessionCommand::SyncLocks {
                caps: keyboard.is_caps_locked(),
                num: keyboard.is_num_locked(),
                scroll: keyboard.is_scroll_locked(),
            });
        }
    }

    /// Maps widget coordinates to desktop pixels through this view's slot and letterbox. The result is
    /// clamped to the whole desktop, so a drag that leaves this window continues on the neighbouring one.
    pub(super) fn desktop_point(&self, x: f64, y: f64) -> Option<(u16, u16)> {
        let desktop = self.imp().texture().size()?;
        let slot = self.imp().slot_area(desktop)?;
        let area = letterbox(
            f64::from(self.width()),
            f64::from(self.height()),
            slot.2,
            slot.3,
        );
        Some(map_point(x, y, area, slot, desktop))
    }

    /// Remembers a key whose release must be swallowed because its press was consumed locally.
    pub(super) fn swallow_key(&self, keycode: u32) {
        self.imp().swallowed_key.set(Some(keycode));
    }

    /// True while `keycode` is the locally consumed key (so a repeat must not act again).
    pub(super) fn is_swallowed_key(&self, keycode: u32) -> bool {
        self.imp().swallowed_key.get() == Some(keycode)
    }

    /// Returns true (once) if `keycode` was swallowed on press and so must not be forwarded on release.
    pub(super) fn take_swallowed_key(&self, keycode: u32) -> bool {
        let swallowed = self.is_swallowed_key(keycode);
        if swallowed {
            self.imp().swallowed_key.set(None);
        }
        swallowed
    }

    pub(super) fn set_focused(&self, focused: bool) {
        self.imp().focused.set(focused);
        if !focused {
            self.imp().swallowed_key.set(None);
        }
        self.refresh_shortcut_inhibit();
    }

    /// Sets where compositor shortcuts go and applies it to the current focus and fullscreen state.
    pub fn set_shortcut_mode(&self, mode: ShortcutMode) {
        self.imp().shortcut_mode.set(mode);
        self.refresh_shortcut_inhibit();
    }

    /// Inhibits or restores compositor shortcuts according to the shortcut mode, focus and fullscreen.
    pub fn refresh_shortcut_inhibit(&self) {
        let Some(toplevel) = self.toplevel() else {
            return;
        };
        let fullscreen = self
            .root()
            .and_then(|root| root.downcast::<gtk::Window>().ok())
            .is_some_and(|window| window.is_fullscreen());
        if should_inhibit(
            self.imp().shortcut_mode.get(),
            self.imp().focused.get(),
            fullscreen,
        ) {
            toplevel.inhibit_system_shortcuts(None::<&gdk::Event>);
        } else if toplevel.is_shortcuts_inhibited() {
            toplevel.restore_system_shortcuts();
        }
    }

    /// Gives compositor shortcuts back until the view is next focused in fullscreen.
    pub fn restore_system_shortcuts(&self) {
        if let Some(toplevel) = self.toplevel()
            && toplevel.is_shortcuts_inhibited()
        {
            toplevel.restore_system_shortcuts();
        }
    }

    fn toplevel(&self) -> Option<gdk::Toplevel> {
        self.native()
            .and_then(|native| native.surface())
            .and_then(|surface| surface.downcast::<gdk::Toplevel>().ok())
    }

    /// Display scale, fractional when the compositor provides it.
    pub fn effective_scale(&self) -> f64 {
        self.native()
            .and_then(|native| native.surface())
            .map_or_else(|| f64::from(self.scale_factor()), |surface| surface.scale())
    }

    /// The monitor this view's surface is on, if known.
    pub fn current_monitor(&self) -> Option<gdk::Monitor> {
        let surface = self.native()?.surface()?;
        self.display().monitor_at_surface(&surface)
    }

    fn notify_geometry_changed(&self) {
        if let Some(callback) = self.imp().geometry_changed.get() {
            callback();
        }
    }
}

/// Whether compositor shortcuts should go to the remote computer for a view in this state.
pub(super) fn should_inhibit(mode: ShortcutMode, focused: bool, fullscreen: bool) -> bool {
    focused
        && match mode {
            ShortcutMode::Fullscreen => fullscreen,
            ShortcutMode::Remote => true,
            ShortcutMode::Local => false,
        }
}

/// The server's pointer image as a cursor, sized so it is not magnified on HiDPI displays. One
/// cursor serves every window. `None` for a malformed bitmap.
pub fn pointer_cursor(shape: &PointerShape) -> Option<gdk::Cursor> {
    let (width, height) = (usize::from(shape.width), usize::from(shape.height));
    let Some(pixels) = shape
        .rgba
        .get(..width * height * 4)
        .filter(|p| !p.is_empty())
    else {
        tracing::debug!("ignoring malformed pointer bitmap");
        return None;
    };
    let bytes = glib::Bytes::from(pixels);
    // R8g8b8a8 is straight (non-premultiplied) alpha, which is what RDP pointers carry.
    let texture = gdk::MemoryTexture::new(
        i32::from(shape.width),
        i32::from(shape.height),
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        width * 4,
    );
    let hotspot = (i32::from(shape.hotspot_x), i32::from(shape.hotspot_y));
    Some(scaled_cursor(&texture, hotspot))
}

/// Builds a cursor whose logical size is the bitmap size divided by the scale of the surface it is
/// shown on, asked for each time GTK needs the cursor, so it stays right after a move to a monitor
/// with another scale. The remote desktop has that scale too (the layout follows the window).
fn scaled_cursor(texture: &gdk::MemoryTexture, hotspot: (i32, i32)) -> gdk::Cursor {
    let fallback = gdk::Cursor::from_texture(texture, hotspot.0, hotspot.1, None);
    let callback_texture = texture.clone().upcast::<gdk::Texture>();
    gdk::Cursor::from_callback(
        move |_cursor, _size, scale, width, height, hotspot_x, hotspot_y| {
            let scale = if scale > 0.0 { scale } else { 1.0 };
            let logical = |pixels: i32| (f64::from(pixels) / scale).round() as i32;
            // A size must be at least 1; a hotspot of 0 (the arrow's tip) must stay 0.
            *width = logical(callback_texture.width()).max(1);
            *height = logical(callback_texture.height()).max(1);
            *hotspot_x = logical(hotspot.0);
            *hotspot_y = logical(hotspot.1);
            callback_texture.clone()
        },
        Some(&fallback),
    )
    .unwrap_or(fallback)
}

/// Largest rectangle with the content's aspect ratio centered in the widget: (x, y, width, height).
fn letterbox(widget_w: f64, widget_h: f64, content_w: f64, content_h: f64) -> Area {
    let scale = (widget_w / content_w).min(widget_h / content_h);
    let (width, height) = (content_w * scale, content_h * scale);
    (
        (widget_w - width) / 2.0,
        (widget_h - height) / 2.0,
        width,
        height,
    )
}

/// Maps a widget point inside (or outside) the letterboxed `area`, which shows `slot` of the desktop,
/// to desktop pixels clamped to the whole desktop.
fn map_point(x: f64, y: f64, area: Area, slot: Area, desktop: (u32, u32)) -> (u16, u16) {
    let axis = |position: f64,
                origin: f64,
                extent: f64,
                slot_origin: f64,
                slot_extent: f64,
                pixels: u32|
     -> u16 {
        let fraction = if extent > 0.0 {
            (position - origin) / extent
        } else {
            0.0
        };
        let max_pixel = f64::from(pixels.saturating_sub(1));
        // Truncation is intended: clamped to the valid pixel range first.
        (slot_origin + fraction * slot_extent)
            .floor()
            .clamp(0.0, max_pixel) as u16
    };
    (
        axis(x, area.0, area.2, slot.0, slot.2, desktop.0),
        axis(y, area.1, area.3, slot.1, slot.3, desktop.1),
    )
}

mod imp {
    use std::cell::{Cell, OnceCell, RefCell};
    use std::rc::Rc;

    use gtk::glib;
    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gdk, graphene, gsk};

    use super::{Area, DesktopTexture, SessionHandle, ShortcutMode, Slot, letterbox};

    #[derive(Default)]
    pub struct DesktopView {
        pub texture: OnceCell<Rc<DesktopTexture>>,
        pub slot: Cell<Slot>,
        pub desktop_size: Cell<(u32, u32)>,
        pub handle: RefCell<Option<SessionHandle>>,
        pub focused: Cell<bool>,
        pub shortcut_mode: Cell<ShortcutMode>,
        pub swallowed_key: Cell<Option<u32>>,
        pub geometry_changed: OnceCell<Box<dyn Fn()>>,
    }

    impl DesktopView {
        pub fn texture(&self) -> &DesktopTexture {
            self.texture
                .get()
                .unwrap_or_else(|| unreachable!("the texture is set on construction"))
        }

        /// The slot as a desktop-pixel area; `None` when there is nothing to show or map.
        pub fn slot_area(&self, desktop: (u32, u32)) -> Option<Area> {
            match self.slot.get() {
                Slot::Whole => Some((0.0, 0.0, f64::from(desktop.0), f64::from(desktop.1))),
                Slot::Rect(rect) if rect.width > 0 && rect.height > 0 => Some((
                    f64::from(rect.x),
                    f64::from(rect.y),
                    f64::from(rect.width),
                    f64::from(rect.height),
                )),
                Slot::Rect(_) | Slot::Unavailable => None,
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for DesktopView {
        const NAME: &'static str = "RemotiniDesktopView";
        type Type = super::DesktopView;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("desktop-view");
        }
    }

    impl ObjectImpl for DesktopView {
        fn constructed(&self) {
            self.parent_constructed();
            let view = self.obj();
            view.set_focusable(true);
            view.set_focus_on_click(true);
            view.set_hexpand(true);
            view.set_vexpand(true);
            crate::ui::remote::input::install(&view);
            // The scale or monitor can change without a new allocation (e.g. moving between monitors).
            view.connect_realize(|view| {
                if let Some(surface) = view.native().and_then(|native| native.surface()) {
                    let weak = view.downgrade();
                    surface.connect_scale_notify(move |_| {
                        if let Some(view) = weak.upgrade() {
                            view.notify_geometry_changed();
                        }
                    });
                    let weak = view.downgrade();
                    surface.connect_enter_monitor(move |_, _| {
                        if let Some(view) = weak.upgrade() {
                            view.notify_geometry_changed();
                        }
                    });
                }
            });
        }
    }

    impl WidgetImpl for DesktopView {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            const MINIMUM: i32 = 200;
            let (width, height) = match self.slot.get() {
                Slot::Rect(rect) => (rect.width, rect.height),
                _ => self.desktop_size.get(),
            };
            let physical = if orientation == gtk::Orientation::Horizontal {
                width
            } else {
                height
            };
            let scale = self.obj().scale_factor().max(1);
            let natural = i32::try_from(physical).unwrap_or(i32::MAX) / scale;
            (MINIMUM, natural.max(MINIMUM), -1, -1)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.obj().notify_geometry_changed();
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let view = self.obj();
            let (width, height) = (f64::from(view.width()), f64::from(view.height()));
            let bounds = graphene::Rect::new(0.0, 0.0, width as f32, height as f32);
            snapshot.append_color(&gdk::RGBA::BLACK, &bounds);

            let (Some(texture), Some(desktop)) = (self.texture().texture(), self.texture().size())
            else {
                return;
            };
            let Some(slot) = self.slot_area(desktop) else {
                return;
            };
            let (area_x, area_y, area_w, _) = letterbox(width, height, slot.2, slot.3);
            // Desktop pixels to widget pixels; the texture is offset so the slot lands on the letterbox.
            let scale = area_w / slot.2;
            let target = graphene::Rect::new(
                (area_x - slot.0 * scale) as f32,
                (area_y - slot.1 * scale) as f32,
                (f64::from(desktop.0) * scale) as f32,
                (f64::from(desktop.1) * scale) as f32,
            );
            snapshot.push_clip(&bounds);
            snapshot.append_scaled_texture(&texture, gsk::ScalingFilter::Linear, &target);
            snapshot.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_modes_decide_inhibition() {
        use ShortcutMode::{Fullscreen, Local, Remote};
        // (mode, focused, fullscreen) -> inhibit
        for (mode, focused, fullscreen, expected) in [
            (Fullscreen, true, true, true),
            (Fullscreen, true, false, false),
            (Remote, true, false, true),
            (Remote, true, true, true),
            (Local, true, true, false),
            (Local, true, false, false),
            (Fullscreen, false, true, false),
            (Remote, false, true, false),
        ] {
            assert_eq!(should_inhibit(mode, focused, fullscreen), expected);
        }
    }

    #[test]
    fn letterbox_centers_wide_desktop_in_tall_widget() {
        let (x, y, w, h) = letterbox(1000.0, 1000.0, 1000.0, 500.0);
        assert_eq!((x, y, w, h), (0.0, 250.0, 1000.0, 500.0));
    }

    #[test]
    fn points_map_through_the_letterbox_and_clamp() {
        let slot = (0.0, 0.0, 1000.0, 500.0);
        let area = letterbox(1000.0, 1000.0, slot.2, slot.3);
        let desktop = (1000, 500);
        assert_eq!(map_point(500.0, 500.0, area, slot, desktop), (500, 250));
        assert_eq!(map_point(-50.0, 10.0, area, slot, desktop), (0, 0));
        assert_eq!(map_point(5000.0, 5000.0, area, slot, desktop), (999, 499));
    }

    #[test]
    fn slot_offsets_points_and_drags_clamp_to_the_whole_desktop() {
        // The right-hand monitor of a 2000x500 desktop, shown 1:1.
        let slot = (1000.0, 0.0, 1000.0, 500.0);
        let area = letterbox(1000.0, 500.0, slot.2, slot.3);
        let desktop = (2000, 500);
        assert_eq!(map_point(10.0, 20.0, area, slot, desktop), (1010, 20));
        // Dragging left out of the window reaches the other monitor's area.
        assert_eq!(map_point(-400.0, 20.0, area, slot, desktop), (600, 20));
        assert_eq!(map_point(-4000.0, 20.0, area, slot, desktop), (0, 20));
        assert_eq!(map_point(5000.0, 20.0, area, slot, desktop), (1999, 20));
    }
}
