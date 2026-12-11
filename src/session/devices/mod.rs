//! Microphone and camera redirection: [`microphone`] (MS-RDPEAI) and [`camera`] (MS-RDPECAM),
//! [`uplink`], the queue that carries their data to the session loop, and [`links`], both of them
//! as one connection uses them.
//!
//! This module holds what they share: the wanted state, finding a device, telling the UI what a
//! device is doing, and the threads that keep the session loop from waiting on devices.

pub(super) mod camera;
pub(super) mod links;
pub(super) mod microphone;
pub(super) mod uplink;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::{Capture, Device};
use crate::session::{CaptureActivity, DeviceChoice, DeviceKind, SessionEvent};
use crate::sync::LockExt;

/// What the UI last asked of a microphone or camera ([`SessionCommand::SetCapture`]). Both start
/// off.
///
/// [`SessionCommand::SetCapture`]: super::SessionCommand::SetCapture
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(in crate::session) struct CaptureWish {
    pub on: bool,
    pub device: DeviceChoice,
}

/// The device `choice` designates now, or what to tell the user about why there is none.
fn find_device(kind: DeviceKind, choice: &DeviceChoice) -> Result<Device, String> {
    let capture = shared_capture()?;
    capture
        .with_devices(|list| list.resolve(kind, choice).cloned())
        .ok_or_else(|| missing_message(kind, choice, |id| capture.device_name(kind, id)))
}

/// The ids of the devices of `kind` present now, sorted; empty without PipeWire.
fn present_ids(kind: DeviceKind) -> Vec<String> {
    let Some(capture) = Capture::shared() else {
        return Vec::new();
    };
    let mut ids = capture.with_devices(|list| {
        list.devices(kind)
            .iter()
            .map(|device| device.id.clone())
            .collect::<Vec<_>>()
    });
    ids.sort();
    ids
}

/// Whether a device of `kind` with `id` is present now.
fn is_present(kind: DeviceKind, id: &str) -> bool {
    Capture::shared().is_some_and(|capture| {
        capture.with_devices(|list| list.devices(kind).iter().any(|device| device.id == id))
    })
}

/// The app's PipeWire connection, or what to tell the user about why there is none.
fn shared_capture() -> Result<Capture, String> {
    Capture::shared().ok_or_else(|| "PipeWire is not available".to_owned())
}

/// The message for a device that is not there. `name_of` gives the last known display name.
fn missing_message(
    kind: DeviceKind,
    choice: &DeviceChoice,
    name_of: impl FnOnce(&str) -> Option<String>,
) -> String {
    match choice {
        DeviceChoice::Default => format!("No {} is connected", kind.noun()),
        DeviceChoice::Device(id) => {
            format!(
                "{} is not connected",
                name_of(id).unwrap_or_else(|| id.clone())
            )
        }
    }
}

// ---- streams that stop -----------------------------------------------------------------------

/// How long after a stream stopped by itself the device is opened again.
const REOPEN_DELAY: Duration = Duration::from_secs(2);
/// A stream that stops sooner than this after it opened is not opened again by itself: the device
/// would likely fail again at once. Turning the device off and on, or Windows opening it again,
/// still tries again; for the microphone, so does a change of the devices present.
const REOPEN_MIN_RUN: Duration = Duration::from_secs(10);

/// When to open a stream again that stopped by itself at `now` after running for `ran`: after
/// [`REOPEN_DELAY`], unless it ran less than [`REOPEN_MIN_RUN`]. The session loop sleeps until then
/// and reconciles the devices.
fn reopen_at(ran: Duration, now: Instant) -> Option<Instant> {
    (ran >= REOPEN_MIN_RUN).then(|| now + REOPEN_DELAY)
}

/// What to tell the user about `device`'s stream that stopped by itself.
fn stopped_message(device: &Device, reason: &str) -> String {
    format!("{} stopped: {reason}", device.name)
}

// ---- threads ---------------------------------------------------------------------------------

type Job = Box<dyn FnOnce() + Send>;

/// A thread that runs jobs one after the other, for what may take seconds (opening and closing
/// local devices) and so must never run on the session loop. Jobs run in the order they were
/// submitted. Cheap to clone; the thread ends when the last handle is gone.
#[derive(Clone)]
struct Worker {
    jobs: mpsc::Sender<Job>,
}

impl Worker {
    fn new(name: &str) -> Self {
        let (jobs, queue) = mpsc::channel::<Job>();
        let spawned = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || queue.into_iter().for_each(|job| job()));
        if let Err(error) = spawned {
            // The queue went with the closure: jobs then run where they are submitted.
            tracing::warn!(%error, name, "could not start a device thread");
        }
        Self { jobs }
    }

    fn run(&self, job: impl FnOnce() + Send + 'static) {
        if let Err(mpsc::SendError(job)) = self.jobs.send(Box::new(job)) {
            job();
        }
    }
}

/// A value that is dropped on a [`Worker`], for streams whose closing waits for PipeWire.
struct Offloaded<T: Send + 'static> {
    value: Option<T>,
    worker: Worker,
}

impl<T: Send + 'static> Offloaded<T> {
    fn new(value: T, worker: &Worker) -> Self {
        Self {
            value: Some(value),
            worker: worker.clone(),
        }
    }
}

impl<T: Send + 'static> Drop for Offloaded<T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            self.worker.run(move || drop(value));
        }
    }
}

/// Stops a local stream's data synchronously. Closing a stream is queued on a [`Worker`] and takes
/// a while; until it runs, PipeWire keeps calling the stream's callbacks. The callbacks hold a
/// [`ValveHandle`] and drop what they get once the `Valve` is closed or dropped.
struct Valve {
    open: Arc<AtomicBool>,
}

/// The callbacks' side of a [`Valve`].
#[derive(Clone)]
struct ValveHandle {
    open: Arc<AtomicBool>,
}

impl Valve {
    fn new() -> Self {
        Self {
            open: Arc::new(AtomicBool::new(true)),
        }
    }

    fn handle(&self) -> ValveHandle {
        ValveHandle {
            open: Arc::clone(&self.open),
        }
    }
}

impl Drop for Valve {
    fn drop(&mut self) {
        self.open.store(false, Ordering::Release);
    }
}

impl ValveHandle {
    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
}

/// How far behind real time a [`Paced`] thread may fall before it skips ahead instead of bursting.
const MAX_LAG_TICKS: u32 = 5;

/// When the tick after the one due at `previous` is due. A thread that fell far behind (the machine
/// was suspended, the thread starved) starts over from `now` instead of ticking in a burst.
fn next_deadline(previous: Instant, now: Instant, interval: Duration) -> Instant {
    let next = previous + interval;
    if now > next + interval * MAX_LAG_TICKS {
        now + interval
    } else {
        next
    }
}

/// A thread that calls a function every `interval` until dropped (silent microphone packets, black
/// camera frames).
struct Paced {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Paced {
    /// Calls `tick` once per `interval`, the first time after one. The thread ends by itself when
    /// `tick` returns false.
    fn start(
        name: &str,
        interval: Duration,
        mut tick: impl FnMut() -> bool + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let mut due = Instant::now() + interval;
                while !flag.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if now < due {
                        std::thread::park_timeout(due - now);
                        continue;
                    }
                    if !tick() {
                        break;
                    }
                    due = next_deadline(due, Instant::now(), interval);
                }
            })
            .inspect_err(|error| tracing::warn!(%error, name, "could not start a paced thread"))
            .ok();
        Self { stop, thread }
    }
}

impl Drop for Paced {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Sends [`SessionEvent::Capture`] whenever the activity of one kind of device changes. Usable from
/// any thread.
struct ActivityReporter {
    kind: DeviceKind,
    events: async_channel::Sender<SessionEvent>,
    last: Mutex<CaptureActivity>,
}

impl ActivityReporter {
    fn new(kind: DeviceKind, events: async_channel::Sender<SessionEvent>) -> Self {
        Self {
            kind,
            events,
            last: Mutex::new(CaptureActivity {
                kind,
                requested: false,
                live: false,
                problem: None,
            }),
        }
    }

    /// Reports the activity unless it is what was reported last. A problem is only reported while
    /// the device is not live.
    fn report(&self, requested: bool, live: bool, problem: Option<String>) {
        let activity = CaptureActivity {
            kind: self.kind,
            requested,
            live,
            problem: problem.filter(|_| !live),
        };
        let mut last = self.last.locked();
        if *last == activity {
            return;
        }
        tracing::debug!(?activity, "capture activity changed");
        last.clone_from(&activity);
        let _ = self.events.try_send(SessionEvent::Capture(activity));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_missing_device_is_named_by_its_id() {
        let message = missing_message(
            DeviceKind::Microphone,
            &DeviceChoice::Device("mic.zz".into()),
            |_| None,
        );
        assert_eq!(message, "mic.zz is not connected");
        let message = missing_message(DeviceKind::Microphone, &DeviceChoice::Default, |_| None);
        assert_eq!(message, "No microphone is connected");
    }

    #[test]
    fn a_missing_device_is_named_by_its_last_known_name() {
        let message = missing_message(
            DeviceKind::Camera,
            &DeviceChoice::Device("cam.a".into()),
            |id| (id == "cam.a").then(|| "HD Pro Webcam C920".to_owned()),
        );
        assert_eq!(message, "HD Pro Webcam C920 is not connected");
    }

    #[test]
    fn deadlines_advance_evenly_and_skip_a_long_stall() {
        let start = Instant::now();
        let interval = Duration::from_millis(20);
        // On time, or a little late: the schedule is kept.
        assert_eq!(next_deadline(start, start, interval), start + interval);
        let late = start + interval * 3;
        assert_eq!(next_deadline(start, late, interval), start + interval);
        // Far behind: start over from now.
        let stalled = start + Duration::from_secs(10);
        assert_eq!(next_deadline(start, stalled, interval), stalled + interval);
    }

    #[test]
    fn dropping_a_valve_stops_its_handles_at_once() {
        let valve = Valve::new();
        let (first, second) = (valve.handle(), valve.handle());
        assert!(first.is_open() && second.is_open());
        drop(valve);
        assert!(!first.is_open() && !second.is_open());
    }

    #[test]
    fn a_paced_thread_ticks_until_dropped_or_done() {
        let ticks = Arc::new(Mutex::new(0u32));
        let counter = Arc::clone(&ticks);
        let paced = Paced::start("test-paced", Duration::from_millis(2), move || {
            *counter.lock().unwrap() += 1;
            true
        });
        std::thread::sleep(Duration::from_millis(50));
        drop(paced);
        let after_drop = *ticks.lock().unwrap();
        assert!(after_drop >= 2, "{after_drop}");
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(*ticks.lock().unwrap(), after_drop, "no tick after the drop");

        let once = Arc::new(Mutex::new(0u32));
        let counter = Arc::clone(&once);
        let finished = Paced::start("test-paced-once", Duration::from_millis(1), move || {
            *counter.lock().unwrap() += 1;
            false
        });
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(*once.lock().unwrap(), 1);
        drop(finished);
    }

    #[test]
    fn the_worker_runs_jobs_in_order_and_drops_values_on_its_thread() {
        let worker = Worker::new("test-worker");
        let (tx, rx) = mpsc::channel();
        for n in 0..5 {
            let tx = tx.clone();
            worker.run(move || tx.send(n).unwrap());
        }
        let seen: Vec<_> = rx.iter().take(5).collect();
        assert_eq!(seen, [0, 1, 2, 3, 4]);

        struct NotesThread(mpsc::Sender<std::thread::ThreadId>);
        impl Drop for NotesThread {
            fn drop(&mut self) {
                let _ = self.0.send(std::thread::current().id());
            }
        }
        let (tx, rx) = mpsc::channel();
        drop(Offloaded::new(NotesThread(tx), &worker));
        let dropped_on = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_ne!(dropped_on, std::thread::current().id());
    }

    #[test]
    fn reporting_is_deduplicated() {
        let (tx, rx) = async_channel::unbounded();
        let reporter = ActivityReporter::new(DeviceKind::Microphone, tx);
        reporter.report(false, false, None);
        assert!(rx.try_recv().is_err(), "nothing changed from the start");
        reporter.report(true, false, Some("gone".into()));
        reporter.report(true, false, Some("gone".into()));
        reporter.report(true, true, Some("ignored while live".into()));
        reporter.report(true, true, None);
        let mut seen = Vec::new();
        while let Ok(SessionEvent::Capture(activity)) = rx.try_recv() {
            seen.push((activity.requested, activity.live, activity.problem));
        }
        assert_eq!(
            seen,
            [(true, false, Some("gone".to_owned())), (true, true, None)]
        );
    }
}
