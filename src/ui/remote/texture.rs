//! The remote framebuffer as a GDK texture, shared by every view of a session.

use std::cell::{Cell, RefCell};
use std::os::fd::AsRawFd as _;
use std::time::{Duration, Instant};

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;

use crate::session::{
    FrameDamage, FrameMemory, FrameUpdate, LINEAR, Rect, Reporter, SharedFrame, TakeCost, Timing,
    XB24,
};

/// Owns the texture on screen. It is updated once per frame and drawn by every [`super::view::DesktopView`].
#[derive(Default)]
pub struct DesktopTexture {
    /// The texture and the framebuffer generation it came from.
    display: RefCell<Option<(gdk::Texture, u64)>>,
    /// Set once the frame's buffer memory was chosen for this display.
    memory_chosen: Cell<bool>,
    stats: RefCell<PresentStats>,
}

impl DesktopTexture {
    /// Pulls pending damage out of the shared framebuffer and updates the texture.
    /// Returns true if the texture changed (the views must redraw).
    pub fn update_from(&self, frame: &SharedFrame) -> bool {
        if !self.memory_chosen.replace(true) {
            choose_memory(frame);
        }
        let (seen, previous) = match self.display.borrow().as_ref() {
            Some((texture, generation)) => (Some(*generation), Some(texture.clone())),
            None => (None, None),
        };
        let started = Instant::now();
        let Some(update) = frame.take_update(seen) else {
            return false;
        };
        let taken = started.elapsed();
        let generation = update.generation;
        let cost = update.cost;
        let reusable = previous.filter(|_| seen == Some(generation));
        let texture = match build_texture(update, reusable.as_ref()) {
            Ok(texture) => texture,
            Err(error) => {
                // GTK refused the dmabuf. Use ordinary memory from now on and take the whole frame
                // again, so nothing this take carried is lost.
                tracing::warn!(%error, "showing a dmabuf frame failed; frames use ordinary memory");
                frame.set_memory(FrameMemory::heap());
                let Some(update) = frame.take_update(None) else {
                    return false;
                };
                match build_texture(update, None) {
                    Ok(texture) => texture,
                    Err(error) => {
                        tracing::error!(%error, "showing a frame failed");
                        return false;
                    }
                }
            }
        };
        // The previous texture is released here; its buffer returns to the frame's pool once GTK is done with it.
        *self.display.borrow_mut() = Some((texture, generation));
        self.stats.borrow_mut().record(
            taken,
            started.elapsed() - taken,
            cost,
            frame.buffer_kind().name(),
        );
        true
    }

    /// The current texture, if a frame has arrived.
    pub fn texture(&self) -> Option<gdk::Texture> {
        self.display
            .borrow()
            .as_ref()
            .map(|(texture, _)| texture.clone())
    }

    pub fn has_frame(&self) -> bool {
        self.display.borrow().is_some()
    }

    /// Size of the whole desktop in pixels.
    pub fn size(&self) -> Option<(u32, u32)> {
        let display = self.display.borrow();
        let (texture, _) = display.as_ref()?;
        Some((
            u32::try_from(texture.width()).ok()?,
            u32::try_from(texture.height()).ok()?,
        ))
    }
}

/// Chooses where the frame's buffers live: dmabufs when this display can show linear `XB24`
/// ones, ordinary memory otherwise.
fn choose_memory(frame: &SharedFrame) {
    let supported = gdk::Display::default().is_some_and(|display| {
        let formats = display.dmabuf_formats();
        (0..formats.n_formats()).any(|i| formats.format(i) == (XB24, LINEAR))
    });
    let memory = FrameMemory::choose(supported);
    tracing::info!(buffers = memory.kind().name(), "frame buffers");
    frame.set_memory(memory);
}

/// Wraps the frame's pixels in a texture without copying them, reusing `previous` for the unchanged
/// parts when possible. A dmabuf is shown by the GPU where it is; for heap memory GTK uploads the
/// pixels (in full, whatever the update region: GTK 4.24).
fn build_texture(
    update: FrameUpdate,
    previous: Option<&gdk::Texture>,
) -> Result<gdk::Texture, glib::Error> {
    let FrameUpdate {
        width,
        height,
        stride,
        damage,
        pixels,
        ..
    } = update;
    let region = match (previous, &damage) {
        (Some(previous), FrameDamage::Rects(rects)) => Some((previous, damage_region(rects))),
        _ => None,
    };
    let plane = pixels
        .dmabuf()
        .map(|p| (p.fd.as_raw_fd(), p.fourcc, p.modifier, p.offset, p.stride));
    if let (Some((fd, fourcc, modifier, offset, plane_stride)), Some(display)) =
        (plane, gdk::Display::default())
    {
        let mut builder = gdk::DmabufTextureBuilder::new()
            .set_display(&display)
            .set_width(width)
            .set_height(height)
            .set_fourcc(fourcc)
            .set_modifier(modifier)
            .set_n_planes(1)
            .set_offset(0, offset)
            .set_stride(0, plane_stride);
        // SAFETY: `pixels` owns the descriptor and is moved into the release function below, so
        // it stays open for as long as GTK uses the texture.
        builder = unsafe { builder.set_fd(0, fd) };
        if let Some((previous, region)) = &region {
            builder = builder
                .set_update_texture(Some(*previous))
                .set_update_region(Some(region));
        }
        // SAFETY: the descriptor, offset, stride and modifier describe the buffer `pixels` holds,
        // and GTK calls the release function once it no longer reads it; dropping `pixels` then
        // returns the buffer to the pool. If GTK refuses the texture, the buffer may not come
        // back; the caller then stops using dmabufs.
        return unsafe { builder.build_with_release_func(move || drop(pixels)) };
    }
    debug_assert!(pixels.as_ref().len() >= stride * height as usize);
    // The texture owns the buffer; dropping the texture hands the buffer back to the shared frame.
    let bytes = glib::Bytes::from_owned(pixels);
    let mut builder = gdk::MemoryTextureBuilder::new()
        .set_bytes(Some(&bytes))
        .set_width(width as i32)
        .set_height(height as i32)
        .set_stride(stride)
        // RGBA bytes in memory; the alpha channel is not meaningful, so ignore it.
        .set_format(gdk::MemoryFormat::R8g8b8x8);
    if let Some((previous, region)) = &region {
        builder = builder
            .set_update_texture(Some(*previous))
            .set_update_region(Some(region));
    }
    Ok(builder.build())
}

fn damage_region(rects: &[Rect]) -> gtk::cairo::Region {
    let rectangles: Vec<_> = rects
        .iter()
        .map(|rect| {
            gtk::cairo::RectangleInt::new(
                rect.x as i32,
                rect.y as i32,
                rect.width as i32,
                rect.height as i32,
            )
        })
        .collect();
    gtk::cairo::Region::create_rectangles(&rectangles)
}

/// What the UI thread spent turning frames into textures during one report period. Logged when the
/// period ends and when the texture is dropped (the session ended).
#[derive(Default)]
struct PresentStats {
    reporter: Reporter,
    counters: PresentCounters,
}

/// The counters of [`PresentStats`], kept apart so resetting them never runs its `Drop`.
#[derive(Default)]
struct PresentCounters {
    /// `take_update`: waiting for the frame lock and refreshing the writer's buffer.
    take: Timing,
    /// Wrapping the pixels in a texture.
    build: Timing,
    full_copies: u64,
    copied_bytes: u64,
    /// Where the frame buffers live (`memory`, `udmabuf`, `gbm`).
    buffers: &'static str,
}

impl PresentStats {
    fn record(&mut self, take: Duration, build: Duration, cost: TakeCost, buffers: &'static str) {
        // A period starts with its first frame, so idle time before it doesn't dilute the rates.
        if self.counters.take.count() == 0 {
            self.reporter.restart();
        }
        let c = &mut self.counters;
        c.take.record(take);
        c.build.record(build);
        c.full_copies += u64::from(cost.full);
        c.copied_bytes += cost.bytes as u64;
        c.buffers = buffers;
        if let Some(elapsed) = self.reporter.due() {
            self.report(elapsed);
        }
    }

    fn report(&mut self, elapsed: Duration) {
        let c = std::mem::take(&mut self.counters);
        let textures = c.take.count();
        if textures == 0 {
            return;
        }
        let seconds = elapsed.as_secs_f64().max(0.001);
        tracing::info!(
            seconds = format_args!("{seconds:.1}"),
            textures_per_s = format_args!("{:.1}", textures as f64 / seconds),
            take = %c.take,
            build = %c.build,
            full_copies = c.full_copies,
            copied_mb_per_s = format_args!("{:.1}", c.copied_bytes as f64 / 1e6 / seconds),
            buffers = c.buffers,
            "frame presentation"
        );
    }
}

impl Drop for PresentStats {
    fn drop(&mut self) {
        let elapsed = self.reporter.restart();
        self.report(elapsed);
    }
}
