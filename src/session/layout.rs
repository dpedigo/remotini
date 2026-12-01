//! Monitor layout normalization: turns what the UI wants into what RDP can express.
//!
//! The pure logic here is ported from IronRDP's viewer (`multimon.rs`), with two differences: the primary
//! monitor is always the first spec (the UI decides), and the output keeps the input order.

use std::fmt;

use ironrdp::displaycontrol::pdu::{DisplayControlMonitorLayout, MonitorLayoutEntry};
use ironrdp::pdu::gcc::{ClientMonitorData, MONITOR_COUNT_MAX, Monitor, MonitorFlags};

use super::{MonitorSpec, Rect};

/// The largest virtual desktop dimension the server accepts (MS-RDPBCGR 2.2.1.3.6).
pub(super) const MAX_DESKTOP_DIMENSION: u32 = 32766;

pub(super) fn saturating_u16(value: u32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LayoutError {
    NoMonitors,
    TooMany(usize),
    /// A monitor is smaller or larger than MS-RDPEDISP allows.
    InvalidSize {
        index: usize,
        width: u32,
        height: u32,
    },
    /// The virtual desktop exceeds [`MAX_DESKTOP_DIMENSION`].
    TooLarge {
        width: i64,
        height: i64,
    },
    /// The normalized layout was rejected by the Display Control PDU validation.
    Rejected(String),
}

impl fmt::Display for LayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoMonitors => write!(f, "no monitors requested"),
            Self::TooMany(count) => write!(
                f,
                "{count} monitors requested; at most {MONITOR_COUNT_MAX} are supported"
            ),
            Self::InvalidSize {
                index,
                width,
                height,
            } => write!(
                f,
                "monitor {index} is {width}x{height}; each dimension must be within 200..=8192 (the width is rounded down to even)"
            ),
            Self::TooLarge { width, height } => write!(
                f,
                "combined desktop of {width}x{height} exceeds the maximum of {MAX_DESKTOP_DIMENSION} pixels per dimension"
            ),
            Self::Rejected(reason) => write!(f, "invalid monitor layout: {reason}"),
        }
    }
}

impl std::error::Error for LayoutError {}

/// A normalized monitor layout, ready to be advertised at connect time or sent over Display Control.
///
/// The first monitor is the primary. Rectangles are in framebuffer coordinates (the bounding box of all
/// monitors starts at (0, 0)) and keep the order of the input specs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MonitorPlan {
    desktop: (u32, u32),
    rects: Vec<Rect>,
    /// The primary's desktop scale factor, clamped to 100..=500.
    scale: u32,
    layout: DisplayControlMonitorLayout,
}

impl MonitorPlan {
    /// Size of the bounding box, i.e. the remote desktop size.
    pub fn desktop(&self) -> (u32, u32) {
        self.desktop
    }

    /// Framebuffer rectangle of each monitor, in input order.
    pub fn rects(&self) -> &[Rect] {
        &self.rects
    }

    /// The adjusted desktop scale factor in percent.
    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// The Display Control request for this layout (positions relative to the primary).
    pub fn display_control_layout(&self) -> &DisplayControlMonitorLayout {
        &self.layout
    }

    /// GCC Client Monitor Data: positions relative to the primary at (0, 0), inclusive right/bottom.
    pub fn client_monitor_data(&self) -> ClientMonitorData {
        let (base_x, base_y) = self.primary_origin();
        let monitors = self
            .rects
            .iter()
            .enumerate()
            .map(|(index, rect)| {
                let left = to_i32(rect.x) - base_x;
                let top = to_i32(rect.y) - base_y;
                Monitor {
                    left,
                    top,
                    right: left + to_i32(rect.width) - 1,
                    bottom: top + to_i32(rect.height) - 1,
                    flags: if index == 0 {
                        MonitorFlags::PRIMARY
                    } else {
                        MonitorFlags::empty()
                    },
                }
            })
            .collect();
        ClientMonitorData { monitors }
    }

    fn primary_origin(&self) -> (i32, i32) {
        self.rects
            .first()
            .map_or((0, 0), |rect| (to_i32(rect.x), to_i32(rect.y)))
    }
}

/// Lossless: every coordinate is bounded by [`MAX_DESKTOP_DIMENSION`].
fn to_i32(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// A monitor rectangle with exclusive right and bottom edges.
#[derive(Debug, Clone, Copy)]
struct Placed {
    x: i64,
    y: i64,
    w: i64,
    h: i64,
}

impl Placed {
    fn right(&self) -> i64 {
        self.x + self.w
    }

    fn bottom(&self) -> i64 {
        self.y + self.h
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    /// Shares an edge or a corner; also true for overlapping rectangles.
    fn touches(&self, other: &Self) -> bool {
        self.x <= other.right()
            && other.x <= self.right()
            && self.y <= other.bottom()
            && other.y <= self.bottom()
    }
}

/// Normalizes `specs` (the first is the primary) into a [`MonitorPlan`].
///
/// Widths are rounded down to even before placement so neighbours stay adjacent. Reported positions are
/// kept only when all scale factors are equal and the rectangles tile (no overlap, every monitor reachable
/// from every other through shared edges or corners); otherwise the monitors are placed left to right in
/// the given order with tops at 0.
pub(super) fn plan(specs: &[MonitorSpec]) -> Result<MonitorPlan, LayoutError> {
    let Some(primary) = specs.first() else {
        return Err(LayoutError::NoMonitors);
    };
    if MONITOR_COUNT_MAX < specs.len() {
        return Err(LayoutError::TooMany(specs.len()));
    }

    let mut reported = Vec::with_capacity(specs.len());
    for (index, spec) in specs.iter().enumerate() {
        let even_width = spec.width & !1;
        // A size the display control adjustment would clamp is outside what the server accepts.
        if MonitorLayoutEntry::adjust_display_size(spec.width, spec.height)
            != (even_width, spec.height)
        {
            return Err(LayoutError::InvalidSize {
                index,
                width: spec.width,
                height: spec.height,
            });
        }
        reported.push(Placed {
            x: i64::from(spec.x),
            y: i64::from(spec.y),
            w: i64::from(even_width),
            h: i64::from(spec.height),
        });
    }

    let scale = MonitorLayoutEntry::adjust_desktop_scale_factor(primary.scale);
    let same_scale = specs
        .iter()
        .all(|spec| MonitorLayoutEntry::adjust_desktop_scale_factor(spec.scale) == scale);

    let shifted = close_rounding_gaps(specs, &reported);
    let placed = if !same_scale {
        tracing::warn!("monitors have different scale factors; placing them in a horizontal strip");
        strip(&reported)
    } else if tiles(&shifted) {
        shifted
    } else {
        tracing::warn!(
            "monitor positions overlap or do not touch; placing them in a horizontal strip"
        );
        strip(&reported)
    };

    let min_left = placed.iter().map(|rect| rect.x).min().unwrap_or(0);
    let min_top = placed.iter().map(|rect| rect.y).min().unwrap_or(0);
    let max_right = placed.iter().map(Placed::right).max().unwrap_or(0);
    let max_bottom = placed.iter().map(Placed::bottom).max().unwrap_or(0);
    let (width, height) = (max_right - min_left, max_bottom - min_top);
    let max = i64::from(MAX_DESKTOP_DIMENSION);
    if max < width || max < height {
        return Err(LayoutError::TooLarge { width, height });
    }

    // INVARIANT: the desktop fits in `MAX_DESKTOP_DIMENSION`, so everything below fits in `u32`.
    let to_u32 = |value: i64| u32::try_from(value).unwrap_or(u32::MAX);
    let rects: Vec<Rect> = placed
        .iter()
        .map(|rect| Rect {
            x: to_u32(rect.x - min_left),
            y: to_u32(rect.y - min_top),
            width: to_u32(rect.w),
            height: to_u32(rect.h),
        })
        .collect();

    let layout = build_display_control_layout(&placed, scale)?;
    Ok(MonitorPlan {
        desktop: (to_u32(width), to_u32(height)),
        rects,
        scale,
        layout,
    })
}

fn build_display_control_layout(
    placed: &[Placed],
    scale: u32,
) -> Result<DisplayControlMonitorLayout, LayoutError> {
    let rejected = |error: ironrdp::core::EncodeError| LayoutError::Rejected(error.to_string());
    let (base_x, base_y) = placed.first().map_or((0, 0), |rect| (rect.x, rect.y));
    let mut entries = Vec::with_capacity(placed.len());
    for (index, rect) in placed.iter().enumerate() {
        let (w, h) = (
            u32::try_from(rect.w).unwrap_or(u32::MAX),
            u32::try_from(rect.h).unwrap_or(u32::MAX),
        );
        let entry = if index == 0 {
            MonitorLayoutEntry::new_primary(w, h)
        } else {
            MonitorLayoutEntry::new_secondary(w, h)
        }
        .map_err(rejected)?;
        // Bounded by the desktop size check, so these fit in `i32`.
        let left = i32::try_from(rect.x - base_x).unwrap_or(0);
        let top = i32::try_from(rect.y - base_y).unwrap_or(0);
        entries.push(
            entry
                .with_position(left, top)
                .and_then(|entry| entry.with_desktop_scale_factor(scale))
                .map_err(rejected)?,
        );
    }
    DisplayControlMonitorLayout::new(&entries).map_err(rejected)
}

/// Moves monitors left so that those which met the right edge of a monitor before its width was rounded
/// down still meet it.
fn close_rounding_gaps(specs: &[MonitorSpec], rects: &[Placed]) -> Vec<Placed> {
    let mut order: Vec<usize> = (0..rects.len()).collect();
    order.sort_by_key(|&index| rects.get(index).map(|rect| (rect.x, rect.y)));

    let mut placed = rects.to_vec();
    for &index in &order {
        let Some(rect) = rects.get(index) else {
            continue;
        };
        let new_x = order
            .iter()
            .filter(|&&other| other != index)
            .filter_map(|&other| Some((rects.get(other)?, specs.get(other)?, placed.get(other)?)))
            .filter(|(original, spec, _)| {
                // The reported right edge of the left neighbour: its reported width is not rounded.
                let reported_right = original.x + i64::from(spec.width);
                reported_right == rect.x && original.y < rect.bottom() && rect.y < original.bottom()
            })
            .map(|(_, _, moved)| moved.right())
            .max();
        if let (Some(new_x), Some(slot)) = (new_x, placed.get_mut(index)) {
            slot.x = new_x;
        }
    }
    placed
}

/// No two rectangles overlap and the touching relation connects all of them.
fn tiles(rects: &[Placed]) -> bool {
    for (index, rect) in rects.iter().enumerate() {
        if rects
            .iter()
            .skip(index + 1)
            .any(|other| rect.overlaps(other))
        {
            return false;
        }
    }

    let mut reached = vec![false; rects.len()];
    let mut stack = vec![0usize];
    while let Some(index) = stack.pop() {
        let Some(seen) = reached.get_mut(index) else {
            continue;
        };
        if *seen {
            continue;
        }
        *seen = true;
        if let Some(rect) = rects.get(index) {
            stack.extend(
                rects
                    .iter()
                    .enumerate()
                    .filter(|(other, candidate)| {
                        !reached.get(*other).copied().unwrap_or(true) && rect.touches(candidate)
                    })
                    .map(|(other, _)| other),
            );
        }
    }
    reached.iter().all(|seen| *seen)
}

/// Places the monitors left to right in the given order with tops at 0.
fn strip(rects: &[Placed]) -> Vec<Placed> {
    let mut left = 0;
    rects
        .iter()
        .map(|rect| {
            let placed = Placed {
                x: left,
                y: 0,
                ..*rect
            };
            left += rect.w;
            placed
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(x: i32, y: i32, width: u32, height: u32) -> MonitorSpec {
        MonitorSpec {
            x,
            y,
            width,
            height,
            scale: 100,
        }
    }

    fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn gcc(plan: &MonitorPlan) -> Vec<(i32, i32, i32, i32, bool)> {
        plan.client_monitor_data()
            .monitors
            .iter()
            .map(|m| {
                (
                    m.left,
                    m.top,
                    m.right,
                    m.bottom,
                    m.flags.contains(MonitorFlags::PRIMARY),
                )
            })
            .collect()
    }

    #[test]
    fn two_side_by_side_monitors() {
        let plan = plan(&[spec(0, 0, 2560, 1440), spec(2560, 0, 2560, 1440)]).unwrap();
        assert_eq!(plan.desktop(), (5120, 1440));
        assert_eq!(
            plan.rects(),
            [rect(0, 0, 2560, 1440), rect(2560, 0, 2560, 1440)]
        );
        assert_eq!(
            gcc(&plan),
            [(0, 0, 2559, 1439, true), (2560, 0, 5119, 1439, false)]
        );
        let entries = plan.display_control_layout().monitors();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_primary());
        assert_eq!(entries[1].position(), Some((2560, 0)));
        assert_eq!(entries[1].dimensions(), (2560, 1440));
        assert_eq!(entries[1].desktop_scale_factor(), Some(100));
    }

    #[test]
    fn primary_not_leftmost() {
        let plan = plan(&[spec(2560, 0, 2560, 1440), spec(0, 0, 2560, 1440)]).unwrap();
        assert_eq!(plan.desktop(), (5120, 1440));
        assert_eq!(
            plan.rects(),
            [rect(2560, 0, 2560, 1440), rect(0, 0, 2560, 1440)]
        );
        assert_eq!(
            gcc(&plan),
            [(0, 0, 2559, 1439, true), (-2560, 0, -1, 1439, false)]
        );
        let entries = plan.display_control_layout().monitors();
        assert_eq!(entries[1].position(), Some((-2560, 0)));
    }

    #[test]
    fn vertical_stack() {
        let plan = plan(&[spec(0, 1080, 1920, 1080), spec(0, 0, 1920, 1080)]).unwrap();
        assert_eq!(plan.desktop(), (1920, 2160));
        assert_eq!(
            plan.rects(),
            [rect(0, 1080, 1920, 1080), rect(0, 0, 1920, 1080)]
        );
        assert_eq!(gcc(&plan)[1], (0, -1080, 1919, -1, false));
    }

    #[test]
    fn odd_width_keeps_neighbours_adjacent() {
        let plan = plan(&[spec(0, 0, 1921, 1080), spec(1921, 0, 1920, 1080)]).unwrap();
        assert_eq!(plan.desktop(), (3840, 1080));
        assert_eq!(
            plan.rects(),
            [rect(0, 0, 1920, 1080), rect(1920, 0, 1920, 1080)]
        );
    }

    #[test]
    fn overlap_falls_back_to_strip() {
        let plan = plan(&[spec(0, 0, 1920, 1080), spec(1000, 0, 1280, 1024)]).unwrap();
        assert_eq!(plan.desktop(), (3200, 1080));
        assert_eq!(
            plan.rects(),
            [rect(0, 0, 1920, 1080), rect(1920, 0, 1280, 1024)]
        );
    }

    #[test]
    fn gap_falls_back_to_strip() {
        let plan = plan(&[spec(0, 0, 1920, 1080), spec(2100, 0, 1920, 1080)]).unwrap();
        assert_eq!(plan.desktop(), (3840, 1080));
        assert_eq!(plan.rects()[1], rect(1920, 0, 1920, 1080));
    }

    #[test]
    fn different_scales_fall_back_to_strip() {
        let mut second = spec(1920, 0, 1920, 1080);
        second.scale = 200;
        let plan = plan(&[spec(0, 600, 1920, 1080), second]).unwrap();
        assert_eq!(plan.rects()[1], rect(1920, 0, 1920, 1080));
        assert_eq!(plan.scale(), 100);
    }

    #[test]
    fn strip_keeps_the_given_order() {
        let plan = plan(&[spec(5000, 0, 1920, 1080), spec(0, 0, 1280, 1024)]).unwrap();
        assert_eq!(
            plan.rects(),
            [rect(0, 0, 1920, 1080), rect(1920, 0, 1280, 1024)]
        );
        assert!(gcc(&plan)[0].4);
    }

    #[test]
    fn too_many_monitors() {
        let specs: Vec<_> = (0..17).map(|i| spec(i * 800, 0, 800, 600)).collect();
        assert_eq!(plan(&specs).unwrap_err(), LayoutError::TooMany(17));
        assert!(plan(&specs[..16]).is_ok());
    }

    #[test]
    fn empty_is_an_error() {
        assert_eq!(plan(&[]).unwrap_err(), LayoutError::NoMonitors);
    }

    #[test]
    fn invalid_sizes() {
        assert!(matches!(
            plan(&[spec(0, 0, 100, 600)]),
            Err(LayoutError::InvalidSize { index: 0, .. })
        ));
        assert!(matches!(
            plan(&[spec(0, 0, 800, 600), spec(800, 0, 800, 9000)]),
            Err(LayoutError::InvalidSize { index: 1, .. })
        ));
    }

    #[test]
    fn too_large_desktop() {
        let specs: Vec<_> = (0..5).map(|i| spec(i * 8192, 0, 8192, 1080)).collect();
        assert!(matches!(plan(&specs), Err(LayoutError::TooLarge { .. })));
    }

    #[test]
    fn single_monitor() {
        let mut only = spec(300, -40, 1921, 1080);
        only.scale = 150;
        let plan = plan(&[only]).unwrap();
        assert_eq!(plan.desktop(), (1920, 1080));
        assert_eq!(plan.rects(), [rect(0, 0, 1920, 1080)]);
        assert_eq!(plan.scale(), 150);
        assert_eq!(gcc(&plan), [(0, 0, 1919, 1079, true)]);
    }
}
