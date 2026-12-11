//! The microphone and camera of one connection: their channels on `drdynvc`, the queue their
//! data comes through, and the subscription to device changes. Both are released when the
//! connection ends.

use std::sync::Arc;
use std::time::Duration;

use ironrdp::dvc::DrdynvcClient;
use tokio::time::Instant;

use super::camera::{Camera, CameraLink};
use super::microphone::Microphone;
use super::uplink::{Uplink, UplinkReceiver};

/// The microphone and camera of one connection.
///
/// Built during the handshake, so it is dropped without a session when the handshake fails.
/// Dropping releases both devices either way; releasing what was never opened changes nothing.
pub(in crate::session) struct Links {
    /// What their channels send, for the loop to write.
    pub(in crate::session) uplink: UplinkReceiver,
    pub(in crate::session) microphone: Option<Microphone>,
    pub(in crate::session) camera: Option<CameraLink>,
    /// Changes of the devices present, while a microphone or camera is offered and PipeWire works.
    pub(in crate::session) devices_changed: Option<async_channel::Receiver<()>>,
    /// Woken when the devices should be looked at again: a camera's formats were read, Windows
    /// stopped the camera, or a stopped stream is to be opened again (see
    /// [`Self::recheck_deadline`]).
    pub(in crate::session) recheck: Option<Arc<tokio::sync::Notify>>,
    /// When to try subscribing to device changes again, while that failed (PipeWire not running).
    resubscribe_at: Instant,
}

/// How long after a failed subscription to device changes (PipeWire not available) to try again.
const RESUBSCRIBE_AFTER: Duration = Duration::from_secs(5);

impl Links {
    /// Registers the microphone and camera channels that are offered on `drdynvc`.
    pub(in crate::session) fn register(
        mut drdynvc: DrdynvcClient,
        microphone: Option<&Microphone>,
        camera: Option<&Camera>,
    ) -> (DrdynvcClient, Self) {
        let (uplink, receiver) = Uplink::new();
        if let Some(microphone) = microphone {
            drdynvc = drdynvc.with_listener(microphone.listener(uplink.clone()));
        }
        let camera = camera.map(|camera| camera.link(&uplink));
        if let Some(camera) = &camera {
            drdynvc = camera.register(drdynvc);
        }
        (drdynvc, Self::new(receiver, microphone.cloned(), camera))
    }

    fn new(
        uplink: UplinkReceiver,
        microphone: Option<Microphone>,
        camera: Option<CameraLink>,
    ) -> Self {
        // Both devices share one.
        let recheck = camera
            .as_ref()
            .map(CameraLink::recheck)
            .or_else(|| microphone.as_ref().map(Microphone::recheck));
        let mut links = Self {
            uplink,
            microphone,
            camera,
            devices_changed: None,
            recheck,
            resubscribe_at: Instant::now(),
        };
        links.subscribe(Instant::now(), watch_devices);
        links
    }

    /// Whether a microphone or camera is offered, so device changes matter.
    fn offered(&self) -> bool {
        self.microphone.is_some() || self.camera.is_some()
    }

    /// Subscribes to device changes unless already done. `watch` is `None` while PipeWire isn't
    /// available (it is restarted after a failure, with a delay): then it is tried again at
    /// [`Self::resubscribe_deadline`] and whenever the capture is synced.
    pub(in crate::session) fn subscribe(
        &mut self,
        now: Instant,
        watch: impl FnOnce() -> Option<async_channel::Receiver<()>>,
    ) {
        if !self.offered() || self.devices_changed.is_some() {
            return;
        }
        self.devices_changed = watch();
        if self.devices_changed.is_none() {
            self.resubscribe_at = now + RESUBSCRIBE_AFTER;
        }
    }

    /// When to sync the devices again: to read a camera's formats again after a failed read, or
    /// to open a stream again that stopped.
    pub(in crate::session) fn recheck_deadline(&self) -> Option<Instant> {
        let camera = self.camera.as_ref().and_then(CameraLink::recheck_at);
        let microphone = self.microphone.as_ref().and_then(Microphone::reopen_at);
        let at = [camera, microphone].into_iter().flatten().min()?;
        Some(Instant::from_std(at))
    }

    /// When [`Self::subscribe`] should be called again, if the subscription is missing.
    pub(in crate::session) fn resubscribe_deadline(&self) -> Option<Instant> {
        (self.offered() && self.devices_changed.is_none()).then_some(self.resubscribe_at)
    }
}

impl Drop for Links {
    fn drop(&mut self) {
        if let Some(microphone) = &self.microphone {
            microphone.release();
        }
        if let Some(camera) = &mut self.camera {
            camera.release();
        }
    }
}

/// Subscribes to changes of the local devices; `None` while PipeWire isn't available.
pub(in crate::session) fn watch_devices() -> Option<async_channel::Receiver<()>> {
    crate::capture::Capture::shared().map(|capture| capture.watch())
}

/// Waits for the devices present to change; pends forever without a subscription. Drops the
/// subscription once its channel closes.
pub(in crate::session) async fn devices_changed(
    subscription: &mut Option<async_channel::Receiver<()>>,
) {
    let Some(receiver) = subscription else {
        return std::future::pending().await;
    };
    if receiver.recv().await.is_err() {
        *subscription = None;
        return std::future::pending().await;
    }
    // Several changes arrive in a burst; one look covers them.
    while receiver.try_recv().is_ok() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links(offered: bool) -> Links {
        let (events, _) = async_channel::unbounded();
        let (_, receiver) = Uplink::new();
        let microphone = offered.then(|| Microphone::new(events, Arc::default()));
        // `new` asks PipeWire; the tests set the subscription themselves.
        let mut links = Links::new(receiver, microphone, None);
        links.devices_changed = None;
        links
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_subscription_is_tried_again_until_it_works() {
        let mut links = links(true);
        let start = Instant::now();
        links.subscribe(start, || None);
        assert!(links.devices_changed.is_none());
        assert_eq!(
            links.resubscribe_deadline(),
            Some(start + RESUBSCRIBE_AFTER)
        );
        // Called again too early or not, it only tries to get one while there is none.
        let (tx, rx) = async_channel::bounded(1);
        links.subscribe(start + RESUBSCRIBE_AFTER, || Some(rx));
        assert!(links.devices_changed.is_some());
        assert_eq!(links.resubscribe_deadline(), None);
        // A subscription that exists is left alone.
        links.subscribe(start, || unreachable!("already subscribed"));
        drop(tx);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_subscribed_without_a_microphone_or_camera() {
        let mut links = links(false);
        links.subscribe(Instant::now(), || unreachable!("nothing is offered"));
        assert_eq!(links.resubscribe_deadline(), None);
    }
}
