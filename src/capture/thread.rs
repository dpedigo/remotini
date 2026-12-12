//! The PipeWire thread: registry tracking, format and control enumeration, control changes and
//! streams.
//!
//! pipewire-rs objects are not `Send`, so everything here lives on one thread running the
//! PipeWire main loop. Other threads reach it through a [`pipewire::channel`] carrying
//! [`Command`]s and get answers on `std::sync::mpsc` channels.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use pipewire::context::ContextRc;
use pipewire::core::CoreRc;
use pipewire::keys;
use pipewire::main_loop::MainLoopRc;
use pipewire::metadata::{Metadata, MetadataListener};
use pipewire::node::{Node, NodeListener};
use pipewire::properties::{PropertiesBox, properties};
use pipewire::registry::{GlobalObject, RegistryRc};
use pipewire::spa::param::ParamType;
use pipewire::spa::pod::Pod;
use pipewire::spa::utils::Direction;
use pipewire::spa::utils::dict::DictRef;
use pipewire::spa::utils::result::AsyncSeq;
use pipewire::stream::{StreamFlags, StreamRc, StreamState};
use pipewire::types::ObjectType;
use smallvec::SmallVec;

use super::controls::{self, Control, Controls, ControlsReader};
use super::format::{self, Plane};
use super::{
    CameraFormat, CameraSink, Capture, CaptureInner, Device, DeviceKind, DeviceList, EndSink,
    PixelFormat, Readiness, Shared,
};

/// How long opening a stream may take before the caller gives up.
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a close waits for the loop to confirm.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long format or control enumeration may take.
const FORMATS_TIMEOUT: Duration = Duration::from_secs(2);

/// Reports whether a stream opened.
type Ready = mpsc::Sender<Result<(), String>>;
/// Set once a start failed, so a PipeWire that stays away is logged once.
static WARNED: AtomicBool = AtomicBool::new(false);
type AudioSink = super::ByteSink;

/// What other threads ask of the PipeWire thread.
pub(super) enum Command {
    OpenMicrophone {
        id: u64,
        target: Option<String>,
        rate: u32,
        channels: u16,
        on_audio: AudioSink,
        ended: EndSink,
        ready: Ready,
    },
    OpenCamera {
        id: u64,
        target: String,
        format: CameraFormat,
        sink: CameraSink,
        ended: EndSink,
        ready: Ready,
    },
    CameraFormats {
        device_id: String,
        reply: mpsc::Sender<Result<Vec<CameraFormat>, String>>,
    },
    CameraControls {
        device_id: String,
        reply: mpsc::Sender<Result<Controls, String>>,
    },
    SetCameraControls {
        device_id: String,
        changes: Vec<(Control, i32)>,
    },
    Close {
        id: u64,
        done: mpsc::Sender<()>,
    },
}

/// Starts the thread, which fills `shared` once it has listed the registry. Doesn't wait for that.
pub(super) fn spawn(shared: Arc<Shared>) -> anyhow::Result<Capture> {
    let (tx, rx) = pipewire::channel::channel::<Command>();
    let alive = Arc::new(AtomicBool::new(true));
    let readiness = Arc::new(Readiness::default());

    let thread_shared = Arc::clone(&shared);
    let thread_alive = Arc::clone(&alive);
    let thread_readiness = Arc::clone(&readiness);
    std::thread::Builder::new()
        .name("pipewire".into())
        .spawn(move || {
            let _guard = AliveGuard(thread_alive);
            if let Err(error) = run(rx, thread_shared, &thread_readiness) {
                let message = format!("{error:#}");
                if thread_readiness.set(Err(message.clone())) {
                    if !WARNED.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            "PipeWire is unavailable, so no microphone or camera: {message}"
                        );
                    } else {
                        tracing::debug!("PipeWire is still unavailable: {message}");
                    }
                } else {
                    tracing::warn!("PipeWire thread ended: {message}");
                }
            }
        })
        .context("starting the PipeWire thread")?;

    Ok(Capture {
        inner: Arc::new(CaptureInner {
            commands: tx,
            shared,
            readiness,
            alive,
            next_id: AtomicU64::new(1),
        }),
    })
}

struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// A device node in the registry.
struct NodeEntry {
    kind: DeviceKind,
    device: Device,
    global: GlobalObject<PropertiesBox>,
}

struct Startup {
    seq: AsyncSeq,
    stage: u8,
    readiness: Arc<Readiness>,
}

/// A request to a camera node waiting for its barrier: an enumeration, which then answers, or a
/// change, whose node is kept until PipeWire has taken it.
struct Pending {
    seq: AsyncSeq,
    finish: Box<dyn FnOnce()>,
    _node: Node,
    _listener: Option<NodeListener>,
}

/// A running stream. The listener goes first when it is dropped.
struct ActiveStream {
    name: String,
    stream: StreamRc,
    listener: Box<dyn Any>,
    end: EndNotice,
}

/// Tells a stream's owner, once, that the stream stopped by itself. Shared by the stream's
/// callbacks and its entry in [`State::streams`]; closing the stream disarms it.
#[derive(Clone)]
struct EndNotice(Rc<RefCell<Option<EndSink>>>);

impl EndNotice {
    fn new(sink: EndSink) -> Self {
        Self(Rc::new(RefCell::new(Some(sink))))
    }

    fn fire(&self, name: &str, reason: &str) {
        let sink = self.0.borrow_mut().take();
        if let Some(sink) = sink {
            tracing::warn!(%name, %reason, "capture stream stopped");
            sink(reason.to_owned());
        }
    }

    fn disarm(&self) {
        self.0.borrow_mut().take();
    }
}

struct State {
    core: CoreRc,
    registry: RegistryRc,
    shared: Arc<Shared>,
    nodes: HashMap<u32, NodeEntry>,
    default_microphone: Option<String>,
    default_camera: Option<String>,
    metadata: Option<(u32, Metadata, MetadataListener)>,
    streams: HashMap<u64, ActiveStream>,
    pending: Vec<Pending>,
    startup: Option<Startup>,
}

impl State {
    fn device_list(&self) -> DeviceList {
        let mut microphones = Vec::new();
        let mut cameras = Vec::new();
        for entry in self.nodes.values() {
            match entry.kind {
                DeviceKind::Microphone => microphones.push(entry.device.clone()),
                DeviceKind::Camera => cameras.push(entry.device.clone()),
            }
        }
        let by_name = |a: &Device, b: &Device| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id));
        microphones.sort_by(by_name);
        cameras.sort_by(by_name);
        DeviceList {
            default_microphone: listed_default(self.default_microphone.as_deref(), &microphones),
            default_camera: listed_default(self.default_camera.as_deref(), &cameras),
            microphones,
            cameras,
        }
    }

    /// Publishes the device list to [`Shared`], which wakes watchers when it changed.
    fn publish(&self) {
        self.shared.publish(self.device_list());
    }
}

/// The default device if it is in `devices`, else the first one.
fn listed_default(default: Option<&str>, devices: &[Device]) -> Option<String> {
    default
        .filter(|id| devices.iter().any(|device| device.id == *id))
        .or_else(|| devices.first().map(|device| device.id.as_str()))
        .map(str::to_owned)
}

/// What kind of device a node of `media_class` is. Virtual sources (EasyEffects, filter chains) and
/// duplex nodes record like a microphone and are often the default one.
fn device_kind(media_class: &str) -> Option<DeviceKind> {
    match media_class {
        "Audio/Source" | "Audio/Source/Virtual" | "Audio/Duplex" => Some(DeviceKind::Microphone),
        "Video/Source" => Some(DeviceKind::Camera),
        _ => None,
    }
}

type StateRef = Rc<RefCell<State>>;

/// Runs the loop until the connection ends.
fn run(
    commands: pipewire::channel::Receiver<Command>,
    shared: Arc<Shared>,
    readiness: &Arc<Readiness>,
) -> anyhow::Result<()> {
    pipewire::init();
    let main_loop = MainLoopRc::new(None).context("creating the PipeWire loop")?;
    let context = ContextRc::new(&main_loop, None).context("creating the PipeWire context")?;
    let core = context.connect_rc(None).context("connecting to PipeWire")?;
    let registry = core.get_registry_rc().context("opening the registry")?;

    let startup_seq = core.sync(0).context("syncing with PipeWire")?;
    let state: StateRef = Rc::new(RefCell::new(State {
        core: core.clone(),
        registry: registry.clone(),
        shared,
        nodes: HashMap::new(),
        default_microphone: None,
        default_camera: None,
        metadata: None,
        streams: HashMap::new(),
        pending: Vec::new(),
        startup: Some(Startup {
            seq: startup_seq,
            stage: 0,
            readiness: Arc::clone(readiness),
        }),
    }));

    let _core_listener = {
        let state = Rc::clone(&state);
        let quit = main_loop.downgrade();
        core.add_listener_local()
            .done(move |id, seq| {
                if id == 0 {
                    on_done(&state, seq);
                }
            })
            .error(move |id, seq, res, message| {
                // Only a broken connection ends the loop. Other errors (an object that was
                // destroyed, a failed request) concern one object, whose owner hears of it.
                if id == 0 && res == -libc::EPIPE {
                    tracing::warn!(seq, "PipeWire error: {message}");
                    if let Some(main_loop) = quit.upgrade() {
                        main_loop.quit();
                    }
                } else {
                    tracing::debug!(id, seq, res, "PipeWire error: {message}");
                }
            })
            .register()
    };

    let _registry_listener = {
        let on_global = Rc::clone(&state);
        let on_remove = Rc::clone(&state);
        registry
            .add_listener_local()
            .global(move |object| on_global_added(&on_global, object))
            .global_remove(move |id| on_global_removed(&on_remove, id))
            .register()
    };

    let _commands = {
        let state = Rc::clone(&state);
        commands.attach(main_loop.loop_(), move |command| handle(&state, command))
    };

    main_loop.run();

    // Streams close with the loop; drop them while it still exists.
    let streams = std::mem::take(&mut state.borrow_mut().streams);
    for (_, active) in streams {
        active
            .end
            .fire(&active.name, "the connection to PipeWire ended");
        close_stream(active);
    }
    Err(anyhow!("the PipeWire connection ended"))
}

fn on_done(state: &StateRef, seq: AsyncSeq) {
    let mut borrowed = state.borrow_mut();
    if let Some(startup) = borrowed.startup.as_mut()
        && startup.seq == seq
    {
        if startup.stage == 0 {
            // Metadata properties arrive after the bind; one more round trip collects them.
            match borrowed.core.sync(0) {
                Ok(next) => {
                    if let Some(startup) = borrowed.startup.as_mut() {
                        startup.seq = next;
                        startup.stage = 1;
                    }
                    return;
                }
                Err(error) => tracing::debug!(%error, "second registry sync failed"),
            }
        }
        if let Some(startup) = borrowed.startup.take() {
            // The devices are visible before anything waits for readiness.
            borrowed.publish();
            WARNED.store(false, Ordering::Relaxed);
            startup.readiness.set(Ok(()));
        }
        return;
    }
    if let Some(index) = borrowed.pending.iter().position(|p| p.seq == seq) {
        let pending = borrowed.pending.swap_remove(index);
        drop(borrowed);
        (pending.finish)();
    }
}

fn node_entry(object: &GlobalObject<&DictRef>, props: &DictRef) -> Option<(DeviceKind, Device)> {
    let kind = device_kind(props.get("media.class")?)?;
    let id = props.get("node.name")?.to_owned();
    let name = props
        .get("node.description")
        .or_else(|| props.get("node.nick"))
        .filter(|name| !name.is_empty())
        .map_or_else(|| id.clone(), str::to_owned);
    tracing::debug!(global = object.id, ?kind, %id, %name, "device appeared");
    Some((kind, Device { id, name }))
}

fn on_global_added(state: &StateRef, object: &GlobalObject<&DictRef>) {
    let Some(props) = object.props else { return };
    match &object.type_ {
        ObjectType::Node => {
            let Some((kind, device)) = node_entry(object, props) else {
                return;
            };
            let mut borrowed = state.borrow_mut();
            borrowed.nodes.insert(
                object.id,
                NodeEntry {
                    kind,
                    device,
                    global: object.to_owned(),
                },
            );
            if borrowed.startup.is_none() {
                borrowed.publish();
            }
        }
        ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
            let metadata: Metadata = match state.borrow().registry.bind(object) {
                Ok(metadata) => metadata,
                Err(error) => {
                    tracing::debug!(%error, "binding default metadata failed");
                    return;
                }
            };
            let weak = Rc::downgrade(state);
            let listener = metadata
                .add_listener_local()
                .property(move |_subject, key, _type, value| {
                    if let Some(state) = weak.upgrade() {
                        on_default_changed(&state, key, value);
                    }
                    0
                })
                .register();
            state.borrow_mut().metadata = Some((object.id, metadata, listener));
        }
        _ => {}
    }
}

fn on_default_changed(state: &StateRef, key: Option<&str>, value: Option<&str>) {
    let name = value.and_then(format::default_device_name);
    let mut borrowed = state.borrow_mut();
    match key {
        Some("default.audio.source") => borrowed.default_microphone = name,
        Some("default.video.source") => borrowed.default_camera = name,
        _ => return,
    }
    if borrowed.startup.is_none() {
        borrowed.publish();
    }
}

fn on_global_removed(state: &StateRef, id: u32) {
    // Take the removed objects out while borrowed, drop them after.
    let (removed_node, removed_metadata) = {
        let mut borrowed = state.borrow_mut();
        let node = borrowed.nodes.remove(&id);
        let metadata = if borrowed
            .metadata
            .as_ref()
            .is_some_and(|(global, ..)| *global == id)
        {
            borrowed.metadata.take()
        } else {
            None
        };
        if node.is_some() {
            borrowed.publish();
        }
        (node, metadata)
    };
    drop((removed_node, removed_metadata));
}

fn handle(state: &StateRef, command: Command) {
    match command {
        Command::OpenMicrophone {
            id,
            target,
            rate,
            channels,
            on_audio,
            ended,
            ready,
        } => {
            let owner = Owner::new(id, &ready, ended);
            let result = open_microphone(state, owner, target.as_deref(), rate, channels, on_audio);
            if let Err(error) = result {
                let _ = ready.send(Err(format!("{error:#}")));
            }
        }
        Command::OpenCamera {
            id,
            target,
            format,
            sink,
            ended,
            ready,
        } => {
            let owner = Owner::new(id, &ready, ended);
            if let Err(error) = open_camera(state, owner, &target, format, sink) {
                let _ = ready.send(Err(format!("{error:#}")));
            }
        }
        Command::CameraFormats { device_id, reply } => {
            if let Err(error) = enumerate_formats(state, &device_id, &reply) {
                let _ = reply.send(Err(format!("{error:#}")));
            }
        }
        Command::CameraControls { device_id, reply } => {
            if let Err(error) = enumerate_controls(state, &device_id, &reply) {
                let _ = reply.send(Err(format!("{error:#}")));
            }
        }
        Command::SetCameraControls { device_id, changes } => {
            if let Err(error) = set_controls(state, &device_id, &changes) {
                tracing::warn!(device = %device_id, error = %format!("{error:#}"), "could not change the camera controls");
            }
        }
        Command::Close { id, done } => {
            let active = state.borrow_mut().streams.remove(&id);
            if let Some(active) = active {
                close_stream(active);
            }
            let _ = done.send(());
        }
    }
}

fn close_stream(active: ActiveStream) {
    let ActiveStream {
        name,
        stream,
        listener,
        end,
    } = active;
    end.disarm();
    drop(listener);
    if let Err(error) = stream.disconnect() {
        tracing::debug!(%error, "disconnecting a stream failed");
    }
    drop(stream);
    tracing::info!(%name, "capture stream closed");
}

/// Who a stream being opened answers to: its id in [`State::streams`], the opener waiting for it to
/// open, and the owner to tell when it stops.
struct Owner {
    id: u64,
    ready: Ready,
    end: EndNotice,
}

impl Owner {
    fn new(id: u64, ready: &Ready, ended: EndSink) -> Self {
        Self {
            id,
            ready: ready.clone(),
            end: EndNotice::new(ended),
        }
    }
}

/// Reports the first settled state of a stream to the opener, and its end, once it opened, to
/// the owner.
fn report_state(ready: &mut Option<Ready>, end: &EndNotice, name: &str, state: &StreamState) {
    tracing::debug!(%name, ?state, "capture stream state");
    match state {
        StreamState::Paused | StreamState::Streaming => {
            if let Some(ready) = ready.take() {
                let _ = ready.send(Ok(()));
            }
        }
        StreamState::Error(message) => match ready.take() {
            Some(ready) => {
                tracing::warn!(%name, %message, "capture stream failed");
                let _ = ready.send(Err(message.clone()));
            }
            None => end.fire(name, message),
        },
        StreamState::Unconnected => {
            if ready.is_none() {
                end.fire(name, "PipeWire closed the stream");
            }
        }
        StreamState::Connecting => {}
    }
}

struct MicrophoneData {
    name: String,
    on_audio: AudioSink,
    ready: Option<Ready>,
    end: EndNotice,
}

fn open_microphone(
    state: &StateRef,
    owner: Owner,
    target: Option<&str>,
    rate: u32,
    channels: u16,
    on_audio: AudioSink,
) -> anyhow::Result<()> {
    if let Some(target) = target {
        ensure_present(state, DeviceKind::Microphone, target)?;
    }
    let core = state.borrow().core.clone();
    let mut props = properties! {
        *keys::MEDIA_TYPE => "Audio",
        *keys::MEDIA_CATEGORY => "Capture",
        *keys::MEDIA_ROLE => "Communication",
        *keys::NODE_NAME => "remotini-microphone",
        *keys::APP_NAME => "Remotini",
    };
    if let Some(target) = target {
        props.insert("target.object", target);
    }
    let name = target.unwrap_or("default microphone").to_owned();
    let stream = StreamRc::new(core, "Remotini microphone", props)
        .map_err(|error| anyhow!("creating the microphone stream: {error}"))?;

    let data = MicrophoneData {
        name: name.clone(),
        on_audio,
        ready: Some(owner.ready),
        end: owner.end.clone(),
    };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(|_, data, _, new| {
            report_state(&mut data.ready, &data.end, &data.name, &new);
        })
        .process(|stream, data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(first) = buffer.datas_mut().first_mut() else {
                return;
            };
            let (offset, size) = (
                first.chunk().offset() as usize,
                first.chunk().size() as usize,
            );
            if let Some(bytes) = first.data()
                && size > 0
                && let Some(bytes) = bytes.get(offset..offset.saturating_add(size).min(bytes.len()))
            {
                (data.on_audio)(bytes);
            }
        })
        .register()
        .map_err(|error| anyhow!("registering the microphone stream: {error}"))?;

    let pod_bytes = format::microphone_format_pod(rate, channels)?;
    let pod = Pod::from_bytes(&pod_bytes).context("invalid audio format pod")?;
    stream
        .connect(
            Direction::Input,
            None,
            connect_flags(target.is_some()),
            &mut [pod],
        )
        .map_err(|error| anyhow!("connecting the microphone stream: {error}"))?;

    tracing::info!(%name, rate, channels, "microphone stream opened");
    state.borrow_mut().streams.insert(
        owner.id,
        ActiveStream {
            name: format!("microphone {name}"),
            stream,
            listener: Box::new(listener),
            end: owner.end,
        },
    );
    Ok(())
}

/// How a stream connects. One for a chosen device (`targeted`) is not moved to another device
/// when its device goes away: it fails, and its owner hears of it.
fn connect_flags(targeted: bool) -> StreamFlags {
    let flags = StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS;
    if targeted {
        flags | StreamFlags::DONT_RECONNECT
    } else {
        flags
    }
}

/// Fails unless a device of `kind` named `id` is in the registry. Without the check PipeWire would
/// fall back to the default device for a target that is gone.
fn ensure_present(state: &StateRef, kind: DeviceKind, id: &str) -> anyhow::Result<()> {
    let present = state
        .borrow()
        .nodes
        .values()
        .any(|entry| entry.kind == kind && entry.device.id == id);
    if present {
        Ok(())
    } else {
        Err(anyhow!("no {} named {id}", kind.noun()))
    }
}

struct CameraData {
    name: String,
    format: CameraFormat,
    sink: CameraSink,
    ready: Option<Ready>,
    end: EndNotice,
    warned: bool,
}

fn open_camera(
    state: &StateRef,
    owner: Owner,
    target: &str,
    format: CameraFormat,
    sink: CameraSink,
) -> anyhow::Result<()> {
    ensure_present(state, DeviceKind::Camera, target)?;
    let core = state.borrow().core.clone();
    let mut props = properties! {
        *keys::MEDIA_TYPE => "Video",
        *keys::MEDIA_CATEGORY => "Capture",
        *keys::MEDIA_ROLE => "Camera",
        *keys::APP_NAME => "Remotini",
    };
    props.insert("target.object", target);
    let stream = StreamRc::new(core, "Remotini camera", props)
        .map_err(|error| anyhow!("creating the camera stream: {error}"))?;

    let data = CameraData {
        name: target.to_owned(),
        format,
        sink,
        ready: Some(owner.ready),
        end: owner.end.clone(),
        warned: false,
    };
    let listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(|_, data, _, new| {
            report_state(&mut data.ready, &data.end, &data.name, &new);
        })
        .process(|stream, data| {
            // Taking the buffer and dropping it unused hands it back to PipeWire.
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if !(data.sink.wanted)() {
                return;
            }
            let mut planes: SmallVec<[Plane<'_>; 4]> = SmallVec::new();
            for block in buffer.datas_mut() {
                let (offset, size, stride) = (
                    block.chunk().offset() as usize,
                    block.chunk().size() as usize,
                    usize::try_from(block.chunk().stride()).unwrap_or(0),
                );
                let Some(mapped) = block.data() else { break };
                let end = offset.saturating_add(size).min(mapped.len());
                let Some(bytes) = mapped.get(offset..end) else {
                    break;
                };
                planes.push(Plane { bytes, stride });
            }
            let Some(first) = planes.first() else { return };
            if first.bytes.is_empty() {
                return;
            }
            let CameraFormat {
                pixel,
                width,
                height,
                ..
            } = data.format;
            // The frame is built once, in the buffer that is handed over.
            let mut frame = Vec::with_capacity(match pixel {
                PixelFormat::Mjpeg => first.bytes.len(),
                _ => format::tight_len(pixel, width, height),
            });
            if format::repack(pixel, width, height, &planes, &mut frame) {
                (data.sink.deliver)(frame);
            } else if !data.warned {
                data.warned = true;
                tracing::warn!(name = %data.name, "dropping camera frames that are too small");
            }
        })
        .register()
        .map_err(|error| anyhow!("registering the camera stream: {error}"))?;

    let pod_bytes = format::camera_format_pod(format)?;
    let pod = Pod::from_bytes(&pod_bytes).context("invalid video format pod")?;
    let buffers_bytes = format::camera_buffers_pod()?;
    let buffers = Pod::from_bytes(&buffers_bytes).context("invalid buffers pod")?;
    stream
        .connect(
            Direction::Input,
            None,
            connect_flags(true),
            &mut [pod, buffers],
        )
        .map_err(|error| anyhow!("connecting the camera stream: {error}"))?;

    tracing::info!(device = target, ?format, "camera stream opened");
    state.borrow_mut().streams.insert(
        owner.id,
        ActiveStream {
            name: format!("camera {target}"),
            stream,
            listener: Box::new(listener),
            end: owner.end,
        },
    );
    Ok(())
}

/// Binds camera `device_id`'s node.
fn bind_camera(state: &State, device_id: &str) -> anyhow::Result<Node> {
    let entry = state
        .nodes
        .values()
        .find(|entry| entry.kind == DeviceKind::Camera && entry.device.id == device_id)
        .with_context(|| format!("no camera named {device_id}"))?;
    state
        .registry
        .bind(&entry.global)
        .map_err(|error| anyhow!("binding the camera node: {error}"))
}

/// Calls `finish` once PipeWire has handled everything asked of `node` so far.
fn after_barrier(
    state: &mut State,
    node: Node,
    listener: Option<NodeListener>,
    finish: Box<dyn FnOnce()>,
) -> anyhow::Result<()> {
    let seq = state
        .core
        .sync(0)
        .map_err(|error| anyhow!("syncing with PipeWire: {error}"))?;
    state.pending.push(Pending {
        seq,
        finish,
        _node: node,
        _listener: listener,
    });
    Ok(())
}

fn enumerate_formats(
    state: &StateRef,
    device_id: &str,
    reply: &mpsc::Sender<Result<Vec<CameraFormat>, String>>,
) -> anyhow::Result<()> {
    let mut borrowed = state.borrow_mut();
    let node = bind_camera(&borrowed, device_id)?;
    let formats = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&formats);
    let listener = node
        .add_listener_local()
        .param(move |_seq, id, _index, _next, param| {
            if id == ParamType::EnumFormat
                && let Some(param) = param
            {
                sink.borrow_mut()
                    .extend(format::formats_from_pod(param.as_bytes()));
            }
        })
        .register();
    node.enum_params(0, Some(ParamType::EnumFormat), 0, u32::MAX);
    let reply = reply.clone();
    let finish = Box::new(move || {
        let formats = format::dedupe(formats.take());
        tracing::debug!(count = formats.len(), "camera formats listed");
        let _ = reply.send(Ok(formats));
    });
    after_barrier(&mut borrowed, node, Some(listener), finish)
}

/// Reads the controls of camera `device_id`. Only V4L2 cameras have any: other sources key and
/// scale their properties differently.
fn enumerate_controls(
    state: &StateRef,
    device_id: &str,
    reply: &mpsc::Sender<Result<Controls, String>>,
) -> anyhow::Result<()> {
    let mut borrowed = state.borrow_mut();
    let node = bind_camera(&borrowed, device_id)?;
    let reader = Rc::new(RefCell::new(ControlsReader::default()));
    let v4l2 = Rc::new(Cell::new(false));
    let listener = {
        let reader = Rc::clone(&reader);
        let v4l2 = Rc::clone(&v4l2);
        node.add_listener_local()
            .info(move |info| {
                if let Some(props) = info.props() {
                    v4l2.set(props.get("device.api") == Some("v4l2"));
                }
            })
            .param(move |_seq, id, _index, _next, param| {
                if let Some(param) = param {
                    reader.borrow_mut().add(id, param.as_bytes());
                }
            })
            .register()
    };
    node.enum_params(0, Some(ParamType::PropInfo), 0, u32::MAX);
    node.enum_params(0, Some(ParamType::Props), 0, u32::MAX);
    let reply = reply.clone();
    let finish = Box::new(move || {
        let controls = if v4l2.get() {
            reader.take().finish()
        } else {
            Controls::new()
        };
        tracing::debug!(count = controls.len(), "camera controls listed");
        let _ = reply.send(Ok(controls));
    });
    after_barrier(&mut borrowed, node, Some(listener), finish)
}

/// Asks camera `device_id` to apply `changes`, in order. PipeWire doesn't say whether the camera
/// took them; reading the controls again does.
fn set_controls(
    state: &StateRef,
    device_id: &str,
    changes: &[(Control, i32)],
) -> anyhow::Result<()> {
    let bytes = controls::set_controls_pod(changes)?;
    let pod = Pod::from_bytes(&bytes).context("building the control pod")?;
    let mut borrowed = state.borrow_mut();
    let node = bind_camera(&borrowed, device_id)?;
    node.set_param(ParamType::Props, 0, pod);
    tracing::debug!(device = %device_id, ?changes, "camera controls changed");
    after_barrier(&mut borrowed, node, None, Box::new(|| {}))
}

// Methods the public handle uses to talk to the thread.

impl Capture {
    fn send(&self, command: Command) -> anyhow::Result<()> {
        self.inner
            .commands
            .send(command)
            .map_err(|_| anyhow!("the PipeWire thread has ended"))
    }

    fn next_id(&self) -> u64 {
        self.inner.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(super) fn start_microphone(
        &self,
        target: Option<String>,
        rate: u32,
        channels: u16,
        on_audio: AudioSink,
        ended: EndSink,
    ) -> anyhow::Result<u64> {
        self.await_ready()?;
        let id = self.next_id();
        let (ready, answer) = mpsc::channel();
        self.send(Command::OpenMicrophone {
            id,
            target,
            rate,
            channels,
            on_audio,
            ended,
            ready,
        })?;
        self.await_open(id, &answer)?;
        Ok(id)
    }

    pub(super) fn start_camera(
        &self,
        target: String,
        format: CameraFormat,
        sink: CameraSink,
        ended: EndSink,
    ) -> anyhow::Result<u64> {
        self.await_ready()?;
        let id = self.next_id();
        let (ready, answer) = mpsc::channel();
        self.send(Command::OpenCamera {
            id,
            target,
            format,
            sink,
            ended,
            ready,
        })?;
        self.await_open(id, &answer)?;
        Ok(id)
    }

    fn await_open(
        &self,
        id: u64,
        answer: &mpsc::Receiver<Result<(), String>>,
    ) -> anyhow::Result<()> {
        let outcome = match answer.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(message)) => anyhow!(message),
            Err(_) => anyhow!("the device did not start in time"),
        };
        self.close(id);
        Err(outcome)
    }

    /// The formats camera `device_id` offers (PipeWire `EnumFormat`, every size and frame rate
    /// spelled out). Blocks for at most about 7 s, 5 of them only while PipeWire is starting.
    ///
    /// # Errors
    ///
    /// No such camera, or it didn't answer in time.
    pub fn camera_formats(&self, device_id: &str) -> anyhow::Result<Vec<CameraFormat>> {
        self.ask_camera("formats", |reply| Command::CameraFormats {
            device_id: device_id.to_owned(),
            reply,
        })
    }

    /// The controls of camera `device_id` and their values now; none for a camera that isn't a V4L2
    /// device. Blocks for at most about 7 s, 5 of them only while PipeWire is starting.
    ///
    /// # Errors
    ///
    /// No such camera, or it didn't answer in time.
    pub fn camera_controls(&self, device_id: &str) -> anyhow::Result<Controls> {
        self.ask_camera("controls", |reply| Command::CameraControls {
            device_id: device_id.to_owned(),
            reply,
        })
    }

    /// Sends the command `ask` builds and waits for the camera's answer, its `what`.
    fn ask_camera<T>(
        &self,
        what: &str,
        ask: impl FnOnce(mpsc::Sender<Result<T, String>>) -> Command,
    ) -> anyhow::Result<T> {
        self.await_ready()?;
        let (reply, answer) = mpsc::channel();
        self.send(ask(reply))?;
        match answer.recv_timeout(FORMATS_TIMEOUT) {
            Ok(result) => result.map_err(|message| anyhow!(message)),
            Err(_) => Err(anyhow!("the camera did not list its {what} in time")),
        }
    }

    /// Asks camera `device_id` to apply `changes`, in order, without waiting. Whether the camera
    /// took them shows in [`Self::camera_controls`] afterwards.
    ///
    /// # Errors
    ///
    /// The PipeWire thread has ended.
    pub fn set_camera_controls(
        &self,
        device_id: &str,
        changes: Vec<(Control, i32)>,
    ) -> anyhow::Result<()> {
        self.send(Command::SetCameraControls {
            device_id: device_id.to_owned(),
            changes,
        })
    }

    /// Closes stream `id` and waits briefly until the loop has done it.
    pub(super) fn close(&self, id: u64) {
        let (done, answer) = mpsc::channel();
        if self.send(Command::Close { id, done }).is_ok() {
            let _ = answer.recv_timeout(CLOSE_TIMEOUT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str) -> Device {
        Device {
            id: id.into(),
            name: id.into(),
        }
    }

    #[test]
    fn virtual_and_duplex_sources_are_microphones() {
        for class in ["Audio/Source", "Audio/Source/Virtual", "Audio/Duplex"] {
            assert_eq!(device_kind(class), Some(DeviceKind::Microphone), "{class}");
        }
        assert_eq!(device_kind("Video/Source"), Some(DeviceKind::Camera));
        assert_eq!(device_kind("Audio/Sink"), None);
        assert_eq!(device_kind("Video/Sink"), None);
    }

    #[test]
    fn a_default_that_is_not_listed_falls_back_to_the_first_device() {
        let devices = [device("mic.a"), device("mic.b")];
        assert_eq!(
            listed_default(Some("mic.b"), &devices),
            Some("mic.b".into())
        );
        assert_eq!(
            listed_default(Some("sink.monitor"), &devices),
            Some("mic.a".into())
        );
        assert_eq!(listed_default(None, &devices), Some("mic.a".into()));
        assert_eq!(listed_default(Some("mic.a"), &[]), None);
    }
}
