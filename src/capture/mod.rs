//! Local microphones and cameras, through PipeWire.
//!
//! One PipeWire thread serves the whole application ([`Capture::shared`]): it keeps the list of
//! microphones (`Audio/Source` nodes) and cameras (`Video/Source` nodes), and runs the streams the
//! sessions open. The UI reads the device lists; sessions open streams. Nothing here uses GTK.
//!
//! Devices are identified by their PipeWire node name (`node.name`), which stays the same when a
//! device is unplugged and plugged in again.

use std::collections::HashMap;
use std::fmt;
use std::ops::{Index, IndexMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::sync::LockExt;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

mod controls;
mod format;
#[cfg(test)]
mod live_tests;
mod thread;

pub use controls::{Allowed, Control, ControlInfo, Controls};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    Microphone,
    Camera,
}

impl DeviceKind {
    /// What to call a device of this kind in a sentence: "microphone" or "camera".
    pub fn noun(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::Camera => "camera",
        }
    }

    /// What to call it in a title: "Microphone" or "Camera".
    pub fn title(self) -> &'static str {
        match self {
            Self::Microphone => "Microphone",
            Self::Camera => "Camera",
        }
    }
}

/// Every device kind, microphone first (the order the header shows them).
pub const KINDS: [DeviceKind; 2] = [DeviceKind::Microphone, DeviceKind::Camera];

/// One value for each device kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PerKind<T>([T; 2]);

impl<T> PerKind<T> {
    pub fn new(make: impl FnMut(DeviceKind) -> T) -> Self {
        Self(KINDS.map(make))
    }

    /// Each kind with its value, microphone first.
    pub fn iter(&self) -> impl Iterator<Item = (DeviceKind, &T)> {
        KINDS.into_iter().zip(&self.0)
    }
}

impl<T> Index<DeviceKind> for PerKind<T> {
    type Output = T;

    fn index(&self, kind: DeviceKind) -> &T {
        &self.0[kind_index(kind)]
    }
}

impl<T> IndexMut<DeviceKind> for PerKind<T> {
    fn index_mut(&mut self, kind: DeviceKind) -> &mut T {
        &mut self.0[kind_index(kind)]
    }
}

fn kind_index(kind: DeviceKind) -> usize {
    match kind {
        DeviceKind::Microphone => 0,
        DeviceKind::Camera => 1,
    }
}

/// A device found on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// PipeWire node name: stable across replugs; what a [`DeviceChoice::Device`] holds.
    pub id: String,
    /// Human-readable name (`node.description`, else `node.nick`, else the node name).
    pub name: String,
}

/// The devices present now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceList {
    pub microphones: Vec<Device>,
    pub cameras: Vec<Device>,
    /// Node name of the system default microphone (`default.audio.source`), if known.
    pub default_microphone: Option<String>,
    /// Node name of the system default camera (`default.video.source`), else the first camera.
    pub default_camera: Option<String>,
}

impl DeviceList {
    pub fn devices(&self, kind: DeviceKind) -> &[Device] {
        match kind {
            DeviceKind::Microphone => &self.microphones,
            DeviceKind::Camera => &self.cameras,
        }
    }

    /// The device `choice` designates now, if it is present.
    pub fn resolve(&self, kind: DeviceKind, choice: &DeviceChoice) -> Option<&Device> {
        let devices = self.devices(kind);
        let id = match choice {
            DeviceChoice::Default => match kind {
                DeviceKind::Microphone => self.default_microphone.as_deref(),
                DeviceKind::Camera => self.default_camera.as_deref(),
            }
            .or_else(|| devices.first().map(|device| device.id.as_str()))?,
            DeviceChoice::Device(id) => id.as_str(),
        };
        devices.iter().find(|device| device.id == id)
    }
}

/// Which device to use: the system default, or a specific one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum DeviceChoice {
    /// The system default, followed when it changes.
    #[default]
    Default,
    /// A PipeWire node name ([`Device::id`]).
    Device(String),
}

impl fmt::Display for DeviceChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("default"),
            Self::Device(id) => f.write_str(id),
        }
    }
}

/// Pixel layout of camera frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// Motion JPEG: each frame is one JPEG image.
    Mjpeg,
    /// Packed 4:2:2, `width * 2` bytes per row.
    Yuy2,
    /// Planar 4:2:0, a Y plane then interleaved UV.
    Nv12,
    /// Planar 4:2:0, Y, U and V planes.
    I420,
}

/// One format a camera can deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CameraFormat {
    pub pixel: PixelFormat,
    pub width: u32,
    pub height: u32,
    /// Frame rate as a fraction, frames per second = `fps_num / fps_den`.
    pub fps_num: u32,
    pub fps_den: u32,
}

/// Receives chunks of captured audio on the PipeWire thread.
pub type ByteSink = Box<dyn FnMut(&[u8]) + Send>;

/// Where camera frames go, called on the PipeWire thread.
pub struct CameraSink {
    /// Whether a frame would be used now. Asked before a frame is copied; a frame nobody wants is
    /// dropped without touching its pixels.
    pub wanted: Box<dyn Fn() -> bool + Send>,
    /// A whole JPEG for [`PixelFormat::Mjpeg`], tightly packed planes (no row padding) for raw
    /// formats.
    pub deliver: Box<dyn FnMut(Vec<u8>) + Send>,
}

/// Told why a stream stopped by itself after it opened: an error, PipeWire closing it, or the
/// connection to PipeWire ending. Called at most once, on the PipeWire thread, and never for a stream
/// closed by dropping it. It must not block, nor drop the [`CaptureStream`] there: dropping one waits
/// for the PipeWire thread.
pub type EndSink = Box<dyn FnOnce(String) + Send>;

/// How long after a start attempt PipeWire is tried again.
const RESTART_BACKOFF: Duration = Duration::from_secs(30);
/// How long opening a stream or listing formats waits for the PipeWire thread to be ready.
const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// State shared between the PipeWire thread and the handles. It outlives a thread: a restarted
/// thread fills the same lists, and watchers stay subscribed.
#[derive(Default)]
struct Shared {
    devices: Mutex<DeviceList>,
    /// Display names of every device seen, so one that was unplugged can still be named.
    names: Mutex<HashMap<(DeviceKind, String), String>>,
    watchers: Mutex<Vec<async_channel::Sender<()>>>,
}

impl Shared {
    /// Makes `list` the devices present, remembers their names and wakes the watchers, unless
    /// nothing changed.
    fn publish(&self, list: DeviceList) {
        {
            let mut current = self.devices.locked();
            if *current == list {
                return;
            }
            tracing::debug!(
                microphones = list.microphones.len(),
                cameras = list.cameras.len(),
                "device list changed"
            );
            let mut names = self.names.locked();
            for kind in [DeviceKind::Microphone, DeviceKind::Camera] {
                for device in list.devices(kind) {
                    names.insert((kind, device.id.clone()), device.name.clone());
                }
            }
            *current = list;
        }
        self.notify();
    }

    /// Tells every watcher the device list changed, forgetting those that went away.
    fn notify(&self) {
        let mut watchers = self.watchers.locked();
        // A full channel already holds an unread notification, which is enough.
        watchers.retain(|watcher| {
            !watcher.is_closed() && {
                let _ = watcher.try_send(());
                true
            }
        });
    }
}

/// Whether the PipeWire thread has listed the registry yet, or failed to.
#[derive(Default)]
struct Readiness {
    outcome: Mutex<Option<Result<(), String>>>,
    changed: Condvar,
}

impl Readiness {
    /// Records the outcome unless there is one already. Returns whether it was recorded.
    fn set(&self, outcome: Result<(), String>) -> bool {
        let mut slot = self.outcome.locked();
        let first = slot.is_none();
        if first {
            *slot = Some(outcome);
            self.changed.notify_all();
        }
        first
    }

    fn wait(&self, timeout: Duration) -> anyhow::Result<()> {
        let slot = self.outcome.locked();
        let (slot, _) = self
            .changed
            .wait_timeout_while(slot, timeout, |outcome| outcome.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*slot {
            Some(Ok(())) => Ok(()),
            Some(Err(message)) => Err(anyhow::anyhow!("{message}")),
            None => Err(anyhow::anyhow!("PipeWire did not answer in time")),
        }
    }
}

struct CaptureInner {
    commands: pipewire::channel::Sender<thread::Command>,
    shared: Arc<Shared>,
    readiness: Arc<Readiness>,
    /// False once the PipeWire thread has ended.
    alive: Arc<AtomicBool>,
    next_id: AtomicU64,
}

/// The one set of device lists, and the current thread's handle with when it was started.
static DEVICES: LazyLock<Arc<Shared>> = LazyLock::new(Arc::default);
static SLOT: Mutex<Slot> = Mutex::new(Slot {
    capture: None,
    started: None,
});

struct Slot {
    capture: Option<Capture>,
    started: Option<Instant>,
}

/// Handle to the application's PipeWire thread. Cheap to clone.
#[derive(Clone)]
pub struct Capture {
    inner: Arc<CaptureInner>,
}

impl fmt::Debug for Capture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Capture").finish_non_exhaustive()
    }
}

impl Capture {
    /// The application's PipeWire connection. The first call starts the PipeWire thread in the
    /// background and returns its handle at once, without waiting: [`Self::devices`] is empty until
    /// the thread has seen the registry, and [`Self::watch`] subscribers are told then.
    ///
    /// If the thread can't connect (logged once) or ends later, it is started again by a call at
    /// least 30 s after the last start. Calls before that return `None`: PipeWire is unavailable.
    pub fn shared() -> Option<Self> {
        let mut slot = SLOT.locked();
        if let Some(capture) = &slot.capture
            && capture.inner.alive.load(Ordering::SeqCst)
        {
            return Some(capture.clone());
        }
        if slot
            .started
            .is_some_and(|at| at.elapsed() < RESTART_BACKOFF)
        {
            return None;
        }
        slot.started = Some(Instant::now());
        match thread::spawn(Arc::clone(&DEVICES)) {
            Ok(capture) => {
                slot.capture = Some(capture.clone());
                Some(capture)
            }
            Err(error) => {
                slot.capture = None;
                tracing::warn!("PipeWire is unavailable, so no microphone or camera: {error:#}");
                None
            }
        }
    }

    /// Looks at the devices present now without copying the list.
    pub fn with_devices<R>(&self, look: impl FnOnce(&DeviceList) -> R) -> R {
        look(&self.inner.shared.devices.locked())
    }

    /// The devices present now. Empty until the PipeWire thread has seen the registry once.
    pub fn devices(&self) -> DeviceList {
        self.with_devices(DeviceList::clone)
    }

    /// The display name `id` had when it was last seen, also when it is gone.
    pub fn device_name(&self, kind: DeviceKind, id: &str) -> Option<String> {
        self.inner
            .shared
            .names
            .locked()
            .get(&(kind, id.to_owned()))
            .cloned()
    }

    /// A channel that receives `()` after every change of [`Self::devices`]. Each call makes a new
    /// subscriber; dropping the receiver unsubscribes.
    pub fn watch(&self) -> async_channel::Receiver<()> {
        let (tx, rx) = async_channel::bounded(1);
        self.inner.shared.watchers.locked().push(tx);
        rx
    }

    /// Records from a microphone: 16-bit signed little-endian PCM, interleaved, at `rate` and
    /// `channels`, delivered to `on_audio` from the PipeWire thread in whatever chunk sizes arrive.
    /// PipeWire converts the device's format. `target` is the node name ([`Device::id`]) of the
    /// microphone, or `None` to follow the system default as it changes. A named microphone that
    /// goes away ends the stream (`ended`); it is not replaced by another. Dropping the stream
    /// closes the device. Blocks for at most about 8 s, 5 of them only while PipeWire is starting.
    ///
    /// # Errors
    ///
    /// The named device is missing, or the stream could not be created.
    pub fn open_microphone(
        &self,
        target: Option<&str>,
        rate: u32,
        channels: u16,
        on_audio: ByteSink,
        ended: EndSink,
    ) -> anyhow::Result<CaptureStream> {
        let id =
            self.start_microphone(target.map(str::to_owned), rate, channels, on_audio, ended)?;
        Ok(CaptureStream {
            id,
            capture: self.clone(),
        })
    }

    /// Streams camera `device_id` (a node name, [`Device::id`]) in exactly `format`, each frame
    /// going to `sink` from the PipeWire thread. A camera that goes away ends the stream (`ended`).
    /// Dropping the stream closes the device. Blocks for at most about 8 s, 5 of them only while
    /// PipeWire is starting.
    ///
    /// # Errors
    ///
    /// No such camera, or the stream could not be created.
    pub fn open_camera(
        &self,
        device_id: &str,
        format: CameraFormat,
        sink: CameraSink,
        ended: EndSink,
    ) -> anyhow::Result<CaptureStream> {
        let id = self.start_camera(device_id.to_owned(), format, sink, ended)?;
        Ok(CaptureStream {
            id,
            capture: self.clone(),
        })
    }

    /// Waits until the PipeWire thread has listed the registry (or failed).
    fn await_ready(&self) -> anyhow::Result<()> {
        self.inner.readiness.wait(READY_TIMEOUT)
    }
}

/// An open microphone or camera. Dropping it closes the device on the PipeWire thread and waits
/// (at most 1 s) for that.
pub struct CaptureStream {
    id: u64,
    capture: Capture,
}

impl fmt::Debug for CaptureStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureStream")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Drop for CaptureStream {
    fn drop(&mut self) {
        self.capture.close(self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_kind_indexes_by_kind() {
        let mut values = PerKind::new(|kind| kind == DeviceKind::Camera);
        assert!(values[DeviceKind::Camera] && !values[DeviceKind::Microphone]);
        values[DeviceKind::Microphone] = true;
        assert!(values.iter().all(|(_, on)| *on));
    }
}
