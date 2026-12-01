//! Decides the windows of a session and the monitors to request at connect time.

use gtk::gdk;
use gtk::prelude::*;

use super::geometry::{self, PhysicalRect};
use super::window::{DEFAULT_HEIGHT, DEFAULT_WIDTH};
use crate::profiles::{InitialDisplay, Monitors};
use crate::session::MonitorSpec;

/// Approximate height of the session header bar, used to estimate the initial desktop size.
const HEADER_BAR_HEIGHT: i32 = 47;

/// What to open for a session.
pub struct SessionPlan {
    /// One entry per window, in order (the first is the primary): the local monitor the window
    /// belongs to, where it goes fullscreen. `None` for a single window that isn't tied to one.
    pub windows: Vec<Option<gdk::Monitor>>,
    pub fullscreen: bool,
    /// The desktop to ask for at connect time.
    pub display: InitialDisplay,
}

impl SessionPlan {
    pub fn new(monitors: &Monitors, fullscreen: bool) -> Self {
        let mut targets = ordered_monitors();
        match monitors {
            Monitors::Single => targets.truncate(1),
            Monitors::All => {}
            Monitors::Chosen(names) => {
                targets.retain(|monitor| {
                    monitor
                        .connector()
                        .is_some_and(|connector| names.iter().any(|name| *name == connector))
                });
                if targets.is_empty() {
                    tracing::warn!(?names, "none of the chosen monitors is connected");
                    targets = ordered_monitors();
                    targets.truncate(1);
                }
            }
        }
        if targets.is_empty() {
            return Self::windowed(Vec::new());
        }
        if fullscreen {
            Self::fullscreen(targets)
        } else {
            Self::windowed(targets)
        }
    }

    pub fn is_multi_window(&self) -> bool {
        self.windows.len() > 1
    }

    /// Normal windows of the default size, one per monitor in `targets` (at least one); the display
    /// estimate is close enough until they report back.
    fn windowed(targets: Vec<gdk::Monitor>) -> Self {
        let count = u32::try_from(targets.len()).unwrap_or(u32::MAX).max(1);
        let scale = first_monitor_scale();
        let width = geometry::to_physical(DEFAULT_WIDTH, scale);
        let height = geometry::to_physical(DEFAULT_HEIGHT - HEADER_BAR_HEIGHT, scale);
        let scale_factor = geometry::scale_percent(scale);
        let monitors = (count > 1).then(|| {
            (0..count)
                .map(|index| MonitorSpec {
                    x: i32::try_from(index.saturating_mul(width)).unwrap_or(i32::MAX),
                    y: 0,
                    width,
                    height,
                    scale: scale_factor,
                })
                .collect()
        });
        let total_width = width.saturating_mul(count);
        // A single window follows whichever monitor it is on.
        let windows = if count > 1 {
            targets.into_iter().map(Some).collect()
        } else {
            vec![None]
        };
        Self {
            windows,
            fullscreen: false,
            display: InitialDisplay {
                desktop_size: (clamp_u16(total_width), clamp_u16(height)),
                scale_factor,
                monitors,
            },
        }
    }

    /// One fullscreen window per monitor in `targets`, which must not be empty.
    fn fullscreen(targets: Vec<gdk::Monitor>) -> Self {
        let specs: Vec<MonitorSpec> = targets
            .iter()
            .map(|monitor| {
                let (rect, scale) = monitor_rect(monitor);
                tracing::info!(
                    connector = monitor.connector().as_deref().unwrap_or("?"),
                    x = rect.x,
                    y = rect.y,
                    width = rect.width,
                    height = rect.height,
                    scale,
                    "using monitor"
                );
                MonitorSpec {
                    x: rect.x,
                    y: rect.y,
                    width: rect.width,
                    height: rect.height,
                    scale: geometry::scale_percent(scale),
                }
            })
            .collect();
        let (width, height) = geometry::bounding_size(&specs);
        Self {
            display: InitialDisplay {
                scale_factor: specs[0].scale,
                monitors: (targets.len() > 1).then_some(specs),
                desktop_size: (clamp_u16(width), clamp_u16(height)),
            },
            windows: targets.into_iter().map(Some).collect(),
            fullscreen: true,
        }
    }
}

/// A local monitor, as the connect form lists it.
pub struct LocalMonitor {
    /// The connector name (`DP-1`), which identifies a chosen monitor.
    pub connector: String,
    /// The make and model, when known.
    pub description: Option<String>,
    /// Physical pixels.
    pub size: (u32, u32),
}

/// This computer's monitors that have a connector name, primary first.
pub fn local_monitors() -> Vec<LocalMonitor> {
    ordered_monitors()
        .iter()
        .filter_map(|monitor| {
            let (rect, _) = monitor_rect(monitor);
            Some(LocalMonitor {
                connector: monitor.connector()?.into(),
                description: monitor.description().map(Into::into),
                size: (rect.width, rect.height),
            })
        })
        .collect()
}

/// The display's monitors, primary first, then by position.
fn ordered_monitors() -> Vec<gdk::Monitor> {
    let Some(display) = gdk::Display::default() else {
        return Vec::new();
    };
    let monitors: Vec<gdk::Monitor> = display
        .monitors()
        .iter::<gdk::Monitor>()
        .filter_map(Result::ok)
        .collect();
    let positions: Vec<(i32, i32)> = monitors
        .iter()
        .map(|monitor| {
            let geometry = monitor.geometry();
            (geometry.x(), geometry.y())
        })
        .collect();
    geometry::primary_first_order(&positions)
        .into_iter()
        .map(|index| monitors[index].clone())
        .collect()
}

fn clamp_u16(value: u32) -> u16 {
    u16::try_from(value).unwrap_or(u16::MAX)
}

fn first_monitor_scale() -> f64 {
    gdk::Display::default()
        .and_then(|display| display.monitors().item(0))
        .and_downcast::<gdk::Monitor>()
        .map_or(1.0, |monitor| monitor.scale())
}

/// `monitor`'s rectangle in physical pixels, and its scale.
pub(super) fn monitor_rect(monitor: &gdk::Monitor) -> (PhysicalRect, f64) {
    let scale = monitor.scale();
    let g = monitor.geometry();
    (
        PhysicalRect::from_logical(g.x(), g.y(), g.width(), g.height(), scale),
        scale,
    )
}
