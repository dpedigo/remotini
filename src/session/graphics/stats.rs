//! Graphics counters, logged periodically so performance work starts from numbers.
//!
//! The session thread logs a `graphics traffic` line ([`GraphicsStats`]) and the UI a `frame
//! presentation` line, every [`Reporter`] interval while frames flow and once when they stop. The
//! interval is 60 s; `REMOTINI_STATS_INTERVAL` (seconds) overrides it, e.g. `5` while benchmarking.
//! The line's `pipeline` part counts graphics-pipeline commands by codec: Progressive PDUs with
//! their decoded tile updates in parentheses, uncompressed bitmaps separately, and the other codecs
//! by the updates they decode into. Zero counts are left out.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use ironrdp::core::{ReadCursor, decode_cursor};
use ironrdp::pdu::fast_path::{FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};

use super::framebuffer::Rect;

const DEFAULT_INTERVAL: Duration = Duration::from_secs(60);
const INTERVAL_VAR: &str = "REMOTINI_STATS_INTERVAL";

/// How often one kind of work ran, how long it took in total and at worst.
#[derive(Debug, Default, Clone, Copy)]
pub struct Timing {
    count: u64,
    total: Duration,
    max: Duration,
}

impl Timing {
    pub fn record(&mut self, duration: Duration) {
        self.count += 1;
        self.total += duration;
        self.max = self.max.max(duration);
    }

    pub fn count(&self) -> u64 {
        self.count
    }
}

impl fmt::Display for Timing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.count == 0 {
            return f.write_str("none");
        }
        let millis = |d: Duration| d.as_secs_f64() * 1000.0;
        write!(
            f,
            "{}x avg {:.2} ms max {:.2} ms total {:.0} ms",
            self.count,
            millis(self.total) / self.count as f64,
            millis(self.max),
            millis(self.total),
        )
    }
}

/// Decides when a periodic report is due.
#[derive(Debug)]
pub struct Reporter {
    interval: Duration,
    since: Instant,
}

impl Default for Reporter {
    fn default() -> Self {
        Self::new()
    }
}

impl Reporter {
    pub fn new() -> Self {
        static INTERVAL: OnceLock<Duration> = OnceLock::new();
        let interval =
            *INTERVAL.get_or_init(|| parse_interval(std::env::var(INTERVAL_VAR).ok().as_deref()));
        Self {
            interval,
            since: Instant::now(),
        }
    }

    /// The time since the last report, if a report is due now (the period then starts over).
    pub fn due(&mut self) -> Option<Duration> {
        let elapsed = self.since.elapsed();
        (elapsed >= self.interval).then(|| self.restart())
    }

    /// The time since the last report; the period starts over.
    pub fn restart(&mut self) -> Duration {
        let elapsed = self.since.elapsed();
        self.since = Instant::now();
        elapsed
    }
}

/// Whole seconds, at least 1; anything else means the default.
fn parse_interval(value: Option<&str>) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map_or(DEFAULT_INTERVAL, Duration::from_secs)
}

/// Fast-path updates by kind. Fragmented updates count once.
#[derive(Debug, Default, Clone, Copy)]
struct UpdateCounts {
    /// Surface commands: RemoteFX (or another negotiated codec) and frame markers.
    surface: u64,
    /// Classic bitmap updates (RLE, planar, raw).
    bitmap: u64,
    orders: u64,
    pointer: u64,
    other: u64,
}

impl UpdateCounts {
    /// Counts the updates in a fast-path output PDU; reads headers only.
    fn add_fastpath(&mut self, payload: &[u8]) {
        let mut cursor = ReadCursor::new(payload);
        if decode_cursor::<FastPathHeader>(&mut cursor).is_err() {
            return;
        }
        while !cursor.is_empty() {
            let Ok(update) = decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor) else {
                break;
            };
            if matches!(
                update.fragmentation,
                Fragmentation::Single | Fragmentation::First
            ) {
                self.add(update.update_code);
            }
        }
    }

    fn add(&mut self, code: UpdateCode) {
        let counter = match code {
            UpdateCode::SurfaceCommands => &mut self.surface,
            UpdateCode::Bitmap => &mut self.bitmap,
            UpdateCode::Orders => &mut self.orders,
            UpdateCode::HiddenPointer
            | UpdateCode::DefaultPointer
            | UpdateCode::PositionPointer
            | UpdateCode::ColorPointer
            | UpdateCode::CachedPointer
            | UpdateCode::NewPointer
            | UpdateCode::LargePointer => &mut self.pointer,
            UpdateCode::Palette | UpdateCode::Synchronize => &mut self.other,
        };
        *counter += 1;
    }
}

impl fmt::Display for UpdateCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "surface {} bitmap {} orders {} pointer {} other {}",
            self.surface, self.bitmap, self.orders, self.pointer, self.other
        )
    }
}

/// Graphics pipeline commands by kind, counted by the pipeline's handler as they are applied.
#[derive(Debug, Default)]
pub(in crate::session) struct PipelineCounters {
    pub(in crate::session) avc420: AtomicU64,
    pub(in crate::session) avc444: AtomicU64,
    /// ClearCodec, the lossless codec for text and UI.
    pub(in crate::session) clear: AtomicU64,
    pub(in crate::session) planar: AtomicU64,
    /// RemoteFX Progressive PDUs (WireToSurface2).
    pub(in crate::session) progressive: AtomicU64,
    /// Decoded tile updates emitted by those Progressive PDUs.
    pub(in crate::session) progressive_tiles: AtomicU64,
    pub(in crate::session) remotefx: AtomicU64,
    /// Real uncompressed WireToSurface1 bitmaps, not Progressive tiles.
    pub(in crate::session) uncompressed: AtomicU64,
    pub(in crate::session) alpha: AtomicU64,
    pub(in crate::session) solid_fill: AtomicU64,
    pub(in crate::session) surface_copy: AtomicU64,
    pub(in crate::session) cache_to_surface: AtomicU64,
    pub(in crate::session) frames: AtomicU64,
}

impl PipelineCounters {
    pub(in crate::session) fn add(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// The counts since the last call, as `name count` pairs, zeros left out. Progressive PDUs
    /// carry their tile count in parentheses.
    fn take(&self) -> String {
        fn push(parts: &mut Vec<String>, name: &str, count: u64) {
            if count > 0 {
                parts.push(format!("{name} {count}"));
            }
        }
        let mut parts = Vec::new();
        push(&mut parts, "frames", self.frames.swap(0, Ordering::Relaxed));
        push(&mut parts, "avc420", self.avc420.swap(0, Ordering::Relaxed));
        push(&mut parts, "avc444", self.avc444.swap(0, Ordering::Relaxed));
        push(&mut parts, "clear", self.clear.swap(0, Ordering::Relaxed));
        push(&mut parts, "planar", self.planar.swap(0, Ordering::Relaxed));
        let progressive = self.progressive.swap(0, Ordering::Relaxed);
        let tiles = self.progressive_tiles.swap(0, Ordering::Relaxed);
        if progressive > 0 || tiles > 0 {
            let mut part = format!("progressive {progressive}");
            if tiles > 0 {
                part.push_str(&format!(" ({tiles} tiles)"));
            }
            parts.push(part);
        }
        push(
            &mut parts,
            "remotefx",
            self.remotefx.swap(0, Ordering::Relaxed),
        );
        push(
            &mut parts,
            "uncompressed",
            self.uncompressed.swap(0, Ordering::Relaxed),
        );
        push(&mut parts, "alpha", self.alpha.swap(0, Ordering::Relaxed));
        push(
            &mut parts,
            "fill",
            self.solid_fill.swap(0, Ordering::Relaxed),
        );
        push(
            &mut parts,
            "copy",
            self.surface_copy.swap(0, Ordering::Relaxed),
        );
        push(
            &mut parts,
            "cache",
            self.cache_to_surface.swap(0, Ordering::Relaxed),
        );
        if parts.is_empty() {
            "none".to_owned()
        } else {
            parts.join(" ")
        }
    }
}

/// What the session thread did with graphics during one report period. Logged when the period ends
/// and when the connection ends.
#[derive(Debug, Default)]
pub(in crate::session) struct GraphicsStats {
    reporter: Reporter,
    counters: GraphicsCounters,
    /// Set when the graphics pipeline is offered.
    pipeline: Option<Arc<PipelineCounters>>,
    /// Whether dynamic channel traffic currently goes over the UDP tunnel.
    udp: bool,
}

/// The counters of [`GraphicsStats`], kept apart so resetting them never runs its `Drop`.
#[derive(Debug, Default)]
struct GraphicsCounters {
    pdus: u64,
    bytes: u64,
    updates: UpdateCounts,
    /// `ActiveStage::process` for fast-path PDUs: decompression, decoding, writing the image.
    decode: Timing,
    /// `ActiveStage::process` for X224 PDUs: virtual channels, including the graphics pipeline and
    /// its H.264 decoding.
    channels: Timing,
    /// Copying damage into the shared frame, including waiting for its lock.
    publish: Timing,
    rects: u64,
    pixels: u64,
    /// `FrameReady` events sent; the UI builds at most one texture per wakeup.
    wakeups: u64,
}

impl GraphicsCounters {
    fn is_empty(&self) -> bool {
        self.pdus == 0 && self.publish.count() == 0 && self.channels.count() == 0
    }
}

impl GraphicsStats {
    pub(in crate::session) fn new(pipeline: Option<Arc<PipelineCounters>>) -> Self {
        Self {
            reporter: Reporter::new(),
            counters: GraphicsCounters::default(),
            pipeline,
            udp: false,
        }
    }

    pub(in crate::session) fn set_udp(&mut self, udp: bool) {
        self.udp = udp;
    }

    /// An X224 PDU, which carries the virtual channels; counted only while graphics flow, so audio
    /// and clipboard traffic alone don't start a report period.
    pub(in crate::session) fn record_channel(
        &mut self,
        payload: &[u8],
        duration: Duration,
        graphics: bool,
    ) {
        if !graphics && self.counters.is_empty() {
            return;
        }
        self.begin();
        let c = &mut self.counters;
        c.bytes += payload.len() as u64;
        c.channels.record(duration);
    }

    pub(in crate::session) fn record_fastpath(&mut self, payload: &[u8], decode: Duration) {
        self.begin();
        let c = &mut self.counters;
        c.pdus += 1;
        c.bytes += payload.len() as u64;
        c.updates.add_fastpath(payload);
        c.decode.record(decode);
    }

    pub(in crate::session) fn record_publish(
        &mut self,
        rects: &[Rect],
        duration: Duration,
        woke: bool,
    ) {
        self.begin();
        let c = &mut self.counters;
        c.publish.record(duration);
        c.rects += rects.len() as u64;
        c.pixels += rects
            .iter()
            .map(|r| u64::from(r.width) * u64::from(r.height))
            .sum::<u64>();
        c.wakeups += u64::from(woke);
    }

    /// A period starts with its first event, so idle time before it doesn't dilute the rates.
    fn begin(&mut self) {
        if self.counters.is_empty() {
            self.reporter.restart();
        }
    }

    /// Logs and resets the counters if the period is over.
    pub(in crate::session) fn report_if_due(&mut self) {
        if let Some(elapsed) = self.reporter.due() {
            self.report(elapsed);
        }
    }

    fn report(&mut self, elapsed: Duration) {
        let c = std::mem::take(&mut self.counters);
        if c.is_empty() {
            return;
        }
        let seconds = elapsed.as_secs_f64().max(0.001);
        tracing::info!(
            seconds = format_args!("{seconds:.1}"),
            pdus = c.pdus,
            mbit_per_s = format_args!("{:.1}", c.bytes as f64 * 8.0 / 1e6 / seconds),
            updates = %c.updates,
            decode = %c.decode,
            channels = %c.channels,
            pipeline = %self.pipeline.as_ref().map_or_else(|| "off".to_owned(), |p| p.take()),
            transport = if self.udp { "udp" } else { "tcp" },
            publish = %c.publish,
            rects = c.rects,
            mpx_per_s = format_args!("{:.1}", c.pixels as f64 / 1e6 / seconds),
            wakeups_per_s = format_args!("{:.1}", c.wakeups as f64 / seconds),
            "graphics traffic"
        );
    }
}

impl Drop for GraphicsStats {
    fn drop(&mut self) {
        let elapsed = self.reporter.restart();
        self.report(elapsed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_parsing() {
        assert_eq!(parse_interval(None), DEFAULT_INTERVAL);
        assert_eq!(parse_interval(Some("5")), Duration::from_secs(5));
        assert_eq!(parse_interval(Some(" 7 ")), Duration::from_secs(7));
        assert_eq!(parse_interval(Some("0")), DEFAULT_INTERVAL);
        assert_eq!(parse_interval(Some("soon")), DEFAULT_INTERVAL);
    }

    #[test]
    fn timing_display() {
        let mut timing = Timing::default();
        assert_eq!(timing.to_string(), "none");
        timing.record(Duration::from_millis(1));
        timing.record(Duration::from_millis(3));
        assert_eq!(timing.to_string(), "2x avg 2.00 ms max 3.00 ms total 4 ms");
    }

    #[test]
    fn reporting_resets_without_recursing() {
        let mut stats = GraphicsStats::default();
        stats.record_publish(
            &[Rect {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
            }],
            Duration::ZERO,
            true,
        );
        stats.report(Duration::from_secs(1));
        assert!(stats.counters.is_empty());
        stats.record_fastpath(&[], Duration::from_millis(1));
        drop(stats); // reports the remainder once
    }

    #[test]
    fn counts_fastpath_updates_by_kind() {
        // Fast-path header (action 0, total length 10 in one byte), then two updates:
        // surface commands with 2 data bytes, and a default-pointer update with none.
        let payload = [0x00, 0x0A, 0x04, 0x02, 0x00, 0xAA, 0xBB, 0x06, 0x00, 0x00];
        let mut counts = UpdateCounts::default();
        counts.add_fastpath(&payload);
        assert_eq!((counts.surface, counts.pointer, counts.bitmap), (1, 1, 0));
    }

    #[test]
    fn pipeline_line_shows_progressive_tiles_and_omits_zeros() {
        let counters = PipelineCounters::default();
        assert_eq!(counters.take(), "none");
        PipelineCounters::add(&counters.progressive);
        PipelineCounters::add(&counters.progressive_tiles);
        PipelineCounters::add(&counters.progressive_tiles);
        PipelineCounters::add(&counters.uncompressed);
        assert_eq!(counters.take(), "progressive 1 (2 tiles) uncompressed 1");
        assert_eq!(counters.take(), "none");
    }
}
