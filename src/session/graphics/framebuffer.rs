//! The framebuffer shared between the session thread (writer) and the UI thread (reader).
//!
//! The session copies damaged pixels in with [`SharedFrame::update`] / [`SharedFrame::replace`]; the
//! UI takes them out with [`SharedFrame::take_update`]. The "wake the UI" flag is owned by this module:
//! a writer is told whether it must send `FrameReady`, and `take_update` re-arms it, both under the lock.
//!
//! # Handing pixels over with one copy
//!
//! The session writes straight from the decoded image into the buffer the UI takes next
//! ([`FramePixels`], owned, so a texture can wrap it without a copy). Until the UI takes it, later
//! damage goes into the same buffer. After that the session continues in a buffer from a small pool,
//! one the UI has since dropped, and brings it up to date by also copying the rectangles damaged
//! since it was handed out, which a short history of each frame's damage records. Only when no
//! pooled buffer fits (the first frames, a new generation, the UI still holding them all, or too
//! much damage since) is the whole image copied.
//!
//! Taking a frame copies no pixels, so the UI thread only wraps them in a texture. The decoded image
//! is the only other complete frame: a taken buffer can't be had again, and a UI that lost one asks
//! the session to publish everything ([`SessionCommand::PublishFrame`]).
//!
//! Buffers come from a [`FrameMemory`]: heap memory, or dmabufs the GPU shows directly. The CPU
//! only writes them, never reads them back.
//!
//! [`SessionCommand::PublishFrame`]: crate::session::SessionCommand::PublishFrame

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use crate::sync::LockExt;

use ironrdp::pdu::geometry::InclusiveRectangle;
use ironrdp::session::image::DecodedImage;

use super::frame_memory::{BufferKind, DmabufPlane, FrameMemory, Storage};

const BYTES_PER_PIXEL: usize = 4;
/// Idle buffers kept for reuse. The UI holds one or two (the texture on screen and the one it replaces).
const POOL_LIMIT: usize = 2;
/// Frames whose damage is remembered; a pooled buffer older than this is refreshed with a full copy.
const HISTORY_LIMIT: usize = 8;
/// Pending damage rectangles beyond this collapse into one covering the whole frame. The UI takes
/// frames on its frame clock, which stops while no window is drawn (all minimized), and the server
/// keeps sending updates meanwhile.
const DAMAGE_LIMIT: usize = 512;

/// A damaged rectangle in framebuffer coordinates, exclusive right/bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    /// All of a desktop of `width` x `height`.
    pub(in crate::session) fn whole((width, height): (u32, u32)) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn area(&self) -> usize {
        self.width as usize * self.height as usize
    }

    fn contains(&self, other: &Self) -> bool {
        self.x <= other.x
            && self.y <= other.y
            && other.x + other.width <= self.x + self.width
            && other.y + other.height <= self.y + self.height
    }
}

/// What changed since the UI last took an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameDamage {
    /// Everything (first update, or a new generation): rebuild the texture.
    Full,
    Rects(Vec<Rect>),
}

/// One frame taken by the UI: the complete pixels and what changed since the previous take.
#[derive(Debug)]
pub struct FrameUpdate {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub generation: u64,
    pub damage: FrameDamage,
    /// R,G,B,A bytes, `stride` bytes per row; alpha is meaningless (treat as opaque).
    pub pixels: FramePixels,
    /// What the session copied to make this frame.
    pub cost: CopyCost,
}

/// The copying one frame took on the session thread, for statistics.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CopyCost {
    pub bytes: usize,
    /// True when the whole frame was copied (no pooled buffer could be refreshed from damage).
    pub full: bool,
}

/// An owned, complete frame buffer. Dropping it returns the buffer to its frame's pool for reuse.
#[derive(Debug)]
pub struct FramePixels {
    buffer: Option<Buffer>,
    pool: Weak<Pool>,
}

impl FramePixels {
    /// The dmabuf holding the pixels, when they are in one; then [`AsRef`] gives no bytes.
    pub fn dmabuf(&self) -> Option<DmabufPlane<'_>> {
        self.buffer.as_ref()?.storage.dmabuf()
    }
}

/// The pixels of a heap buffer. Empty for a dmabuf, which the CPU must not read back.
impl AsRef<[u8]> for FramePixels {
    fn as_ref(&self) -> &[u8] {
        self.buffer.as_ref().map_or(&[], |b| b.storage.heap_bytes())
    }
}

impl Drop for FramePixels {
    fn drop(&mut self) {
        let (Some(buffer), Some(pool)) = (self.buffer.take(), self.pool.upgrade()) else {
            return;
        };
        let mut idle = pool.locked();
        if idle.len() < POOL_LIMIT {
            idle.push(buffer);
        }
    }
}

/// Pixels plus the state they show: frame number `frame` of `generation` (0: never written).
#[derive(Debug)]
struct Buffer {
    storage: Storage,
    generation: u64,
    frame: u64,
}

type Pool = Mutex<Vec<Buffer>>;

/// The decoded image the session copies from: RGBA rows, `stride` bytes apart.
#[derive(Clone, Copy)]
struct Source<'a> {
    pixels: &'a [u8],
    stride: usize,
}

/// The frame the UI takes next: complete, and up to date with everything published.
#[derive(Debug)]
struct Ready {
    buffer: Buffer,
    cost: CopyCost,
}

#[derive(Debug, Default)]
struct FrameState {
    width: u32,
    height: u32,
    /// `None` once the UI took it, until the next damage.
    ready: Option<Ready>,
    /// Incremented by [`SharedFrame::replace`] and [`SharedFrame::frame_refused`].
    generation: u64,
    /// The damage of each recent frame of this generation, oldest first, tagged with the frame's
    /// number (from 1). The last one is `ready`'s while there is one.
    history: VecDeque<(u64, Vec<Rect>)>,
    /// Set when the writer was told to notify the UI; cleared by `take_update`. Guarded by the lock so a
    /// wakeup can never be lost between "damage added" and "UI took damage".
    notify_pending: bool,
}

impl FrameState {
    /// Marks a notification as pending; returns true if the caller must send `FrameReady`.
    fn arm_notification(&mut self) -> bool {
        !std::mem::replace(&mut self.notify_pending, true)
    }

    fn whole(&self) -> Rect {
        Rect::whole((self.width, self.height))
    }

    fn frame_bytes(&self) -> usize {
        self.whole().area() * BYTES_PER_PIXEL
    }

    /// The number of the newest frame of this generation, 0 before the first.
    fn newest_frame(&self) -> u64 {
        self.history.back().map_or(0, |(frame, _)| *frame)
    }

    /// Adds `rects` to the newest frame's damage.
    fn record_damage(&mut self, rects: &[Rect]) {
        let whole = self.whole();
        let Some((_, damage)) = self.history.back_mut() else {
            return;
        };
        damage.extend_from_slice(rects);
        if damage.len() > DAMAGE_LIMIT {
            damage.clear();
            damage.push(whole);
        }
    }

    /// The rectangles changed after frame `since`, and their size in bytes. A rectangle inside a
    /// newer one is left out: a region that repaints in every frame is listed once. `None` when the
    /// history does not reach back that far or the rectangles add up to half the frame.
    fn missed(&self, since: u64) -> Option<(Vec<Rect>, usize)> {
        let (oldest, _) = self.history.front()?;
        if since == 0 || *oldest > since + 1 {
            return None;
        }
        let mut missed: Vec<Rect> = Vec::new();
        let mut bytes = 0;
        let newest_first = self.history.iter().rev();
        for rect in newest_first
            .take_while(|(frame, _)| *frame > since)
            .flat_map(|(_, rects)| rects)
        {
            // Only so many are compared, to bound the search when small rectangles pile up.
            if missed.iter().take(DAMAGE_LIMIT).any(|m| m.contains(rect)) {
                continue;
            }
            bytes += rect.area() * BYTES_PER_PIXEL;
            if bytes >= self.frame_bytes() / 2 {
                return None;
            }
            missed.push(*rect);
        }
        Some((missed, bytes))
    }

    /// Brings `buffer` up to the newest frame by copying what changed since its own, or the whole
    /// image when it was never written, the history does not reach back that far, or that is no
    /// more work.
    fn refresh(&self, buffer: &mut Buffer, source: Source<'_>) -> CopyCost {
        let (rects, cost) = match self.missed(buffer.frame) {
            Some((rects, bytes)) => (rects, CopyCost { bytes, full: false }),
            None => {
                let bytes = self.frame_bytes();
                (vec![self.whole()], CopyCost { bytes, full: true })
            }
        };
        copy_rects(&mut buffer.storage, source, &rects);
        buffer.frame = self.newest_frame();
        cost
    }
}

/// Copies `rects`, which lie within the frame, from `source` to the same place in `target`.
fn copy_rects(target: &mut Storage, source: Source<'_>, rects: &[Rect]) {
    let target_stride = target.stride();
    target.write(|target| {
        for rect in rects {
            let row_bytes = rect.width as usize * BYTES_PER_PIXEL;
            let x = rect.x as usize * BYTES_PER_PIXEL;
            for row in rect.y as usize..(rect.y + rect.height) as usize {
                let from = row * source.stride + x;
                let to = row * target_stride + x;
                let Some(pixels) = source.pixels.get(from..from + row_bytes) else {
                    break;
                };
                target[to..to + row_bytes].copy_from_slice(pixels);
            }
        }
    });
}

/// Framebuffer shared between the session thread (writer) and the UI thread (reader).
#[derive(Debug, Default)]
pub struct SharedFrame {
    state: Mutex<FrameState>,
    /// Buffers the UI dropped, for the writer to reuse. Locked after `state`, or alone.
    pool: Arc<Pool>,
    /// Where new buffers come from. Locked after `state`, or alone; never together with `pool`.
    memory: Mutex<FrameMemory>,
}

impl SharedFrame {
    /// Clears the pending-notify flag and takes the frame the session made ready, with the damage since
    /// the previous take. Copies no pixels.
    ///
    /// Damage is [`FrameDamage::Full`] when `seen_generation` is `None` or differs from the current
    /// generation. Returns `None` when nothing was published since the last take, or when the
    /// framebuffer is empty (0x0).
    pub fn take_update(&self, seen_generation: Option<u64>) -> Option<FrameUpdate> {
        let mut state = self.state.locked();
        state.notify_pending = false;
        let Ready { buffer, cost } = state.ready.take()?;
        let damage = match state.history.back() {
            Some((_, rects)) if seen_generation == Some(state.generation) => {
                FrameDamage::Rects(rects.clone())
            }
            _ => FrameDamage::Full,
        };
        Some(FrameUpdate {
            width: state.width,
            height: state.height,
            stride: buffer.storage.stride(),
            generation: state.generation,
            damage,
            pixels: FramePixels {
                buffer: Some(buffer),
                pool: Arc::downgrade(&self.pool),
            },
            cost,
        })
    }

    /// Starts the next frame with damage `rects`, in a buffer brought up to date from `source`.
    fn start_frame(&self, state: &mut FrameState, source: Source<'_>, rects: &[Rect]) {
        let frame = state.newest_frame() + 1;
        state.history.push_back((frame, Vec::new()));
        if state.history.len() > HISTORY_LIMIT {
            state.history.pop_front();
        }
        state.record_damage(rects);
        let mut buffer = match self.reusable_buffer(state.generation) {
            Some(buffer) => buffer,
            None => Buffer {
                storage: self.memory.locked().allocate(state.width, state.height),
                generation: state.generation,
                frame: 0,
            },
        };
        let cost = state.refresh(&mut buffer, source);
        state.ready = Some(Ready { buffer, cost });
    }

    /// The most recent idle buffer of `generation` and of the current kind; others are discarded.
    fn reusable_buffer(&self, generation: u64) -> Option<Buffer> {
        let kind = self.memory.locked().kind();
        let mut idle = self.pool.locked();
        idle.retain(|b| b.generation == generation && b.storage.kind() == kind);
        let newest = (0..idle.len()).max_by_key(|&i| idle[i].frame)?;
        Some(idle.swap_remove(newest))
    }

    /// Sets where new buffers come from; idle buffers of another kind are dropped. A frame already
    /// made ready stays as it is.
    pub fn set_memory(&self, memory: FrameMemory) {
        let kind = memory.kind();
        *self.memory.locked() = memory;
        self.pool.locked().retain(|b| b.storage.kind() == kind);
    }

    /// Call when the frame just taken can't be shown: GTK refused its dmabuf. Later frames use heap
    /// memory, and the next one is [`FrameDamage::Full`], because what the lost one changed never
    /// reached the screen. A frame made ready meanwhile is dropped: it would be refused too. The
    /// session must publish everything again ([`SessionCommand::PublishFrame`]), or nothing arrives
    /// until the next damage.
    ///
    /// [`SessionCommand::PublishFrame`]: crate::session::SessionCommand::PublishFrame
    pub fn frame_refused(&self) {
        let mut state = self.state.locked();
        state.ready = None;
        state.generation += 1;
        self.set_memory(FrameMemory::heap());
    }

    /// Where new buffers come from now (an allocator that failed has fallen back to the heap).
    pub fn buffer_kind(&self) -> BufferKind {
        self.memory.locked().kind()
    }

    /// The current frame size, `(0, 0)` while nothing has been published yet.
    pub(in crate::session) fn size(&self) -> (u32, u32) {
        let state = self.state.locked();
        (state.width, state.height)
    }

    /// Starts a new generation with all of `image` (the UI sees `Full` damage).
    /// Returns true if the caller must send `FrameReady`.
    pub(in crate::session) fn replace(&self, image: &DecodedImage) -> bool {
        let size = (u32::from(image.width()), u32::from(image.height()));
        self.replace_pixels(image.data(), image.stride(), size)
    }

    fn replace_pixels(&self, pixels: &[u8], stride: usize, (width, height): (u32, u32)) -> bool {
        let mut state = self.state.locked();
        state.width = width;
        state.height = height;
        state.ready = None;
        state.history.clear();
        state.generation += 1;
        if width == 0 || height == 0 {
            return false;
        }
        self.start_frame(&mut state, Source { pixels, stride }, &[]);
        state.arm_notification()
    }

    /// Copies every rectangle from `image` into the next frame under one lock and records the damage.
    /// Returns true if the caller must send `FrameReady`.
    pub(in crate::session) fn update(&self, image: &DecodedImage, rects: &[Rect]) -> bool {
        let size = (u32::from(image.width()), u32::from(image.height()));
        self.update_pixels(image.data(), image.stride(), size, rects)
    }

    fn update_pixels(
        &self,
        pixels: &[u8],
        stride: usize,
        size: (u32, u32),
        rects: &[Rect],
    ) -> bool {
        let mut state = self.state.locked();
        let (width, height) = (state.width, state.height);
        if size != (width, height) {
            tracing::debug!("image and shared frame sizes differ; dropping stale damage");
            return false;
        }
        let rects: Vec<Rect> = rects
            .iter()
            .filter_map(|rect| clamp(*rect, width, height))
            .collect();
        if rects.is_empty() {
            return false;
        }
        let source = Source { pixels, stride };
        if let Some(ready) = &mut state.ready {
            copy_rects(&mut ready.buffer.storage, source, &rects);
            ready.cost.bytes += rects.iter().map(Rect::area).sum::<usize>() * BYTES_PER_PIXEL;
            state.record_damage(&rects);
        } else {
            self.start_frame(&mut state, source, &rects);
        }
        state.arm_notification()
    }
}

/// Converts the protocol's inclusive rectangle to an exclusive-bounds [`Rect`].
pub(in crate::session) fn rect_from_inclusive(r: &InclusiveRectangle) -> Rect {
    Rect {
        x: u32::from(r.left),
        y: u32::from(r.top),
        width: u32::from(r.right.saturating_sub(r.left)) + 1,
        height: u32::from(r.bottom.saturating_sub(r.top)) + 1,
    }
}

fn clamp(rect: Rect, width: u32, height: u32) -> Option<Rect> {
    if rect.x >= width || rect.y >= height {
        return None;
    }
    Some(Rect {
        x: rect.x,
        y: rect.y,
        width: rect.width.min(width - rect.x),
        height: rect.height.min(height - rect.y),
    })
}

#[cfg(test)]
mod tests {
    use ironrdp::graphics::image_processing::PixelFormat;

    use super::*;

    fn image(width: u16, height: u16) -> DecodedImage {
        DecodedImage::new(PixelFormat::RgbA32, width, height)
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// A `width` x `height` source whose every byte is `value`.
    fn filled(width: u32, height: u32, value: u8) -> Vec<u8> {
        vec![value; (width * height) as usize * BYTES_PER_PIXEL]
    }

    /// Sets every byte of `rect` in an image `width` pixels wide, as decoding an update does.
    fn paint(image: &mut [u8], width: u32, rect: Rect, value: u8) {
        for y in rect.y..rect.y + rect.height {
            let start = (y * width + rect.x) as usize * BYTES_PER_PIXEL;
            image[start..start + rect.width as usize * BYTES_PER_PIXEL].fill(value);
        }
    }

    fn pixel(pixels: &FramePixels, width: u32, x: u32, y: u32) -> u8 {
        pixels.as_ref()[(y * width + x) as usize * BYTES_PER_PIXEL]
    }

    #[test]
    fn clamps_to_frame() {
        assert_eq!(
            clamp(rect(90, 10, 50, 5), 100, 100),
            Some(rect(90, 10, 10, 5))
        );
        assert_eq!(clamp(rect(100, 0, 1, 1), 100, 100), None);
    }

    #[test]
    fn inclusive_to_exclusive() {
        let r = InclusiveRectangle {
            left: 0,
            top: 0,
            right: 0,
            bottom: 1,
        };
        assert_eq!(rect_from_inclusive(&r), rect(0, 0, 1, 2));
    }

    #[test]
    fn empty_frame_has_no_update() {
        let frame = SharedFrame::default();
        assert!(frame.take_update(None).is_none());
    }

    #[test]
    fn full_on_new_generation_then_rects_then_none() {
        let frame = SharedFrame::default();
        let img = image(8, 4);
        assert!(frame.replace(&img), "first write asks for a notification");
        let update = frame.take_update(None).unwrap();
        assert_eq!(update.damage, FrameDamage::Full);
        assert_eq!((update.width, update.height, update.stride), (8, 4, 32));
        assert_eq!(update.pixels.as_ref().len(), 8 * 4 * 4);
        let generation = update.generation;

        let r = rect(1, 1, 2, 2);
        assert!(frame.update(&img, &[r]), "taking re-arms the notification");
        assert!(!frame.update(&img, &[r]), "already pending");
        let got = frame.take_update(Some(generation)).unwrap();
        assert_eq!(got.damage, FrameDamage::Rects(vec![r, r]));

        assert!(frame.take_update(Some(generation)).is_none());
        // A different generation always yields Full, even without damage.
        assert!(frame.replace(&image(4, 4)));
        let got = frame.take_update(Some(generation)).unwrap();
        assert_eq!(got.damage, FrameDamage::Full);
    }

    #[test]
    fn taken_pixels_do_not_change_afterwards() {
        let frame = SharedFrame::default();
        frame.replace_pixels(&filled(4, 4, 1), 16, (4, 4));
        let first = frame.take_update(None).unwrap();
        frame.update_pixels(&filled(4, 4, 9), 16, (4, 4), &[rect(0, 0, 4, 4)]);
        assert_eq!(
            pixel(&first.pixels, 4, 0, 0),
            1,
            "the UI's copy is not written to"
        );
        let second = frame.take_update(Some(first.generation)).unwrap();
        assert_eq!(pixel(&second.pixels, 4, 3, 3), 9);
    }

    #[test]
    fn a_returned_buffer_is_refreshed_from_damage_only() {
        let frame = SharedFrame::default();
        let mut image = filled(4, 4, 1);
        frame.replace_pixels(&image, 16, (4, 4));
        let first = frame.take_update(None).unwrap();
        assert!(first.cost.full, "nothing to reuse yet");
        let generation = first.generation;

        // Damage while the UI holds the first buffer, then the UI drops it.
        paint(&mut image, 4, rect(0, 0, 1, 1), 2);
        frame.update_pixels(&image, 16, (4, 4), &[rect(0, 0, 1, 1)]);
        let second = frame.take_update(Some(generation)).unwrap();
        assert!(second.cost.full, "the first buffer is still held");
        drop(first);

        paint(&mut image, 4, rect(3, 3, 1, 1), 3);
        frame.update_pixels(&image, 16, (4, 4), &[rect(3, 3, 1, 1)]);
        let third = frame.take_update(Some(generation)).unwrap();
        // The session resumed in the returned first buffer: it missed the damage of frames 2 and 3.
        assert_eq!(
            third.cost,
            CopyCost {
                bytes: 2 * BYTES_PER_PIXEL,
                full: false
            }
        );
        assert_eq!(pixel(&third.pixels, 4, 0, 0), 2);
        assert_eq!(pixel(&third.pixels, 4, 3, 3), 3);
        assert_eq!(pixel(&third.pixels, 4, 1, 1), 1);

        // The buffer now being written must hold the same complete frame.
        drop(second);
        drop(third);
        paint(&mut image, 4, rect(1, 0, 1, 1), 4);
        frame.update_pixels(&image, 16, (4, 4), &[rect(1, 0, 1, 1)]);
        let fourth = frame.take_update(Some(generation)).unwrap();
        assert!(!fourth.cost.full);
        let expected = [(0, 0, 2), (1, 0, 4), (3, 3, 3), (1, 1, 1)];
        for (x, y, value) in expected {
            assert_eq!(pixel(&fourth.pixels, 4, x, y), value, "pixel ({x}, {y})");
        }
    }

    #[test]
    fn buffers_of_an_old_generation_are_not_reused() {
        let frame = SharedFrame::default();
        frame.replace_pixels(&filled(4, 4, 1), 16, (4, 4));
        drop(frame.take_update(None).unwrap());
        frame.replace_pixels(&filled(4, 4, 5), 16, (4, 4));
        let update = frame.take_update(None).unwrap();
        assert!(update.cost.full);
        assert_eq!(pixel(&update.pixels, 4, 2, 2), 5);
    }

    #[test]
    fn piled_up_damage_collapses_to_the_whole_frame() {
        let frame = SharedFrame::default();
        frame.replace_pixels(&filled(4, 4, 1), 16, (4, 4));
        let generation = frame.take_update(None).unwrap().generation;
        let source = filled(4, 4, 2);
        for _ in 0..=DAMAGE_LIMIT {
            frame.update_pixels(&source, 16, (4, 4), &[rect(1, 1, 1, 1)]);
        }
        let update = frame.take_update(Some(generation)).unwrap();
        assert_eq!(update.damage, FrameDamage::Rects(vec![rect(0, 0, 4, 4)]));
    }

    #[test]
    fn padded_rows_are_copied_row_by_row() {
        // Pixel (x, y) of the source holds x + 10 * y in every byte; its rows are padded by a pixel,
        // the target's by two.
        let source: Vec<u8> = (0..3u8)
            .flat_map(|y| (0..5u8).flat_map(move |x| [x + 10 * y; BYTES_PER_PIXEL]))
            .collect();
        let source = Source {
            pixels: &source,
            stride: 5 * BYTES_PER_PIXEL,
        };
        let stride = 6 * BYTES_PER_PIXEL;
        let at = |pixels: &[u8], x: usize, y: usize| pixels[y * stride + x * BYTES_PER_PIXEL];
        let mut target = Storage::heap_with_stride(3, stride);
        copy_rects(&mut target, source, &[rect(1, 1, 1, 1)]);
        assert_eq!(at(target.heap_bytes(), 1, 1), 11);
        assert_eq!(at(target.heap_bytes(), 2, 1), 0, "outside the rectangle");

        copy_rects(&mut target, source, &[rect(0, 0, 4, 3)]);
        assert_eq!(at(target.heap_bytes(), 3, 0), 3);
        assert_eq!(at(target.heap_bytes(), 2, 2), 22);
        assert_eq!(at(target.heap_bytes(), 4, 0), 0, "padding is left alone");
    }

    #[test]
    fn damage_before_the_take_goes_into_the_same_frame() {
        let frame = SharedFrame::default();
        frame.replace_pixels(&filled(4, 4, 1), 16, (4, 4));
        let first = frame.take_update(None).unwrap();
        let generation = first.generation;
        drop(first);
        let (a, b) = (rect(0, 0, 1, 1), rect(3, 3, 1, 1));
        assert!(frame.update_pixels(&filled(4, 4, 2), 16, (4, 4), &[a]));
        assert!(!frame.update_pixels(&filled(4, 4, 3), 16, (4, 4), &[b]));
        let update = frame.take_update(Some(generation)).unwrap();
        assert_eq!(update.damage, FrameDamage::Rects(vec![a, b]));
        assert_eq!(
            update.cost,
            CopyCost {
                bytes: 2 * BYTES_PER_PIXEL,
                full: false
            }
        );
        for (x, y, value) in [(0, 0, 2), (3, 3, 3), (1, 1, 1)] {
            assert_eq!(pixel(&update.pixels, 4, x, y), value, "pixel ({x}, {y})");
        }
        assert!(frame.take_update(Some(generation)).is_none());
    }

    #[test]
    fn a_region_that_repaints_every_take_is_copied_once() {
        let frame = SharedFrame::default();
        frame.replace_pixels(&filled(4, 4, 1), 16, (4, 4));
        let first = frame.take_update(None).unwrap();
        let generation = first.generation;
        // A quarter of the frame or more: counted twice, it would force a full copy.
        let region = rect(0, 0, 3, 2);
        frame.update_pixels(&filled(4, 4, 2), 16, (4, 4), &[region, rect(1, 1, 1, 1)]);
        let second = frame.take_update(Some(generation)).unwrap();
        drop(first);

        frame.update_pixels(&filled(4, 4, 3), 16, (4, 4), &[region]);
        let third = frame.take_update(Some(generation)).unwrap();
        assert_eq!(
            third.cost,
            CopyCost {
                bytes: region.area() * BYTES_PER_PIXEL,
                full: false
            }
        );
        assert_eq!(pixel(&third.pixels, 4, 1, 1), 3);
        assert_eq!(pixel(&third.pixels, 4, 3, 3), 1);
        drop(second);
    }

    #[test]
    fn too_much_missed_damage_copies_everything() {
        let frame = SharedFrame::default();
        frame.replace_pixels(&filled(4, 4, 1), 16, (4, 4));
        let first = frame.take_update(None).unwrap();
        let generation = first.generation;
        drop(first);
        frame.update_pixels(&filled(4, 4, 2), 16, (4, 4), &[rect(0, 0, 4, 2)]);
        let update = frame.take_update(Some(generation)).unwrap();
        assert!(
            update.cost.full,
            "half the frame changed: one copy of all of it"
        );
        assert_eq!(pixel(&update.pixels, 4, 0, 0), 2);
    }

    #[test]
    fn damage_after_a_refused_frame_includes_what_it_carried() {
        let frame = SharedFrame::default();
        frame.replace_pixels(&filled(4, 4, 1), 16, (4, 4));
        let shown = frame.take_update(None).unwrap();
        let mut image = filled(4, 4, 1);
        paint(&mut image, 4, rect(0, 0, 1, 1), 2);
        frame.update_pixels(&image, 16, (4, 4), &[rect(0, 0, 1, 1)]);
        let refused = frame.take_update(Some(shown.generation)).unwrap();
        drop(refused);
        frame.frame_refused();

        // Before the session answers `PublishFrame`, another update arrives and is shown.
        paint(&mut image, 4, rect(3, 3, 1, 1), 3);
        frame.update_pixels(&image, 16, (4, 4), &[rect(3, 3, 1, 1)]);
        let next = frame.take_update(Some(shown.generation)).unwrap();
        assert_eq!(next.damage, FrameDamage::Full);
        for (x, y, value) in [(0, 0, 2), (3, 3, 3), (1, 1, 1)] {
            assert_eq!(pixel(&next.pixels, 4, x, y), value, "pixel ({x}, {y})");
        }
    }

    #[test]
    fn a_frame_made_ready_before_the_refusal_is_dropped() {
        let frame = SharedFrame::default();
        frame.replace_pixels(&filled(4, 4, 1), 16, (4, 4));
        let refused = frame.take_update(None).unwrap();
        frame.update_pixels(&filled(4, 4, 2), 16, (4, 4), &[rect(0, 0, 1, 1)]);
        drop(refused);
        frame.frame_refused();
        assert!(frame.take_update(None).is_none());

        // The session publishes everything again and wakes the UI.
        assert!(frame.replace_pixels(&filled(4, 4, 2), 16, (4, 4)));
        let update = frame.take_update(None).unwrap();
        assert_eq!(update.damage, FrameDamage::Full);
        assert_eq!(pixel(&update.pixels, 4, 3, 3), 2);
    }
}
