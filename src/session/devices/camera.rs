//! Camera redirection (MS-RDPECAM): the `RDCamera_Device_Enumerator` channel and one device channel
//! for the camera that is offered.
//!
//! The enumeration channel advertises a device named after the local camera from the start of the
//! connection, whether the user has the camera on or not. Switching devices removes the old one and
//! adds the new one. A camera picked as the system default is kept while Windows streams from it and
//! it is still there: a new default takes over when the stream stops, so a call doesn't lose its
//! camera because another one was plugged in. The local camera is only opened while Windows streams
//! from it and the camera is on; while Windows streams and the camera is off, remote apps get black
//! frames.
//!
//! Windows can read the camera's settings (brightness, focus, ...) through MS-RDPECAM version 2
//! properties ([`properties`]), and change them while the camera is on. They are read with the
//! formats, again whenever the camera opens and after each change, and Windows is answered from
//! that copy, so its questions never wait for the device. Changes go to the local camera and stay,
//! as with Windows' own client.
//!
//! [`Camera`] outlives reconnects; [`CameraLink`] belongs to one connection and does the work on its
//! active stage.

mod properties;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::sync::LockExt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp::dvc::DrdynvcClient;
use ironrdp::session::ActiveStage;
use ironrdp::svc::SvcMessage;
use ironrdp_rdpecam::pdu::{
    DeviceDescriptor, MediaFormat, MediaType, PropertyDescription, PropertyId, PropertySet,
    PropertyValue, StartStreamInfo,
};
use ironrdp_rdpecam::{
    CameraBackend, CameraRedirectionSession, ENUMERATION_CHANNEL_NAME, EnumerationClient,
    ErrorCode, RedirectedDevice, SampleSink, SampleUplink, StreamDescription,
};
use tokio::sync::Notify;

use self::properties::Properties;
use super::uplink::Uplink;
use super::{
    ActivityReporter, CaptureWish, Offloaded, Paced, Valve, ValveHandle, Worker, find_device,
    is_present, reopen_at, shared_capture, stopped_message,
};
use crate::capture::{
    CameraFormat, CameraSink, Capture, CaptureStream, Device, DeviceChoice, PixelFormat,
};
use crate::session::{DeviceKind, SessionEvent};

/// The only stream a camera has.
const STREAM_INDEX: u8 = 0;
/// Most media types offered to the server.
const MAX_MEDIA_TYPES: usize = 32;
/// Most frame rates offered for one format and size.
const RATES_PER_SIZE: usize = 2;
/// Uncompressed frames are large (a 1280x720 YUY2 frame is 1.8 MB). Beyond this many pixels they are
/// only offered when the camera has no MJPEG at all.
const RAW_PIXELS_WITH_MJPEG: u32 = 640 * 480;
const RAW_PIXELS_WITHOUT_MJPEG: u32 = 1280 * 720;
/// The size the server gets as the current media type when the camera has it, and the lowest frame
/// rate worth defaulting to.
const DEFAULT_PIXELS: u32 = 1280 * 720;
const DEFAULT_MIN_FPS: u32 = 15;

/// The shared state of the camera. Cheap to clone.
#[derive(Clone)]
pub(in crate::session) struct Camera {
    inner: Arc<Inner>,
}

struct Inner {
    reporter: ActivityReporter,
    status: Mutex<Status>,
    /// Numbers the device channels, which must be unique for the whole session.
    next_channel: AtomicU32,
    /// Numbers the redirected devices, to tell their reports apart.
    next_generation: AtomicU64,
    /// The formats each camera offered, by device id. A camera is advertised only once its formats
    /// are here, so the server's questions never wait for the device.
    formats: Mutex<HashMap<String, Arc<Vec<Offered>>>>,
    /// Cameras whose formats are being read or could not be read, by device id.
    fetches: Mutex<HashMap<String, Fetch>>,
    /// The settings of each camera as last read or changed, by device id.
    properties: Mutex<HashMap<String, Properties>>,
    /// Woken when the session loop should look at the camera again: a read of formats ended,
    /// Windows stopped a stream (a new default camera may take over), or a stopped stream is to be
    /// opened again. Shared with the microphone.
    recheck: Arc<Notify>,
    /// One black frame for each format, made when first needed.
    black: Mutex<HashMap<CameraFormat, Option<Arc<Vec<u8>>>>>,
    /// Opens and closes local cameras and reads their formats, which can take seconds and must not
    /// hold up the session loop.
    worker: Worker,
    /// Reads cameras' settings again after Windows changes them, apart from `worker` so the reads
    /// don't hold up opening and closing.
    settings: Worker,
}

/// What the camera on now is doing.
#[derive(Default)]
struct Status {
    /// The redirected device the rest describes; 0 for none.
    generation: u64,
    /// Windows streams from it, whether the camera is on or not.
    requested: bool,
    /// The camera is on and the local camera is open and delivering.
    live: bool,
    problem: Option<String>,
}

impl Camera {
    pub(in crate::session) fn new(
        events: async_channel::Sender<SessionEvent>,
        recheck: Arc<Notify>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                reporter: ActivityReporter::new(DeviceKind::Camera, events),
                status: Mutex::new(Status::default()),
                next_channel: AtomicU32::new(0),
                next_generation: AtomicU64::new(1),
                formats: Mutex::new(HashMap::new()),
                fetches: Mutex::new(HashMap::new()),
                properties: Mutex::new(HashMap::new()),
                recheck,
                black: Mutex::new(HashMap::new()),
                worker: Worker::new("camera-control"),
                settings: Worker::new("camera-settings"),
            }),
        }
    }

    pub(in crate::session) fn link(&self, uplink: &Uplink) -> CameraLink {
        CameraLink {
            camera: self.clone(),
            session: CameraRedirectionSession::new(),
            devices: Arc::default(),
            samples: uplink.samples(),
            current: None,
            formats_retry: None,
        }
    }

    fn update(&self, change: impl FnOnce(&mut Status)) {
        let mut status = self.inner.status.locked();
        change(&mut status);
        self.inner
            .reporter
            .report(status.requested, status.live, status.problem.clone());
    }

    /// The camera offered is now device `generation` (0: none), not streaming yet.
    fn retarget(&self, generation: u64, problem: Option<String>) {
        self.update(|status| {
            *status = Status {
                generation,
                requested: false,
                live: false,
                problem,
            };
        });
    }

    /// What device `generation` is doing; ignored once another device took its place.
    fn report_stream(&self, generation: u64, requested: bool, live: bool, problem: Option<String>) {
        self.update(|status| {
            if status.generation == generation {
                status.requested = requested;
                status.live = live;
                status.problem = problem;
            }
        });
    }

    fn cached_formats(&self, device_id: &str) -> Option<Arc<Vec<Offered>>> {
        self.inner.formats.locked().get(device_id).cloned()
    }

    /// One black frame of `format`, made the first time it is asked for. `None` if it can't be made.
    fn cached_black_frame(&self, format: &CameraFormat) -> Option<Arc<Vec<u8>>> {
        self.inner
            .black
            .locked()
            .entry(*format)
            .or_insert_with(|| black_frame(format).map(Arc::new))
            .clone()
    }

    fn cache_formats(&self, device_id: &str, offered: &Arc<Vec<Offered>>) {
        self.inner
            .formats
            .locked()
            .insert(device_id.to_owned(), Arc::clone(offered));
    }

    /// Whether the formats of `device` are known, and if not, starts reading them in the
    /// background (once) and wakes the session loop when that ends.
    fn formats_state(&self, device: &Device) -> FormatsState {
        if self.cached_formats(&device.id).is_some() {
            return FormatsState::Ready;
        }
        let mut fetches = self.inner.fetches.locked();
        match fetch_step(fetches.get(&device.id), Instant::now()) {
            FetchStep::Wait => FormatsState::Reading,
            FetchStep::Failed { message, retry_at } => FormatsState::Failed { message, retry_at },
            FetchStep::Start => {
                fetches.insert(device.id.clone(), Fetch::Reading);
                drop(fetches);
                let (camera, device) = (self.clone(), device.clone());
                self.inner.worker.run(move || {
                    let outcome = read_formats(&device);
                    // Before the camera is offered: Windows asks for the settings once, right after
                    // it activates the camera.
                    if outcome.is_ok() {
                        camera.read_properties(&device);
                    }
                    let mut fetches = camera.inner.fetches.locked();
                    match outcome {
                        Ok(offered) => {
                            camera.cache_formats(&device.id, &offered);
                            fetches.remove(&device.id);
                        }
                        Err(message) => {
                            fetches.insert(
                                device.id.clone(),
                                Fetch::Failed {
                                    message,
                                    at: Instant::now(),
                                },
                            );
                        }
                    }
                    drop(fetches);
                    camera.inner.recheck.notify_one();
                });
                FormatsState::Reading
            }
        }
    }
}

impl Camera {
    /// Looks at the settings of camera `device_id`; none if they were never read.
    fn properties<R>(&self, device_id: &str, look: impl FnOnce(&Properties) -> R) -> R {
        look(
            self.inner
                .properties
                .locked()
                .get(device_id)
                .unwrap_or(&Properties::default()),
        )
    }

    fn properties_mut<R>(&self, device_id: &str, change: impl FnOnce(&mut Properties) -> R) -> R {
        change(
            self.inner
                .properties
                .locked()
                .entry(device_id.to_owned())
                .or_default(),
        )
    }

    /// Reads the settings of `device` again on the settings worker. A read queued before a change
    /// is skipped: the one queued for the change does the job.
    fn refresh_properties(&self, device: &Device) {
        let queued = self.properties(&device.id, Properties::changes);
        let (camera, device) = (self.clone(), device.clone());
        self.inner.settings.run(move || {
            if camera.properties(&device.id, Properties::changes) == queued {
                camera.read_properties(&device);
            }
        });
    }

    /// Reads the settings of `device`. Blocks for up to seconds: only on a worker. A camera whose
    /// settings can't be read keeps those it had.
    fn read_properties(&self, device: &Device) {
        // Changes made so far were sent to PipeWire before this read; later ones may not show in it.
        let changes = self.properties(&device.id, Properties::changes);
        let read = capture().and_then(|capture| capture.camera_controls(&device.id));
        match read {
            Ok(controls) => {
                self.properties_mut(&device.id, |properties| {
                    properties.update(controls, changes);
                });
            }
            Err(error) => {
                tracing::debug!(device = %device.id, error = %format!("{error:#}"), "could not read the camera settings");
            }
        }
    }

    /// Changes a setting of `device` as Windows asked, then reads back what the camera took.
    fn change_property(
        &self,
        device: &Device,
        set: PropertySet,
        id: PropertyId,
        value: PropertyValue,
    ) -> Result<(), ErrorCode> {
        let changes =
            self.properties(&device.id, |properties| properties.change(set, id, value))?;
        tracing::debug!(device = %device.name, ?set, ?id, ?value, ?changes, "Windows changed a camera setting");
        capture().and_then(|capture| capture.set_camera_controls(&device.id, changes.clone()))
            .map_err(|error| {
                tracing::warn!(device = %device.id, error = %format!("{error:#}"), "could not change a camera setting");
                ErrorCode::NotInitialized
            })?;
        self.properties_mut(&device.id, |properties| properties.record(&changes));
        self.refresh_properties(device);
        Ok(())
    }
}

/// How long after a failure the formats of a camera are read again.
const FETCH_RETRY: Duration = Duration::from_secs(10);

/// The state of reading a camera's formats.
enum Fetch {
    Reading,
    Failed { message: String, at: Instant },
}

#[derive(Debug, PartialEq, Eq)]
enum FetchStep {
    Start,
    Wait,
    /// The last read failed a short time ago: why, and when to read again.
    Failed {
        message: String,
        retry_at: Instant,
    },
}

/// What to do about a camera whose formats are not cached, given the last read.
fn fetch_step(last: Option<&Fetch>, now: Instant) -> FetchStep {
    match last {
        None => FetchStep::Start,
        Some(Fetch::Reading) => FetchStep::Wait,
        Some(Fetch::Failed { message, at }) => {
            let retry_at = *at + FETCH_RETRY;
            if now >= retry_at {
                FetchStep::Start
            } else {
                FetchStep::Failed {
                    message: message.clone(),
                    retry_at,
                }
            }
        }
    }
}

/// Whether a camera can be advertised yet.
enum FormatsState {
    Ready,
    Reading,
    /// The last read failed; nothing reads again before `retry_at`.
    Failed {
        message: String,
        retry_at: Instant,
    },
}

/// The app's PipeWire connection, as an error that chains with the capture calls'.
fn capture() -> anyhow::Result<Capture> {
    shared_capture().map_err(anyhow::Error::msg)
}

/// Reads and prepares the media types of `device`. Blocks for up to seconds: only on the worker.
fn read_formats(device: &Device) -> Result<Arc<Vec<Offered>>, String> {
    let capture = shared_capture()?;
    let formats = capture.camera_formats(&device.id).map_err(|error| {
        tracing::warn!(device = %device.id, error = %format!("{error:#}"), "could not read the camera formats");
        format!("Could not read the formats of {}: {error:#}", device.name)
    })?;
    let offered = Arc::new(offered_types(&formats));
    if offered.is_empty() {
        tracing::warn!(device = %device.id, "the camera has no format that can be redirected");
        return Err(format!(
            "{} has no format that can be redirected",
            device.name
        ));
    }
    Ok(offered)
}

/// The camera offered, as advertised on this connection.
struct Current {
    channel_name: String,
    /// Offered as the system default, not as a chosen device.
    followed_default: bool,
    /// Also names the device and numbers this redirection.
    gate: Arc<Gate>,
}

/// The camera's part of one connection.
pub(in crate::session) struct CameraLink {
    camera: Camera,
    session: CameraRedirectionSession,
    /// The cameras a (re)opened enumeration channel advertises. Only the session thread changes it,
    /// together with the device listeners.
    devices: Arc<Mutex<Vec<RedirectedDevice>>>,
    samples: SampleUplink,
    current: Option<Current>,
    /// When to call [`Self::reconcile`] again because reading the wanted camera's formats failed
    /// and may be tried again then. Nothing else wakes the loop for it.
    formats_retry: Option<Instant>,
}

impl CameraLink {
    /// Woken whenever the camera should be looked at again; the loop then calls
    /// [`Self::reconcile`].
    pub(in crate::session) fn recheck(&self) -> Arc<Notify> {
        Arc::clone(&self.camera.inner.recheck)
    }

    /// When the session loop should call [`Self::reconcile`] again: to read the camera's formats
    /// again, or to open a camera whose stream stopped.
    pub(in crate::session) fn recheck_at(&self) -> Option<Instant> {
        let reopen = self
            .current
            .as_ref()
            .and_then(|current| current.gate.reopen_at());
        [self.formats_retry, reopen].into_iter().flatten().min()
    }

    /// Registers the enumeration channel, which lists the cameras that are on when it opens.
    pub(in crate::session) fn register(&self, drdynvc: DrdynvcClient) -> DrdynvcClient {
        let session = self.session.clone();
        let devices = Arc::clone(&self.devices);
        drdynvc.with_dynamic_channel_factory(ENUMERATION_CHANNEL_NAME, move || {
            let advertised = devices.locked().clone();
            session
                .enumeration_client(advertised)
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "advertising no camera");
                    // INVARIANT: an empty list of cameras is always valid.
                    session
                        .enumeration_client(Vec::new())
                        .unwrap_or_else(|_| unreachable!("an empty camera list is always valid"))
                })
        })
    }

    /// Makes the advertised camera what the user last asked for: the device the choice designates
    /// is advertised whether the camera is on or not. Returns what to send on the enumeration
    /// channel.
    pub(in crate::session) fn reconcile(
        &mut self,
        wish: &CaptureWish,
        stage: &mut ActiveStage,
    ) -> Vec<SvcMessage> {
        // A camera is advertised only once its formats are known, so Windows never has to wait
        // for the device. Until then nothing is advertised; the read wakes the loop.
        self.formats_retry = None;
        if let Some(current) = &self.current {
            current.gate.reopen_if_due(Instant::now());
        }
        let (wanted, mut problem) = match find_device(DeviceKind::Camera, &wish.device) {
            Ok(device) => match self.camera.formats_state(&device) {
                FormatsState::Ready => (Some(device), None),
                FormatsState::Reading => (None, None),
                FormatsState::Failed { message, retry_at } => {
                    self.formats_retry = Some(retry_at);
                    (None, wish.on.then_some(message))
                }
            },
            Err(problem) => (None, wish.on.then_some(problem)),
        };
        let wanted_id = wanted.as_ref().map(|device| device.id.as_str());
        let current_id = self
            .current
            .as_ref()
            .map(|current| current.gate.device.id.as_str());
        // A camera offered as the system default is kept while a remote app streams from it and
        // it is still there: switching would take it away in the middle of a call. The new
        // default takes over when the stream stops (`Gate::shutdown` wakes the loop).
        if current_id != wanted_id
            && wish.device == DeviceChoice::Default
            && let Some(current) = &self.current
            && current.followed_default
            && current.gate.is_streaming()
            && is_present(DeviceKind::Camera, &current.gate.device.id)
        {
            tracing::debug!(
                device = %current.gate.device.id,
                "keeping the camera a remote app uses; the new default takes over when it stops"
            );
            current.gate.set_on(wish.on);
            return Vec::new();
        }
        if current_id == wanted_id {
            match &self.current {
                Some(current) => current.gate.set_on(wish.on),
                None => self
                    .camera
                    .update(|status| status.problem.clone_from(&problem)),
            }
            return Vec::new();
        }
        let mut messages = Vec::new();
        if let Some(current) = self.current.take() {
            tracing::info!(device = %current.gate.device.id, "camera unplugged from the remote computer");
            messages.extend(self.remove(&current, stage));
        }
        if let Some(device) = wanted {
            match self.add(&device, wish, stage) {
                Ok((current, added)) => {
                    tracing::info!(
                        device = %device.id,
                        channel = %current.channel_name,
                        "camera plugged into the remote computer"
                    );
                    self.camera.retarget(current.gate.generation, None);
                    self.current = Some(current);
                    messages.extend(added);
                    return messages;
                }
                Err(error) => {
                    tracing::warn!(device = %device.id, %error, "could not redirect the camera");
                    problem = wish.on.then_some(error);
                }
            }
        }
        self.camera.retarget(0, problem);
        messages
    }

    /// The connection ended: close the local camera.
    pub(in crate::session) fn release(&mut self) {
        if let Some(current) = self.current.take() {
            current.gate.shutdown();
        }
        self.camera.retarget(0, None);
    }

    fn remove(&self, current: &Current, stage: &mut ActiveStage) -> Vec<SvcMessage> {
        current.gate.shutdown();
        self.devices
            .locked()
            .retain(|device| device.descriptor().channel_name != current.channel_name);
        let Some(mut enumeration) = stage.get_dvc_mut::<EnumerationClient>() else {
            return Vec::new();
        };
        match enumeration
            .processor_mut()
            .remove_device(&current.channel_name)
        {
            Ok(messages) => messages,
            Err(error) => {
                tracing::debug!(%error, channel = %current.channel_name, "camera removal was not advertised");
                Vec::new()
            }
        }
    }

    fn add(
        &self,
        device: &Device,
        wish: &CaptureWish,
        stage: &mut ActiveStage,
    ) -> Result<(Current, Vec<SvcMessage>), String> {
        let number = self
            .camera
            .inner
            .next_channel
            .fetch_add(1, Ordering::Relaxed);
        let channel_name = format!("RDCamera_Device_{number}");
        let descriptor = DeviceDescriptor::new(device.name.clone(), channel_name.clone())
            .map_err(|error| format!("Could not describe {}: {error}", device.name))?;
        let redirected = self
            .session
            .select_device(descriptor)
            .map_err(|error| format!("Could not select {}: {error}", device.name))?;
        let generation = self
            .camera
            .inner
            .next_generation
            .fetch_add(1, Ordering::Relaxed);
        let gate = Arc::new(Gate {
            camera: self.camera.clone(),
            generation,
            device: device.clone(),
            state: Mutex::new(GateState {
                on: wish.on,
                streaming: None,
                opens: 0,
            }),
        });
        let listener = redirected.listener(
            {
                let gate = Arc::clone(&gate);
                move || {
                    Some(Backend {
                        gate: Arc::clone(&gate),
                        current: None,
                    })
                }
            },
            Arc::clone(&self.samples),
        );
        stage
            .get_svc_processor_mut::<DrdynvcClient>()
            .ok_or("The dynamic channels are not available")?
            .attach_listener(listener);
        self.devices.locked().push(redirected.clone());
        let mut messages = Vec::new();
        // Without an open enumeration channel, the device is advertised when it opens.
        if let Some(mut enumeration) = stage.get_dvc_mut::<EnumerationClient>() {
            match enumeration.processor_mut().add_device(redirected) {
                Ok(added) => messages = added,
                Err(error) => {
                    self.devices
                        .locked()
                        .retain(|existing| existing.descriptor().channel_name != channel_name);
                    return Err(format!("Could not advertise {}: {error}", device.name));
                }
            }
        }
        let current = Current {
            channel_name,
            followed_default: wish.device == DeviceChoice::Default,
            gate,
        };
        Ok((current, messages))
    }
}

// ---- formats ---------------------------------------------------------------------------------

/// A media type offered to the server and the camera format that produces it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Offered {
    media: MediaType,
    format: CameraFormat,
}

fn media_format(pixel: PixelFormat) -> MediaFormat {
    match pixel {
        PixelFormat::Mjpeg => MediaFormat::Mjpg,
        PixelFormat::Yuy2 => MediaFormat::Yuy2,
        PixelFormat::Nv12 => MediaFormat::Nv12,
        PixelFormat::I420 => MediaFormat::I420,
    }
}

/// Smaller sorts first: MJPEG is cheapest to send, then the packed and planar raw formats.
fn format_rank(pixel: PixelFormat) -> u8 {
    match pixel {
        PixelFormat::Mjpeg => 0,
        PixelFormat::Yuy2 => 1,
        PixelFormat::Nv12 => 2,
        PixelFormat::I420 => 3,
    }
}

fn pixels(format: &CameraFormat) -> u32 {
    format.width.saturating_mul(format.height)
}

/// Frames per second, for ordering only.
fn fps(format: &CameraFormat) -> u32 {
    format.fps_num / format.fps_den.max(1)
}

fn to_media_type(format: &CameraFormat) -> Option<MediaType> {
    let flags = if format.pixel == PixelFormat::Mjpeg {
        MediaType::DECODING_REQUIRED
    } else {
        0
    };
    MediaType::new(
        media_format(format.pixel),
        format.width,
        format.height,
        format.fps_num,
        format.fps_den,
        1,
        1,
        flags,
    )
    .ok()
}

/// The media types to offer for what a camera delivers: valid ones only, MJPEG first, large sizes
/// first, a few frame rates per size, raw frames only up to a size that is worth sending, at most
/// [`MAX_MEDIA_TYPES`].
fn offered_types(formats: &[CameraFormat]) -> Vec<Offered> {
    let has_mjpeg = formats.iter().any(|f| f.pixel == PixelFormat::Mjpeg);
    let raw_limit = if has_mjpeg {
        RAW_PIXELS_WITH_MJPEG
    } else {
        RAW_PIXELS_WITHOUT_MJPEG
    };
    let usable = |format: &CameraFormat| -> Option<Offered> {
        Some(Offered {
            media: to_media_type(format)?,
            format: *format,
        })
    };
    let mut all: Vec<Offered> = formats.iter().filter_map(usable).collect();
    all.sort_by_key(|o| {
        (
            format_rank(o.format.pixel),
            std::cmp::Reverse(pixels(&o.format)),
            std::cmp::Reverse(fps(&o.format)),
        )
    });
    all.dedup_by_key(|o| o.media);
    let mut list: Vec<Offered> = all
        .iter()
        .copied()
        .filter(|o| o.format.pixel == PixelFormat::Mjpeg || pixels(&o.format) <= raw_limit)
        .collect();
    if list.is_empty() {
        // Only large raw frames: the smallest ones are better than nothing.
        list = all;
        list.sort_by_key(|o| (pixels(&o.format), format_rank(o.format.pixel)));
        list.truncate(4);
    }
    list = limit_rates(list);
    list.truncate(MAX_MEDIA_TYPES);
    list
}

/// Keeps at most [`RATES_PER_SIZE`] frame rates for each format and size: the best at 30 or below,
/// then the best above, in that order, so the first is the better default for Windows apps.
/// `list` is sorted, fastest first within a size.
fn limit_rates(list: Vec<Offered>) -> Vec<Offered> {
    let mut kept: Vec<Offered> = Vec::with_capacity(list.len());
    let mut group: Vec<Offered> = Vec::new();
    let flush = |group: &mut Vec<Offered>, kept: &mut Vec<Offered>| {
        let at_most_30 = group.iter().find(|o| fps(&o.format) <= 30).copied();
        let above = group.iter().find(|o| fps(&o.format) > 30).copied();
        let mut chosen: Vec<Offered> = at_most_30.into_iter().chain(above).collect();
        chosen.truncate(RATES_PER_SIZE);
        kept.extend(chosen);
        group.clear();
    };
    for offered in list {
        let same_size = group.first().is_some_and(|first| {
            first.format.pixel == offered.format.pixel
                && first.format.width == offered.format.width
                && first.format.height == offered.format.height
        });
        if !same_size {
            flush(&mut group, &mut kept);
        }
        group.push(offered);
    }
    flush(&mut group, &mut kept);
    kept
}

/// Which of `list` is the current media type: the best size up to 720p at a usable rate in the
/// preferred format, else the first.
fn default_index(list: &[Offered]) -> usize {
    let Some(first) = list.first() else {
        return 0;
    };
    list.iter()
        .enumerate()
        .filter(|(_, o)| {
            o.format.pixel == first.format.pixel
                && pixels(&o.format) <= DEFAULT_PIXELS
                && fps(&o.format) >= DEFAULT_MIN_FPS
        })
        .max_by_key(|(_, o)| {
            (
                pixels(&o.format),
                std::cmp::Reverse(fps(&o.format).abs_diff(30)),
            )
        })
        .map_or(0, |(index, _)| index)
}

// ---- the device ------------------------------------------------------------------------------

/// What a redirected camera does with Windows' sample requests: the local camera while it is on,
/// black frames while it is off or not open yet. Shared between the device's backend (what Windows
/// asks for) and the link (what the user asks for). Opening the local camera takes seconds, so it
/// happens on the camera's worker and never under the lock.
struct Gate {
    camera: Camera,
    generation: u64,
    device: Device,
    state: Mutex<GateState>,
}

struct GateState {
    on: bool,
    streaming: Option<Streaming>,
    /// Numbers the background opens, so a late one can tell it was replaced.
    opens: u64,
}

/// One stream Windows started.
struct Streaming {
    sink: SampleSink,
    format: CameraFormat,
    period: Duration,
    /// The open local camera. Only while on.
    local: Option<Local>,
    /// The number of the open that is under way on the worker, if one is.
    opening: Option<u64>,
    /// Lets the local camera's frames through; closed as soon as the camera is turned off, while
    /// the worker is still closing the stream.
    valve: Option<Valve>,
    /// Answers requests with black frames. Only while the local camera is not delivering.
    feeder: Option<Paced>,
    /// Why the camera is on but not open. Also stops another try until the camera is turned off
    /// and on, or Windows starts a new stream, or `reopen_at`.
    problem: Option<String>,
    /// When to open the camera again after its stream stopped by itself.
    reopen_at: Option<Instant>,
}

/// The open local camera.
struct Local {
    /// The number of the open that made it.
    attempt: u64,
    opened_at: Instant,
    /// Dropping it closes the camera.
    _stream: Offloaded<CaptureStream>,
}

impl Gate {
    fn set_on(self: &Arc<Self>, on: bool) {
        let mut state = self.state.locked();
        if state.on == on {
            return;
        }
        state.on = on;
        self.settle(&mut state);
    }

    /// Whether the user has the camera on.
    fn is_on(&self) -> bool {
        self.state.locked().on
    }

    /// Windows started a stream: the camera or black frames answer its requests.
    fn start(self: &Arc<Self>, sink: SampleSink, format: CameraFormat) {
        let mut state = self.state.locked();
        state.streaming = Some(Streaming {
            period: frame_period(&format),
            sink,
            format,
            local: None,
            opening: None,
            valve: None,
            feeder: None,
            problem: None,
            reopen_at: None,
        });
        self.settle(&mut state);
    }

    /// The stream ended: nothing is open any more.
    fn shutdown(self: &Arc<Self>) {
        let mut state = self.state.locked();
        let stopped = state.streaming.take().is_some();
        self.settle(&mut state);
        drop(state);
        // A new default camera kept waiting while this one streamed (see `reconcile`) can take
        // over now.
        if stopped {
            self.camera.inner.recheck.notify_one();
        }
    }

    /// Whether Windows streams from this camera.
    fn is_streaming(&self) -> bool {
        self.state.locked().streaming.is_some()
    }

    /// Starts opening or closes the local camera and starts or stops the black frames to fit `on`
    /// and whether Windows streams, and reports.
    fn settle(self: &Arc<Self>, state: &mut GateState) {
        let GateState {
            on,
            streaming,
            opens,
        } = state;
        let Some(streaming) = streaming else {
            self.camera
                .report_stream(self.generation, false, false, None);
            return;
        };
        if *on {
            if streaming.local.is_none()
                && streaming.opening.is_none()
                && streaming.problem.is_none()
            {
                *opens += 1;
                streaming.opening = Some(*opens);
                let (gate, attempt) = (Arc::clone(self), *opens);
                let (format, sink) = (streaming.format, streaming.sink.clone());
                let valve = Valve::new();
                let handle = valve.handle();
                streaming.valve = Some(valve);
                self.camera
                    .inner
                    .worker
                    .run(move || gate.open_local(attempt, format, sink, handle));
            }
        } else {
            // A camera still opening is closed when it is done: its number no longer matches.
            streaming.valve = None;
            streaming.local = None;
            streaming.opening = None;
            streaming.problem = None;
            streaming.reopen_at = None;
        }
        if streaming.local.is_some() {
            streaming.feeder = None;
        } else if streaming.feeder.is_none() {
            if !*on {
                tracing::info!(device = %self.device.name, "camera is off, sending black frames");
            }
            streaming.feeder = Some(self.black_feeder(streaming));
        }
        self.camera.report_stream(
            self.generation,
            true,
            streaming.local.is_some(),
            streaming.problem.clone(),
        );
    }

    /// Opens the local camera as open number `attempt`, on the worker, and settles the outcome unless
    /// the camera was turned off or the stream replaced meanwhile.
    fn open_local(
        self: &Arc<Self>,
        attempt: u64,
        format: CameraFormat,
        sink: SampleSink,
        valve: ValveHandle,
    ) {
        let requests = sink.clone();
        let delivering = valve.clone();
        // Weak: the PipeWire thread keeps the callback until the stream closes, and the gate keeps
        // the stream, so a strong reference would keep both alive.
        let gate = Arc::downgrade(self);
        let ended = Box::new(move |reason: String| {
            if let Some(gate) = gate.upgrade() {
                gate.ended(attempt, &reason);
            }
        });
        // Looked up now: PipeWire's thread may have been restarted since the camera was added.
        let opened = capture().and_then(|capture| {
            capture.open_camera(
                &self.device.id,
                format,
                CameraSink {
                    // A frame nobody asked for is dropped: the server paces the camera.
                    wanted: Box::new(move || {
                        valve.is_open() && requests.pending_requests(STREAM_INDEX) > 0
                    }),
                    deliver: Box::new(move |frame| {
                        if delivering.is_open() {
                            let _ = sink.send_sample(STREAM_INDEX, frame);
                        }
                    }),
                },
                ended,
            )
        });
        // A stream nobody wants any more is closed here, after the lock is gone.
        let mut unwanted = None;
        let mut opened_now = false;
        {
            let mut state = self.state.locked();
            let current = state
                .streaming
                .as_mut()
                .filter(|streaming| streaming.opening == Some(attempt));
            match (current, opened) {
                (Some(streaming), Ok(stream)) => {
                    tracing::info!(device = %self.device.name, ?format, "camera opened");
                    opened_now = true;
                    streaming.opening = None;
                    streaming.local = Some(Local {
                        attempt,
                        opened_at: Instant::now(),
                        _stream: Offloaded::new(stream, &self.camera.inner.worker),
                    });
                    streaming.problem = None;
                    self.settle(&mut state);
                }
                (Some(streaming), Err(error)) => {
                    tracing::warn!(device = %self.device.id, error = %format!("{error:#}"), "could not open the camera");
                    streaming.opening = None;
                    streaming.problem =
                        Some(format!("Could not open {}: {error:#}", self.device.name));
                    self.settle(&mut state);
                }
                (None, Ok(stream)) => unwanted = Some(stream),
                (None, Err(_)) => {}
            }
        }
        drop(unwanted);
        if opened_now {
            // Settings changed on this computer meanwhile show from now on.
            self.camera.refresh_properties(&self.device);
        }
    }

    /// The local camera of open number `attempt` stopped by itself (called on the PipeWire
    /// thread): black frames take over, and the camera is opened again after a delay if it had
    /// been running for a while.
    fn ended(self: &Arc<Self>, attempt: u64, reason: &str) {
        let mut state = self.state.locked();
        let Some(streaming) = state.streaming.as_mut() else {
            return;
        };
        let ran = match &streaming.local {
            Some(local) if local.attempt == attempt => local.opened_at.elapsed(),
            // Stopped before `open_local` took it, which then closes it as unwanted.
            _ if streaming.opening == Some(attempt) => Duration::ZERO,
            _ => return,
        };
        streaming.valve = None;
        streaming.local = None;
        streaming.opening = None;
        streaming.problem = Some(stopped_message(&self.device, reason));
        streaming.reopen_at = reopen_at(ran, Instant::now());
        let reopens = streaming.reopen_at.is_some();
        self.settle(&mut state);
        drop(state);
        if reopens {
            self.camera.inner.recheck.notify_one();
        }
    }

    /// When the camera is to be opened again after its stream stopped by itself.
    fn reopen_at(&self) -> Option<Instant> {
        self.state.locked().streaming.as_ref()?.reopen_at
    }

    /// Opens the camera again if its stream stopped and `reopen_at` has come.
    fn reopen_if_due(self: &Arc<Self>, now: Instant) {
        let mut state = self.state.locked();
        if let Some(streaming) = state.streaming.as_mut()
            && streaming.reopen_at.is_some_and(|at| at <= now)
        {
            tracing::info!(device = %self.device.name, "opening the camera again");
            streaming.reopen_at = None;
            streaming.problem = None;
            self.settle(&mut state);
        }
    }

    /// Answers Windows' sample requests with a black frame, no faster than the frame rate.
    fn black_feeder(&self, streaming: &Streaming) -> Paced {
        let sink = streaming.sink.clone();
        let format = streaming.format;
        let camera = self.camera.clone();
        // Made on the feeder's thread, at the first request.
        let mut frame: Option<Option<Arc<Vec<u8>>>> = None;
        Paced::start("camera-black", streaming.period, move || {
            if !sink.is_active() {
                return false;
            }
            if sink.pending_requests(STREAM_INDEX) > 0
                && let Some(frame) = frame.get_or_insert_with(|| camera.cached_black_frame(&format))
            {
                let _ = sink.send_sample(STREAM_INDEX, frame.to_vec());
            }
            true
        })
    }

    /// The media types the camera offers. A camera is advertised only once they are cached, so a
    /// miss is an error, never a wait.
    fn offered(&self) -> Result<Arc<Vec<Offered>>, ErrorCode> {
        self.camera
            .cached_formats(&self.device.id)
            .ok_or(ErrorCode::Unexpected)
    }
}

/// Time between frames of `format`, within sane bounds.
fn frame_period(format: &CameraFormat) -> Duration {
    let seconds = f64::from(format.fps_den.max(1)) / f64::from(format.fps_num.max(1));
    Duration::from_secs_f64(seconds.clamp(0.008, 1.0))
}

/// One black frame of `format`, as a sample of its media type: raw formats in the tight layout of
/// `capture::format::repack`, MJPEG as one JPEG. `None` if it can't be made.
fn black_frame(format: &CameraFormat) -> Option<Vec<u8>> {
    let width = usize::try_from(format.width).ok()?;
    let height = usize::try_from(format.height).ok()?;
    match format.pixel {
        PixelFormat::Yuy2 => Some(
            [16, 128, 16, 128]
                .iter()
                .copied()
                .cycle()
                .take(width * height * 2)
                .collect(),
        ),
        PixelFormat::Nv12 | PixelFormat::I420 => {
            let mut frame = vec![16; width * height];
            frame.resize(width * height * 3 / 2, 128);
            Some(frame)
        }
        PixelFormat::Mjpeg => {
            let mut jpeg = Vec::new();
            let encoder = jpeg_encoder::Encoder::new(&mut jpeg, 75);
            let (w, h) = (u16::try_from(width).ok()?, u16::try_from(height).ok()?);
            encoder
                .encode(
                    &vec![0; width * height * 3],
                    w,
                    h,
                    jpeg_encoder::ColorType::Rgb,
                )
                .inspect_err(|error| tracing::warn!(%error, "could not encode a black frame"))
                .ok()?;
            Some(jpeg)
        }
    }
}

/// Serves one redirected camera to the server.
struct Backend {
    gate: Arc<Gate>,
    current: Option<MediaType>,
}

impl Backend {
    fn stop(&mut self) {
        self.gate.shutdown();
        self.current = None;
    }
}

impl CameraBackend for Backend {
    fn activate(&mut self) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn deactivate(&mut self) -> Result<(), ErrorCode> {
        Ok(())
    }

    fn streams(&mut self) -> Result<Vec<StreamDescription>, ErrorCode> {
        Ok(vec![StreamDescription::color(true, true)])
    }

    fn media_types(&mut self, stream_index: u8) -> Result<Vec<MediaType>, ErrorCode> {
        if stream_index != STREAM_INDEX {
            return Err(ErrorCode::InvalidStreamNumber);
        }
        Ok(self.gate.offered()?.iter().map(|o| o.media).collect())
    }

    fn current_media_type(&mut self, stream_index: u8) -> Result<MediaType, ErrorCode> {
        if stream_index != STREAM_INDEX {
            return Err(ErrorCode::InvalidStreamNumber);
        }
        if let Some(current) = self.current {
            return Ok(current);
        }
        let offered = self.gate.offered()?;
        Ok(offered[default_index(&offered)].media)
    }

    fn start_streams(
        &mut self,
        streams: &[StartStreamInfo],
        sink: SampleSink,
    ) -> Result<(), ErrorCode> {
        let [stream] = streams else {
            return Err(ErrorCode::InvalidRequest);
        };
        if stream.stream_index != STREAM_INDEX {
            return Err(ErrorCode::InvalidStreamNumber);
        }
        let offered = self.gate.offered()?;
        let Some(choice) = offered.iter().find(|o| o.media == stream.media_type) else {
            return Err(ErrorCode::InvalidMediaType);
        };
        let format = choice.format;
        // The previous stream, if any, is replaced.
        self.gate.start(sink, format);
        self.current = Some(stream.media_type);
        tracing::info!(device = %self.gate.device.name, ?format, "Windows started the camera");
        Ok(())
    }

    fn properties(&mut self) -> Result<Vec<PropertyDescription>, ErrorCode> {
        let device = &self.gate.device;
        let descriptions = self
            .gate
            .camera
            .properties(&device.id, Properties::descriptions);
        tracing::debug!(device = %device.name, count = descriptions.len(), "Windows asked for the camera settings");
        Ok(descriptions)
    }

    fn property_value(
        &mut self,
        property_set: PropertySet,
        property_id: PropertyId,
    ) -> Result<PropertyValue, ErrorCode> {
        self.gate
            .camera
            .properties(&self.gate.device.id, |properties| {
                properties.value(property_set, property_id)
            })
    }

    fn set_property_value(
        &mut self,
        property_set: PropertySet,
        property_id: PropertyId,
        value: PropertyValue,
    ) -> Result<(), ErrorCode> {
        // A camera that is off is not Windows' to adjust.
        if !self.gate.is_on() {
            tracing::debug!(device = %self.gate.device.name, "camera is off; Windows may not change its settings");
            return Err(ErrorCode::OperationNotSupported);
        }
        self.gate
            .camera
            .change_property(&self.gate.device, property_set, property_id, value)
    }

    fn stop_streams(&mut self) -> Result<(), ErrorCode> {
        tracing::info!(device = %self.gate.device.name, "Windows stopped the camera");
        self.stop();
        Ok(())
    }

    fn shutdown(&mut self) {
        self.stop();
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(pixel: PixelFormat, width: u32, height: u32, fps: u32) -> CameraFormat {
        CameraFormat {
            pixel,
            width,
            height,
            fps_num: fps,
            fps_den: 1,
        }
    }

    fn mjpeg(width: u32, height: u32, fps: u32) -> CameraFormat {
        format(PixelFormat::Mjpeg, width, height, fps)
    }

    #[test]
    fn mjpeg_needs_decoding_and_raw_does_not() {
        let jpeg = to_media_type(&mjpeg(1280, 720, 30)).unwrap();
        assert_eq!(jpeg.format, MediaFormat::Mjpg);
        assert_eq!(jpeg.flags, MediaType::DECODING_REQUIRED);
        assert_eq!(
            (
                jpeg.pixel_aspect_ratio_numerator,
                jpeg.pixel_aspect_ratio_denominator
            ),
            (1, 1)
        );
        let raw = to_media_type(&format(PixelFormat::Yuy2, 640, 480, 30)).unwrap();
        assert_eq!(raw.flags, 0);
    }

    #[test]
    fn invalid_formats_are_left_out() {
        let formats = [
            mjpeg(0, 720, 30),
            mjpeg(1280, 720, 0),
            format(PixelFormat::Yuy2, 641, 480, 30),
            format(PixelFormat::Nv12, 640, 481, 30),
            mjpeg(16384, 720, 30),
            mjpeg(640, 480, 30),
        ];
        let offered = offered_types(&formats);
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].format, mjpeg(640, 480, 30));
    }

    #[test]
    fn mjpeg_comes_first_and_large_sizes_before_small() {
        let formats = [
            format(PixelFormat::Yuy2, 640, 480, 30),
            mjpeg(640, 480, 30),
            mjpeg(1920, 1080, 30),
            mjpeg(1280, 720, 30),
        ];
        let sizes: Vec<_> = offered_types(&formats)
            .iter()
            .map(|o| (o.media.format, o.media.width))
            .collect();
        assert_eq!(
            sizes,
            [
                (MediaFormat::Mjpg, 1920),
                (MediaFormat::Mjpg, 1280),
                (MediaFormat::Mjpg, 640),
                (MediaFormat::Yuy2, 640),
            ]
        );
    }

    #[test]
    fn large_raw_frames_are_offered_only_without_mjpeg() {
        let with = [
            mjpeg(1280, 720, 30),
            format(PixelFormat::Yuy2, 1280, 720, 30),
        ];
        assert_eq!(offered_types(&with).len(), 1);
        let without = [
            format(PixelFormat::Yuy2, 1920, 1080, 30),
            format(PixelFormat::Yuy2, 1280, 720, 30),
        ];
        let offered = offered_types(&without);
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].media.width, 1280);
    }

    #[test]
    fn only_huge_raw_frames_still_offer_the_smallest() {
        let formats = [
            format(PixelFormat::Yuy2, 3840, 2160, 30),
            format(PixelFormat::Yuy2, 1920, 1080, 30),
        ];
        let offered = offered_types(&formats);
        assert_eq!(offered.len(), 2);
        assert_eq!(offered[0].media.width, 1920);
    }

    #[test]
    fn duplicates_collapse_and_rates_are_limited() {
        let mut formats = vec![mjpeg(1280, 720, 30), mjpeg(1280, 720, 30)];
        for rate in [5, 10, 15, 20, 25, 30, 60, 120] {
            formats.push(mjpeg(640, 480, rate));
        }
        let offered = offered_types(&formats);
        let rates_640: Vec<_> = offered
            .iter()
            .filter(|o| o.media.width == 640)
            .map(|o| o.media.frame_rate_numerator)
            .collect();
        assert_eq!(rates_640, [30, 120]);
        assert_eq!(offered.iter().filter(|o| o.media.width == 1280).count(), 1);
    }

    #[test]
    fn formats_are_read_once_and_a_failure_is_retried_later() {
        let now = Instant::now();
        assert_eq!(fetch_step(None, now), FetchStep::Start);
        assert_eq!(fetch_step(Some(&Fetch::Reading), now), FetchStep::Wait);
        let failed = Fetch::Failed {
            message: "busy".into(),
            at: now,
        };
        assert_eq!(
            fetch_step(Some(&failed), now + FETCH_RETRY / 2),
            FetchStep::Failed {
                message: "busy".into(),
                retry_at: now + FETCH_RETRY,
            },
            "the failure says when to read again"
        );
        assert_eq!(
            fetch_step(Some(&failed), now + FETCH_RETRY),
            FetchStep::Start
        );
    }

    #[test]
    fn a_failed_read_tells_the_link_when_to_look_again() {
        let (events, _) = async_channel::unbounded();
        let camera = Camera::new(events, Arc::default());
        let device = Device {
            id: "cam.a".into(),
            name: "Cam".into(),
        };
        let at = Instant::now();
        camera.inner.fetches.lock().unwrap().insert(
            "cam.a".into(),
            Fetch::Failed {
                message: "busy".into(),
                at,
            },
        );
        match camera.formats_state(&device) {
            FormatsState::Failed { message, retry_at } => {
                assert_eq!(message, "busy");
                assert_eq!(retry_at, at + FETCH_RETRY);
            }
            _ => panic!("expected the failure with its retry time"),
        }
    }

    #[test]
    fn a_camera_with_cached_formats_is_ready_without_reading() {
        let (events, _) = async_channel::unbounded();
        let camera = Camera::new(events, Arc::default());
        let device = Device {
            id: "cam.a".into(),
            name: "Cam".into(),
        };
        camera.cache_formats("cam.a", &Arc::new(offered_types(&[mjpeg(640, 480, 30)])));
        assert!(matches!(camera.formats_state(&device), FormatsState::Ready));
        assert!(camera.inner.fetches.lock().unwrap().is_empty());
    }

    #[test]
    fn the_list_is_capped() {
        let formats: Vec<_> = (1..=60).map(|n| mjpeg(64 * n, 48 * n, 30)).collect();
        let offered = offered_types(&formats);
        assert_eq!(offered.len(), MAX_MEDIA_TYPES);
        assert!(offered.iter().all(|o| o.media.width <= 64 * 60));
        assert_eq!(offered[0].media.width, 64 * 60);
    }

    #[test]
    fn the_default_is_the_best_size_up_to_720p() {
        let offered = offered_types(&[
            mjpeg(1920, 1080, 30),
            mjpeg(1280, 720, 30),
            mjpeg(640, 480, 30),
            mjpeg(1280, 720, 5),
        ]);
        let chosen = &offered[default_index(&offered)];
        assert_eq!(
            (chosen.media.width, chosen.media.frame_rate_numerator),
            (1280, 30)
        );
        // Nothing small enough: the first.
        let big = offered_types(&[mjpeg(3840, 2160, 30), mjpeg(1920, 1080, 30)]);
        assert_eq!(default_index(&big), 0);
        assert_eq!(default_index(&[]), 0);
    }

    fn media(format: &CameraFormat) -> MediaType {
        to_media_type(format).unwrap()
    }

    #[test]
    fn raw_black_frames_have_the_size_of_the_media_type() {
        for pixel in [PixelFormat::Yuy2, PixelFormat::Nv12, PixelFormat::I420] {
            let format = format(pixel, 640, 480, 30);
            let frame = black_frame(&format).unwrap();
            assert!(media(&format).validate_sample(&frame), "{pixel:?}");
        }
    }

    #[test]
    fn raw_black_frames_are_black() {
        let yuy2 = black_frame(&format(PixelFormat::Yuy2, 4, 2, 30)).unwrap();
        assert_eq!(yuy2, [16, 128, 16, 128].repeat(4));
        let nv12 = black_frame(&format(PixelFormat::Nv12, 4, 2, 30)).unwrap();
        assert_eq!(nv12[..8], [16; 8]);
        assert_eq!(nv12[8..], [128; 4]);
        let i420 = black_frame(&format(PixelFormat::I420, 4, 2, 30)).unwrap();
        assert_eq!(i420.len(), 12);
        assert_eq!(i420[..8], [16; 8]);
        assert_eq!(i420[8..], [128; 4]);
    }

    #[test]
    fn the_black_jpeg_is_a_jpeg() {
        let format = mjpeg(1280, 720, 30);
        let frame = black_frame(&format).unwrap();
        assert!(frame.starts_with(&[0xFF, 0xD8]));
        assert!(frame.ends_with(&[0xFF, 0xD9]));
        assert!(media(&format).validate_sample(&frame));
    }

    #[test]
    fn the_frame_period_follows_the_rate() {
        let period = frame_period(&mjpeg(640, 480, 30));
        assert!((period.as_secs_f64() - 1.0 / 30.0).abs() < 1e-9);
        assert_eq!(
            frame_period(&mjpeg(640, 480, 1000)),
            Duration::from_millis(8)
        );
    }

    #[test]
    fn a_report_for_a_replaced_device_is_ignored() {
        let (events, receiver) = async_channel::unbounded();
        let camera = Camera::new(events, Arc::default());
        camera.retarget(1, None);
        camera.report_stream(1, true, true, None);
        camera.retarget(2, None);
        // The first device shuts down late.
        camera.report_stream(1, false, false, None);
        camera.report_stream(2, true, true, None);
        let mut seen = Vec::new();
        while let Ok(SessionEvent::Capture(activity)) = receiver.try_recv() {
            seen.push((activity.requested, activity.live));
        }
        assert_eq!(seen, [(true, true), (false, false), (true, true)]);
    }
}
