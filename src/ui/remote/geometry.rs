//! Pure monitor-layout computation: turns window descriptions into the monitor specs sent to the server.

use crate::session::MonitorSpec;

/// A rectangle in physical (device) pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PhysicalRect {
    /// Converts a logical rectangle (as GDK reports monitor geometry) to physical pixels.
    pub fn from_logical(x: i32, y: i32, width: i32, height: i32, scale: f64) -> Self {
        Self {
            x: (f64::from(x) * scale).round() as i32,
            y: (f64::from(y) * scale).round() as i32,
            width: to_physical(width, scale),
            height: to_physical(height, scale),
        }
    }
}

/// What the layout needs to know about one session window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowDesc {
    /// Size of the desktop view in logical pixels (0 until it has been allocated).
    pub logical_size: (i32, i32),
    /// Surface scale, fractional when the compositor provides it.
    pub scale: f64,
    /// The monitor's physical geometry, set only while the window is fullscreen on a known monitor.
    pub monitor: Option<PhysicalRect>,
}

/// Converts logical pixels to physical ones, rounding to the nearest pixel.
pub fn to_physical(logical: i32, scale: f64) -> u32 {
    // Truncation is intended: the value is rounded, non-negative and far below u32::MAX.
    (f64::from(logical) * scale).round().max(0.0) as u32
}

/// A scale factor as the percentage the RDP protocol uses.
pub fn scale_percent(scale: f64) -> u32 {
    to_physical(100, scale)
}

/// Computes the monitor list for the windows, in window order (the first window is the primary).
///
/// Returns `None` while any window has no size yet. When every window is fullscreen on a distinct
/// monitor the real monitor arrangement is used; otherwise the windows form a left-to-right row.
pub fn compute_specs(windows: &[WindowDesc]) -> Option<Vec<MonitorSpec>> {
    let sizes: Vec<(u32, u32)> = windows
        .iter()
        .map(|window| match window.monitor {
            Some(monitor) => (monitor.width, monitor.height),
            None => (
                to_physical(window.logical_size.0, window.scale),
                to_physical(window.logical_size.1, window.scale),
            ),
        })
        .collect();
    if sizes.is_empty()
        || sizes
            .iter()
            .any(|&(width, height)| width == 0 || height == 0)
    {
        return None;
    }

    let monitors: Option<Vec<PhysicalRect>> = windows.iter().map(|window| window.monitor).collect();
    let arrangement = monitors.filter(|monitors| all_distinct(monitors));

    let mut next_x = 0_i32;
    let specs = windows
        .iter()
        .zip(&sizes)
        .enumerate()
        .map(|(index, (window, &(width, height)))| {
            let (x, y) = match &arrangement {
                Some(monitors) => (monitors[index].x, monitors[index].y),
                None => {
                    let x = next_x;
                    next_x = next_x.saturating_add_unsigned(width);
                    (x, 0)
                }
            };
            MonitorSpec {
                x,
                y,
                width,
                height,
                scale: scale_percent(window.scale),
            }
        })
        .collect();
    Some(specs)
}

fn all_distinct(monitors: &[PhysicalRect]) -> bool {
    monitors.iter().enumerate().all(|(index, monitor)| {
        monitors[..index]
            .iter()
            .all(|other| (other.x, other.y) != (monitor.x, monitor.y))
    })
}

/// Window order for "all monitors": the primary first (the monitor at the origin, or else the
/// top-left-most), then the rest by position. Returns indices into `positions`.
pub fn primary_first_order(positions: &[(i32, i32)]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..positions.len()).collect();
    order.sort_by_key(|&index| positions[index]);
    if let Some(at_origin) = order.iter().position(|&index| positions[index] == (0, 0)) {
        let primary = order.remove(at_origin);
        order.insert(0, primary);
    }
    order
}

/// Size of the bounding box of the monitors.
pub fn bounding_size(specs: &[MonitorSpec]) -> (u32, u32) {
    let extent = |origin: fn(&MonitorSpec) -> i32, length: fn(&MonitorSpec) -> u32| {
        let start = specs.iter().map(origin).min().unwrap_or(0);
        let end = specs
            .iter()
            .map(|spec| i64::from(origin(spec)) + i64::from(length(spec)))
            .max()
            .unwrap_or(0);
        u32::try_from(end - i64::from(start)).unwrap_or(0)
    };
    (extent(|s| s.x, |s| s.width), extent(|s| s.y, |s| s.height))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windowed(width: i32, height: i32, scale: f64) -> WindowDesc {
        WindowDesc {
            logical_size: (width, height),
            scale,
            monitor: None,
        }
    }

    fn fullscreen(x: i32, y: i32) -> WindowDesc {
        WindowDesc {
            logical_size: (2560, 1440),
            scale: 1.0,
            monitor: Some(PhysicalRect {
                x,
                y,
                width: 2560,
                height: 1440,
            }),
        }
    }

    #[test]
    fn windows_form_a_row() {
        let specs = compute_specs(&[windowed(1280, 753, 1.0), windowed(800, 600, 2.0)]).unwrap();
        assert_eq!((specs[0].x, specs[0].y, specs[0].width), (0, 0, 1280));
        assert_eq!((specs[1].x, specs[1].y), (1280, 0));
        assert_eq!(
            (specs[1].width, specs[1].height, specs[1].scale),
            (1600, 1200, 200)
        );
    }

    #[test]
    fn fullscreen_windows_use_the_monitor_arrangement() {
        let specs = compute_specs(&[fullscreen(0, 0), fullscreen(2560, 0)]).unwrap();
        assert_eq!((specs[1].x, specs[1].y), (2560, 0));
        assert_eq!(bounding_size(&specs), (5120, 1440));
    }

    #[test]
    fn same_monitor_or_mixed_windows_fall_back_to_a_row() {
        let same = compute_specs(&[fullscreen(0, 0), fullscreen(0, 0)]).unwrap();
        assert_eq!((same[1].x, same[1].y), (2560, 0));
        let mixed = compute_specs(&[fullscreen(0, 0), windowed(1000, 500, 1.0)]).unwrap();
        assert_eq!((mixed[1].x, mixed[1].width), (2560, 1000));
    }

    #[test]
    fn fractional_scale_rounds_to_nearest_pixel() {
        let specs = compute_specs(&[windowed(1001, 753, 1.25)]).unwrap();
        assert_eq!((specs[0].width, specs[0].height), (1251, 941));
        assert_eq!(specs[0].scale, 125);
    }

    #[test]
    fn unallocated_windows_give_no_layout() {
        assert!(compute_specs(&[windowed(0, 0, 1.0)]).is_none());
        assert!(compute_specs(&[]).is_none());
    }

    #[test]
    fn primary_is_the_monitor_at_the_origin() {
        assert_eq!(
            primary_first_order(&[(2560, 0), (0, 0), (-2560, 0)]),
            [1, 2, 0]
        );
    }

    #[test]
    fn primary_without_origin_is_top_left_most() {
        assert_eq!(
            primary_first_order(&[(3000, 0), (1000, 0), (2000, 0)]),
            [1, 2, 0]
        );
    }

    #[test]
    fn monitor_geometry_scales_to_physical() {
        let rect = PhysicalRect::from_logical(1280, 0, 1280, 720, 2.0);
        assert_eq!(
            rect,
            PhysicalRect {
                x: 2560,
                y: 0,
                width: 2560,
                height: 1440
            }
        );
    }
}
