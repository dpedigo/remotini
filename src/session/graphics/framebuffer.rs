//! The framebuffer shared between the session thread (writer) and the UI thread (reader).
//!
//! The session copies decoded pixels in with [`SharedFrame::update`] / [`SharedFrame::replace`]; the UI
//! takes them out with [`SharedFrame::take_update`]. The "wake the UI" flag is owned by this module:
//! a writer is told whether it must send `FrameReady`, and `take_update` re-arms it, both under the lock.
//!
//! # Handing pixels over without copying the frame
//!
//! The writer keeps the complete current frame in ordinary memory. A take publishes a buffer from a
//! small pool ([`FramePixels`], owned, so a texture can wrap it without a copy): one an earlier take
//! handed out and the UI has since dropped. That buffer is brought up to date by copying in only the
//! rectangles damaged since it was handed out, which a short history of each take's damage records.
//! Only when no pooled buffer fits (the first takes, a new generation, the UI still holding them
//! all, or too much damage since) is the whole frame copied, the same as a plain copy would always
//! cost.
//!
//! Pool buffers come from a [`FrameMemory`]: heap memory, or dmabufs the GPU shows directly. The
//! CPU only writes them, never reads them back.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use crate::sync::LockExt;

use ironrdp::pdu::geometry::InclusiveRectangle;
use ironrdp::session::image::DecodedImage;

use super::frame_memory::{BufferKind, DmabufPlane, FrameMemory, Storage};

const BYTES_PER_PIXEL: usize = 4;
/// Idle buffers kept for reuse. The UI holds one or two (the texture on screen and the one it replaces).
const POOL_LIMIT: usize = 2;
/// Takes whose damage is remembered; a pooled buffer older than this is refreshed with a full copy.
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
    /// Everything (first update, or the framebuffer was reallocated): rebuild the texture.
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
    /// What the take copied to keep the writer's buffer complete.
    pub cost: TakeCost,
}

/// The copying a take did on the UI thread, for statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TakeCost {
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

/// Pixels plus the state they show: a frame of `generation` as of take number `take` (0: never
/// written).
#[derive(Debug)]
struct Buffer {
    storage: Storage,
    generation: u64,
    take: u64,
}

type Pool = Mutex<Vec<Buffer>>;

#[derive(Debug, Default)]
struct FrameState {
    width: u32,
    height: u32,
    /// The writer's copy: the complete current frame, tightly packed RGBA, stride = width * 4.
    pixels: Vec<u8>,
    /// Rectangles changed since the UI last took them.
    damage: Vec<Rect>,
    /// Incremented whenever the framebuffer is reallocated.
    generation: u64,
    /// Takes of the current generation so far.
    takes: u64,
    /// The damage of each recent take, oldest first, tagged with the take's number.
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

    /// The rectangles changed after take `since`, and their size in bytes. A rectangle inside a
    /// newer one is left out: a region that repaints in every take is listed once. `None` when the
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
            .take_while(|(take, _)| *take > since)
            .flat_map(|(_, rects)| rects)
        {
            // Only so many are compared, to bound the search when small rectangles pile up.
            if missed.iter().take(DAMAGE_LIMIT).any(|m| m.contains(rect)) {
                continue;
            }
            bytes += rect.area() * BYTES_PER_PIXEL;
            if bytes >= self.pixels.len() / 2 {
                return None;
            }
            missed.push(*rect);
        }
        Some((missed, bytes))
    }

    /// Brings `buffer` up to the current frame by copying what changed since its take, or the whole
    /// frame when it was never written, the history does not reach back that far, or that is no
    /// more work.
    fn refresh(&self, buffer: &mut Buffer, current_take: u64) -> TakeCost {
        let len = self.pixels.len();
        let missed = self.missed(buffer.take);
        buffer.generation = self.generation;
        buffer.take = current_take;
        let source_stride = self.width as usize * BYTES_PER_PIXEL;
        let target_stride = buffer.storage.stride();
        let Some((missed, bytes)) = missed else {
            buffer.storage.write(|target| {
                if target_stride == source_stride {
                    target[..len].copy_from_slice(&self.pixels);
                    return;
                }
                for (row, source) in self.pixels.chunks_exact(source_stride).enumerate() {
                    let at = row * target_stride;
                    target[at..at + source_stride].copy_from_slice(source);
                }
            });
            return TakeCost {
                bytes: len,
                full: true,
            };
        };
        buffer.storage.write(|target| {
            for rect in &missed {
                let row_bytes = rect.width as usize * BYTES_PER_PIXEL;
                let x = rect.x as usize * BYTES_PER_PIXEL;
                for row in rect.y as usize..(rect.y + rect.height) as usize {
                    let from = row * source_stride + x;
                    let to = row * target_stride + x;
                    target[to..to + row_bytes]
                        .copy_from_slice(&self.pixels[from..from + row_bytes]);
                }
            }
        });
        TakeCost { bytes, full: false }
    }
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
    /// Clears the pending-notify flag and takes the accumulated damage and the current pixels.
    ///
    /// Damage is [`FrameDamage::Full`] when `seen_generation` is `None` or differs from the current
    /// generation. Returns `None` (and leaves nothing pending) when there is no damage and the generation is
    /// unchanged, or when the framebuffer is empty (0x0).
    pub fn take_update(&self, seen_generation: Option<u64>) -> Option<FrameUpdate> {
        let mut state = self.state.locked();
        state.notify_pending = false;
        let rects = std::mem::take(&mut state.damage);
        if state.width == 0 || state.height == 0 {
            return None;
        }
        let damage = if seen_generation != Some(state.generation) {
            FrameDamage::Full
        } else if rects.is_empty() {
            return None;
        } else {
            FrameDamage::Rects(rects.clone())
        };

        state.takes += 1;
        let take = state.takes;
        state.history.push_back((take, rects));
        if state.history.len() > HISTORY_LIMIT {
            state.history.pop_front();
        }

        let generation = state.generation;
        let mut buffer = match self.reusable_buffer(generation) {
            Some(buffer) => buffer,
            None => Buffer {
                storage: self.memory.locked().allocate(state.width, state.height),
                generation,
                take: 0,
            },
        };
        let cost = state.refresh(&mut buffer, take);
        Some(FrameUpdate {
            width: state.width,
            height: state.height,
            stride: buffer.storage.stride(),
            generation,
            damage,
            pixels: FramePixels {
                buffer: Some(buffer),
                pool: Arc::downgrade(&self.pool),
            },
            cost,
        })
    }

    /// The most recent idle buffer of `generation` and of the current kind; others are discarded.
    fn reusable_buffer(&self, generation: u64) -> Option<Buffer> {
        let kind = self.memory.locked().kind();
        let mut idle = self.pool.locked();
        idle.retain(|b| b.generation == generation && b.storage.kind() == kind);
        let newest = (0..idle.len()).max_by_key(|&i| idle[i].take)?;
        Some(idle.swap_remove(newest))
    }

    /// Sets where new buffers come from; idle buffers of another kind are dropped.
    pub fn set_memory(&self, memory: FrameMemory) {
        let kind = memory.kind();
        *self.memory.locked() = memory;
        self.pool.locked().retain(|b| b.storage.kind() == kind);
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

    /// Reallocates the frame to match `image` and bumps the generation (the UI sees `Full` damage).
    /// Returns true if the caller must send `FrameReady`.
    pub(in crate::session) fn replace(&self, image: &DecodedImage) -> bool {
        self.replace_pixels(
            u32::from(image.width()),
            u32::from(image.height()),
            image.data(),
        )
    }

    fn replace_pixels(&self, width: u32, height: u32, pixels: &[u8]) -> bool {
        let mut state = self.state.locked();
        state.width = width;
        state.height = height;
        state.pixels.clear();
        state.pixels.extend_from_slice(pixels);
        state.damage.clear();
        state.history.clear();
        state.generation += 1;
        state.arm_notification()
    }

    /// Copies every rectangle from `image` into the frame under one lock and records the damage.
    /// Returns true if the caller must send `FrameReady`.
    pub(in crate::session) fn update(&self, image: &DecodedImage, rects: &[Rect]) -> bool {
        let size = (u32::from(image.width()), u32::from(image.height()));
        self.update_pixels(image.data(), image.stride(), size, rects)
    }

    fn update_pixels(
        &self,
        source: &[u8],
        stride: usize,
        size: (u32, u32),
        rects: &[Rect],
    ) -> bool {
        if rects.is_empty() {
            return false;
        }
        let mut state = self.state.locked();
        let (width, height) = (state.width, state.height);
        if size != (width, height) {
            tracing::debug!("image and shared frame sizes differ; dropping stale damage");
            return false;
        }
        for rect in rects {
            let Some(rect) = clamp(*rect, width, height) else {
                continue;
            };
            let row_bytes = rect.width as usize * BYTES_PER_PIXEL;
            for row in rect.y..rect.y + rect.height {
                let from = row as usize * stride + rect.x as usize * BYTES_PER_PIXEL;
                let to = (row as usize * width as usize + rect.x as usize) * BYTES_PER_PIXEL;
                let Some(src) = source.get(from..from + row_bytes) else {
                    break;
                };
                state.pixels[to..to + row_bytes].copy_from_slice(src);
            }
            state.damage.push(rect);
        }
        if state.damage.len() > DAMAGE_LIMIT {
            state.damage.clear();
            state.damage.push(Rect {
                x: 0,
                y: 0,
                width,
                height,
            });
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
        frame.replace_pixels(4, 4, &filled(4, 4, 1));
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
        frame.replace_pixels(4, 4, &filled(4, 4, 1));
        let first = frame.take_update(None).unwrap();
        assert!(first.cost.full, "nothing to reuse yet");
        let generation = first.generation;

        // Damage while the UI holds the first buffer, then the UI drops it.
        frame.update_pixels(&filled(4, 4, 2), 16, (4, 4), &[rect(0, 0, 1, 1)]);
        let second = frame.take_update(Some(generation)).unwrap();
        assert!(second.cost.full, "the first buffer is still held");
        drop(first);

        frame.update_pixels(&filled(4, 4, 3), 16, (4, 4), &[rect(3, 3, 1, 1)]);
        let third = frame.take_update(Some(generation)).unwrap();
        // The writer resumed in the returned first buffer: it missed the damage of takes 2 and 3.
        assert_eq!(
            third.cost,
            TakeCost {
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
        frame.update_pixels(&filled(4, 4, 4), 16, (4, 4), &[rect(1, 0, 1, 1)]);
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
        frame.replace_pixels(4, 4, &filled(4, 4, 1));
        let first = frame.take_update(None).unwrap();
        let second = frame.take_update(Some(0)).unwrap();
        drop((first, second));
        frame.replace_pixels(4, 4, &filled(4, 4, 5));
        let update = frame.take_update(None).unwrap();
        assert!(update.cost.full);
        assert_eq!(pixel(&update.pixels, 4, 2, 2), 5);
    }

    #[test]
    fn piled_up_damage_collapses_to_the_whole_frame() {
        let frame = SharedFrame::default();
        frame.replace_pixels(4, 4, &filled(4, 4, 1));
        let generation = frame.take_update(None).unwrap().generation;
        let source = filled(4, 4, 2);
        for _ in 0..=DAMAGE_LIMIT {
            frame.update_pixels(&source, 16, (4, 4), &[rect(1, 1, 1, 1)]);
        }
        let update = frame.take_update(Some(generation)).unwrap();
        assert_eq!(update.damage, FrameDamage::Rects(vec![rect(0, 0, 4, 4)]));
    }

    #[test]
    fn padded_rows_are_filled_row_by_row() {
        let frame = SharedFrame::default();
        // Pixel (x, y) of the source holds x + 10 * y in every byte.
        let source: Vec<u8> = (0..3u8)
            .flat_map(|y| (0..4u8).flat_map(move |x| [x + 10 * y; BYTES_PER_PIXEL]))
            .collect();
        frame.replace_pixels(4, 3, &source);
        let mut state = frame.state.locked();
        state.takes = 1;
        state.history.push_back((1, Vec::new()));
        let stride = 4 * BYTES_PER_PIXEL + 8;
        let mut buffer = Buffer {
            storage: Storage::heap_with_stride(3, stride),
            generation: state.generation,
            take: 0,
        };
        assert!(state.refresh(&mut buffer, 1).full);
        let at = |pixels: &[u8], x: usize, y: usize| pixels[y * stride + x * BYTES_PER_PIXEL];
        let bytes = buffer.storage.heap_bytes().to_vec();
        assert_eq!(at(&bytes, 3, 0), 3);
        assert_eq!(at(&bytes, 2, 2), 22);
        assert_eq!(bytes[4 * BYTES_PER_PIXEL], 0, "padding is left alone");

        // A later rectangle lands at the same padded position.
        state.pixels[(4 + 1) * BYTES_PER_PIXEL] = 99;
        state.takes = 2;
        state.history.push_back((2, vec![rect(1, 1, 1, 1)]));
        let cost = state.refresh(&mut buffer, 2);
        assert_eq!(
            cost,
            TakeCost {
                bytes: BYTES_PER_PIXEL,
                full: false
            }
        );
        assert_eq!(at(buffer.storage.heap_bytes(), 1, 1), 99);
    }

    #[test]
    fn a_region_that_repaints_every_take_is_copied_once() {
        let frame = SharedFrame::default();
        frame.replace_pixels(4, 4, &filled(4, 4, 1));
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
            TakeCost {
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
        frame.replace_pixels(4, 4, &filled(4, 4, 1));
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
}
