//! Tests against the real PipeWire daemon and an attached webcam. Run with
//! `cargo test capture -- --ignored --nocapture --test-threads=1`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{
    Allowed, CameraFormat, CameraSink, Capture, Control, DeviceChoice, DeviceKind, PixelFormat,
};

fn capture() -> Capture {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    let capture = Capture::shared().expect("PipeWire reachable");
    // The thread starts in the background; wait for the first device list.
    for _ in 0..100 {
        if !capture.devices().devices(DeviceKind::Camera).is_empty()
            || !capture.devices().devices(DeviceKind::Microphone).is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    capture
}

fn webcam(capture: &Capture) -> String {
    let list = capture.devices();
    list.devices(DeviceKind::Camera)
        .iter()
        .find(|camera| camera.name.contains("C920"))
        .or(list.devices(DeviceKind::Camera).first())
        .expect("a camera")
        .id
        .clone()
}

fn format(pixel: PixelFormat, width: u32, height: u32, fps: u32) -> CameraFormat {
    CameraFormat {
        pixel,
        width,
        height,
        fps_num: fps,
        fps_den: 1,
    }
}

#[test]
#[ignore = "needs PipeWire and a camera"]
fn lists_devices() {
    let capture = capture();
    let list = capture.devices();
    println!("{list:#?}");
    assert!(!list.devices(DeviceKind::Microphone).is_empty());
    assert!(!list.devices(DeviceKind::Camera).is_empty());
    assert!(
        list.resolve(DeviceKind::Microphone, &DeviceChoice::Default)
            .is_some()
    );
    assert!(
        list.resolve(DeviceKind::Camera, &DeviceChoice::Default)
            .is_some()
    );
}

#[test]
#[ignore = "needs PipeWire and a camera"]
fn lists_camera_formats() {
    let capture = capture();
    let id = webcam(&capture);
    let formats = capture.camera_formats(&id).expect("formats");
    println!("{} formats", formats.len());
    for format in &formats {
        println!("{format:?}");
    }
    assert!(formats.contains(&format(PixelFormat::Mjpeg, 1920, 1080, 30)));
    assert!(formats.iter().any(|f| f.pixel == PixelFormat::Yuy2));
}

#[test]
#[ignore = "needs PipeWire and a V4L2 camera with a brightness control"]
fn reads_and_changes_camera_controls() {
    let capture = capture();
    let id = webcam(&capture);
    let controls = capture.camera_controls(&id).expect("controls");
    for (control, info) in &controls {
        println!("{control:?}: {info:?}");
    }
    let brightness = controls[&Control::Brightness].clone();
    let Allowed::Range { min, max, .. } = brightness.allowed else {
        panic!("brightness is a range");
    };
    let changed = if brightness.value == max { min } else { max };
    capture
        .set_camera_controls(&id, vec![(Control::Brightness, changed)])
        .expect("set");
    let read = capture.camera_controls(&id).expect("controls")[&Control::Brightness].value;
    capture
        .set_camera_controls(&id, vec![(Control::Brightness, brightness.value)])
        .expect("restore");
    assert_eq!(read, changed);
    assert_eq!(
        capture.camera_controls(&id).expect("controls")[&Control::Brightness].value,
        brightness.value
    );
}

fn run_camera(format: CameraFormat) -> (usize, Vec<u8>, usize) {
    let capture = capture();
    let id = webcam(&capture);
    let count = Arc::new(AtomicUsize::new(0));
    let first = Arc::new(Mutex::new(Vec::new()));
    let length = Arc::new(AtomicUsize::new(0));
    let stream = {
        let (count, first, length) = (count.clone(), first.clone(), length.clone());
        capture
            .open_camera(
                &id,
                format,
                CameraSink {
                    wanted: Box::new(|| true),
                    deliver: Box::new(move |frame| {
                        if count.fetch_add(1, Ordering::SeqCst) == 0 {
                            *first.lock().unwrap() = frame[..8.min(frame.len())].to_vec();
                        }
                        length.store(frame.len(), Ordering::SeqCst);
                    }),
                },
                Box::new(|reason| panic!("the camera stopped: {reason}")),
            )
            .expect("open camera")
    };
    std::thread::sleep(Duration::from_secs(2));
    drop(stream);
    let head = first.lock().unwrap().clone();
    (
        count.load(Ordering::SeqCst),
        head,
        length.load(Ordering::SeqCst),
    )
}

#[test]
#[ignore = "needs PipeWire and a camera"]
fn camera_mjpeg() {
    let (frames, head, length) = run_camera(format(PixelFormat::Mjpeg, 1280, 720, 30));
    println!("mjpeg: {frames} frames, last {length} bytes, head {head:02x?}");
    assert!(frames > 10);
    assert_eq!(&head[..2], &[0xFF, 0xD8]);
}

#[test]
#[ignore = "needs PipeWire and a camera"]
fn camera_yuy2() {
    let (frames, _, length) = run_camera(format(PixelFormat::Yuy2, 640, 480, 30));
    println!("yuy2: {frames} frames, {length} bytes each");
    assert!(frames > 10);
    assert_eq!(length, 640 * 480 * 2);
}

#[test]
#[ignore = "needs PipeWire and a camera"]
fn camera_nv12_if_offered() {
    let capture = capture();
    let id = webcam(&capture);
    let formats = capture.camera_formats(&id).expect("formats");
    let Some(offered) = formats.iter().find(|f| f.pixel == PixelFormat::Nv12) else {
        println!("no NV12 offered");
        return;
    };
    let (frames, _, length) = run_camera(*offered);
    println!("nv12 {offered:?}: {frames} frames, {length} bytes each");
    let pixels = (offered.width * offered.height) as usize;
    assert_eq!(length, pixels + pixels / 2);
}

#[test]
#[ignore = "needs PipeWire and a microphone"]
fn microphone_default() {
    let capture = capture();
    let bytes = Arc::new(AtomicUsize::new(0));
    let stream = {
        let bytes = bytes.clone();
        capture
            .open_microphone(
                None,
                48000,
                2,
                Box::new(move |chunk| {
                    bytes.fetch_add(chunk.len(), Ordering::SeqCst);
                }),
                Box::new(|reason| panic!("the microphone stopped: {reason}")),
            )
            .expect("open microphone")
    };
    std::thread::sleep(Duration::from_secs(1));
    drop(stream);
    let total = bytes.load(Ordering::SeqCst);
    println!("microphone: {total} bytes in 1 s");
    assert!((150_000..=230_000).contains(&total));
}

#[test]
#[ignore = "needs PipeWire"]
fn missing_devices_are_errors() {
    let capture = capture();
    assert!(
        capture
            .open_microphone(Some("nope"), 48000, 2, Box::new(|_| {}), Box::new(|_| {}))
            .is_err()
    );
    assert!(capture.camera_formats("nope").is_err());
    assert!(
        capture
            .open_camera(
                "nope",
                format(PixelFormat::Mjpeg, 640, 480, 30),
                CameraSink {
                    wanted: Box::new(|| true),
                    deliver: Box::new(|_| {}),
                },
                Box::new(|_| {}),
            )
            .is_err()
    );
}

#[test]
#[ignore = "needs PipeWire"]
fn watch_gets_no_spurious_error() {
    let capture = capture();
    let watcher = capture.watch();
    drop(watcher);
    capture.devices();
}

#[test]
#[ignore = "needs PipeWire"]
fn shared_does_not_block_and_names_are_remembered() {
    let started = std::time::Instant::now();
    Capture::shared().expect("PipeWire reachable");
    assert!(started.elapsed() < Duration::from_millis(500));
    let capture = capture();
    let list = capture.devices();
    let camera = list.devices(DeviceKind::Camera).first().expect("a camera");
    assert_eq!(
        capture.device_name(DeviceKind::Camera, &camera.id),
        Some(camera.name.clone())
    );
}

/// A virtual microphone (`pactl`, so PipeWire's PulseAudio server), removed when dropped.
struct VirtualMicrophone {
    module: Option<String>,
}

impl VirtualMicrophone {
    const NAME: &str = "remotini-live-test-mic";

    fn new(capture: &Capture) -> Self {
        let output = std::process::Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                "media.class=Audio/Source/Virtual",
                &format!("sink_name={}", Self::NAME),
            ])
            .output()
            .expect("pactl");
        assert!(output.status.success(), "pactl load-module failed");
        let microphone = Self {
            module: Some(String::from_utf8_lossy(&output.stdout).trim().to_owned()),
        };
        wait_for(|| {
            capture.with_devices(|list| {
                list.devices(DeviceKind::Microphone)
                    .iter()
                    .any(|d| d.id == Self::NAME)
            })
        });
        microphone
    }

    fn remove(&mut self) {
        if let Some(module) = self.module.take() {
            let _ = std::process::Command::new("pactl")
                .args(["unload-module", &module])
                .status();
        }
    }
}

impl Drop for VirtualMicrophone {
    fn drop(&mut self) {
        self.remove();
    }
}

fn wait_for(mut condition: impl FnMut() -> bool) {
    for _ in 0..60 {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out");
}

/// Opens the virtual microphone, counting its bytes and recording why it ended.
fn open_virtual(
    capture: &Capture,
) -> (
    super::CaptureStream,
    Arc<AtomicUsize>,
    Arc<Mutex<Option<String>>>,
) {
    let bytes = Arc::new(AtomicUsize::new(0));
    let ended = Arc::new(Mutex::new(None));
    let stream = {
        let (bytes, ended) = (bytes.clone(), ended.clone());
        capture
            .open_microphone(
                Some(VirtualMicrophone::NAME),
                48000,
                2,
                Box::new(move |chunk| {
                    bytes.fetch_add(chunk.len(), Ordering::SeqCst);
                }),
                Box::new(move |reason| *ended.lock().unwrap() = Some(reason)),
            )
            .expect("open microphone")
    };
    (stream, bytes, ended)
}

#[test]
#[ignore = "needs PipeWire with pactl"]
fn a_removed_microphone_ends_its_stream() {
    let capture = capture();
    let mut microphone = VirtualMicrophone::new(&capture);
    let (_stream, bytes, ended) = open_virtual(&capture);
    wait_for(|| bytes.load(Ordering::SeqCst) > 0);
    microphone.remove();
    wait_for(|| ended.lock().unwrap().is_some());
    // Not moved to another microphone: nothing arrives any more.
    let after = bytes.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(bytes.load(Ordering::SeqCst), after);
}

#[test]
#[ignore = "needs PipeWire with pactl, pw-dump, jq and pw-cli"]
fn a_destroyed_stream_ends_without_ending_the_thread() {
    let capture = capture();
    let _microphone = VirtualMicrophone::new(&capture);
    let (stream, bytes, ended) = open_virtual(&capture);
    wait_for(|| bytes.load(Ordering::SeqCst) > 0);
    // Destroy the stream's node from outside, as a PipeWire failure would. Found by its target:
    // every Remotini microphone stream has the same node name, also a real session's.
    let query = format!(
        r#"pw-dump | jq -r '.[] | select(.type == "PipeWire:Interface:Node" and .info.props["target.object"] == "{}") | .id'"#,
        VirtualMicrophone::NAME
    );
    let output = std::process::Command::new("sh")
        .args(["-c", &query])
        .output()
        .expect("pw-dump");
    let node = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    assert!(
        !node.is_empty() && !node.contains('\n'),
        "one test stream, not {node:?}"
    );
    let status = std::process::Command::new("pw-cli")
        .args(["destroy", &node])
        .status()
        .expect("pw-cli");
    assert!(status.success());
    wait_for(|| ended.lock().unwrap().is_some());
    drop(stream);
    // The PipeWire thread is still there: a new stream opens on it.
    assert!(capture.inner.alive.load(Ordering::SeqCst));
    let (again, bytes, _) = open_virtual(&capture);
    wait_for(|| bytes.load(Ordering::SeqCst) > 0);
    drop(again);
}

#[test]
#[ignore = "needs PipeWire with pactl"]
fn a_closed_stream_does_not_report_an_end() {
    let capture = capture();
    let _microphone = VirtualMicrophone::new(&capture);
    let (stream, bytes, ended) = open_virtual(&capture);
    wait_for(|| bytes.load(Ordering::SeqCst) > 0);
    drop(stream);
    std::thread::sleep(Duration::from_millis(300));
    assert!(ended.lock().unwrap().is_none());
}
