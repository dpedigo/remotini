//! Tests against the real PipeWire daemon and an attached webcam. Run with
//! `cargo test capture -- --ignored --nocapture --test-threads=1`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{CameraFormat, CameraSink, Capture, DeviceChoice, DeviceKind, PixelFormat};

fn capture() -> Capture {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    let capture = Capture::shared().expect("PipeWire reachable");
    // The thread starts in the background; wait for the first device list.
    for _ in 0..100 {
        if !capture.devices().cameras.is_empty() || !capture.devices().microphones.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    capture
}

fn webcam(capture: &Capture) -> String {
    let list = capture.devices();
    list.cameras
        .iter()
        .find(|camera| camera.name.contains("C920"))
        .or(list.cameras.first())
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
    assert!(!list.microphones.is_empty());
    assert!(!list.cameras.is_empty());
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
            .open_microphone(Some("nope"), 48000, 2, Box::new(|_| {}))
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
                }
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
    let camera = list.cameras.first().expect("a camera");
    assert_eq!(
        capture.device_name(DeviceKind::Camera, &camera.id),
        Some(camera.name.clone())
    );
}
