//! Microphone redirection (MS-RDPEAI): the `AUDIO_INPUT` dynamic channel.
//!
//! Windows opens and closes the channel's capture as applications start and stop recording, and keeps
//! its microphone for the whole session. So the server always gets a stream while it records: the
//! chosen local microphone when the microphone is on and present, silence otherwise. Switching between
//! the two, or between devices, never touches the channel.
//!
//! [`Microphone`] outlives reconnects. Each connection registers [`AudioInputListener`], which hands a
//! new [`RdpeaiClient`] to every channel the server opens.

use std::sync::{Arc, Mutex};

use crate::sync::LockExt;
use std::time::{Duration, Instant};

use ironrdp::dvc::{DvcChannelListener, DvcClientProcessor};
use ironrdp::pdu::PduResult;
use ironrdp::rdpsnd::codec::AudioEncoder;
use ironrdp::rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpeai::client::{AudioPacketSink, RdpeaiCaptureHandler, RdpeaiClient};
use ironrdp_rdpeai::pdu::{MAX_DATA_PACKET_SIZE, OpenReplyPdu, pcm_format};

use super::uplink::{Uplink, audio_packets};
use super::{
    ActivityReporter, CaptureWish, Offloaded, Paced, Valve, ValveHandle, Worker, find_device,
    present_ids, reopen_at, shared_capture, stopped_message,
};
use crate::capture::{CaptureStream, Device, EndSink};
use crate::session::{DeviceChoice, DeviceKind, SessionEvent};
use tokio::sync::Notify;

/// The sample rates and channel counts offered, preferred first.
const OFFERED_RATES: [(u16, u32); 8] = [
    (1, 48_000),
    (1, 44_100),
    (1, 22_050),
    (1, 16_000),
    (1, 8_000),
    (2, 48_000),
    (2, 44_100),
    (2, 16_000),
];

/// `KSDATAFORMAT_SUBTYPE_PCM`, the sub-format of `WAVE_FORMAT_EXTENSIBLE` PCM, as sent on the wire.
const SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

/// The shared state of the microphone. Cheap to clone.
#[derive(Clone)]
pub(in crate::session) struct Microphone {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    reporter: ActivityReporter,
    /// Opens and closes the local microphone, which can take seconds and must not hold up the
    /// session loop. Results come back through [`Microphone::opened`].
    worker: Worker,
    /// Wakes the session loop when a stopped stream is to be opened again. Shared with the camera.
    recheck: Arc<Notify>,
}

struct State {
    wish: CaptureWish,
    /// The capture Windows has open, if any.
    open: Option<Open>,
    next_id: u64,
    /// Numbers the choices of source, so an open that finishes late knows it was replaced.
    choices: u64,
    /// Why the wanted microphone is not there.
    missing: Option<String>,
    /// The device that could not be opened, or whose stream stopped. Only holds while it is still
    /// the wanted one, the devices present are the same and Windows keeps the same capture open;
    /// any other change tries again.
    open_failed: Option<OpenFailed>,
}

struct OpenFailed {
    id: String,
    message: String,
    /// The microphones present when it failed, sorted.
    present: Vec<String>,
    /// When to try again anyway: set for a stream that stopped after running a while.
    reopen_at: Option<Instant>,
}

impl OpenFailed {
    /// Whether the failure still counts at `now` for `wanted`, with `present` microphones around.
    fn holds(&self, wanted: Option<&str>, present: &[String], now: Instant) -> bool {
        wanted == Some(self.id.as_str())
            && self.present == present
            && self.reopen_at.is_none_or(|at| now < at)
    }
}

struct Open {
    id: u64,
    pipeline: Arc<Pipeline>,
    rate: u32,
    channels: u16,
    /// What was chosen last; `None` until the first choice and after a restart at another format.
    chosen: Option<Chosen>,
    /// The number of the choice, from [`State::choices`].
    choice: u64,
    /// Silent packets, while the real microphone isn't delivering.
    silence: Option<Paced>,
    /// The real microphone once it is open, and when it opened.
    stream: Option<(Instant, Offloaded<CaptureStream>)>,
    /// Lets the real microphone's audio through; closed as soon as the stream is let go, while
    /// the worker is still closing it.
    valve: Option<Valve>,
}

impl Open {
    /// Lets go of the real microphone and the silence. No more of the microphone's audio reaches
    /// the pipeline from here on, even before its stream is closed.
    fn stop_sources(&mut self) {
        self.valve = None;
        self.stream = None;
        self.silence = None;
    }

    /// Sends silent packets until the real microphone delivers.
    fn start_silence(&mut self) {
        let mut pipeline = self.pipeline.inner.locked();
        pipeline.buffer.clear();
        let interval = packet_interval(pipeline.packet_size, self.rate, self.channels);
        let packet = vec![0u8; pipeline.packet_size];
        drop(pipeline);
        let feed = Arc::clone(&self.pipeline);
        self.silence = Some(Paced::start("rdp-silence", interval, move || {
            feed.push(&packet);
            true
        }));
    }
}

/// Where the packets of an open capture should come from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Chosen {
    Silence,
    /// The device with this id.
    Device(String),
}

impl Microphone {
    pub(in crate::session) fn new(
        events: async_channel::Sender<SessionEvent>,
        recheck: Arc<Notify>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    wish: CaptureWish::default(),
                    open: None,
                    next_id: 0,
                    choices: 0,
                    missing: None,
                    open_failed: None,
                }),
                reporter: ActivityReporter::new(DeviceKind::Microphone, events),
                worker: Worker::new("microphone-control"),
                recheck,
            }),
        }
    }

    pub(in crate::session) fn listener(&self, uplink: Uplink) -> AudioInputListener {
        AudioInputListener {
            microphone: self.clone(),
            uplink,
        }
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut state = self.inner.state.locked();
        let result = f(&mut state);
        let live = state
            .open
            .as_ref()
            .is_some_and(|open| open.stream.is_some());
        let problem = state
            .wish
            .on
            .then(|| {
                let failed = state.open_failed.as_ref().map(|failed| &failed.message);
                state.missing.as_ref().or(failed).cloned()
            })
            .flatten();
        self.inner
            .reporter
            .report(state.open.is_some(), live, problem);
        result
    }

    /// Makes the microphone what the user last asked for, and looks again at which devices are
    /// present. Opening the device happens in the background.
    pub(in crate::session) fn apply(&self, wish: &CaptureWish) {
        self.with_state(|state| {
            if state.wish != *wish {
                tracing::info!(
                    on = wish.on,
                    device = %wish.device,
                    "microphone redirection {}",
                    if wish.on { "on" } else { "off" }
                );
                state.wish = wish.clone();
            }
            self.reselect(state);
        });
    }

    /// The connection ended: nothing is open any more.
    pub(in crate::session) fn release(&self) {
        self.with_state(|state| state.open = None);
    }

    /// Windows opened capture. Returns an id for [`Self::close`], or why it can't be done.
    fn open(
        &self,
        capture_format: &AudioFormat,
        encode_format: &AudioFormat,
        packet_size: usize,
        sink: AudioPacketSink,
    ) -> Result<u64, &'static str> {
        if packet_size == 0 || packet_size > MAX_DATA_PACKET_SIZE {
            return Err("invalid packet size");
        }
        if !is_pcm16(capture_format) {
            return Err("the capture format is not 16-bit PCM");
        }
        let encoder = encoder_for(capture_format, encode_format)?;
        let pipeline = Arc::new(Pipeline::new(sink, packet_size, encoder));
        let id = self.with_state(|state| {
            state.next_id += 1;
            let id = state.next_id;
            // A second open replaces the first. A device that failed is tried again.
            state.open = None;
            state.open_failed = None;
            state.open = Some(Open {
                id,
                pipeline,
                rate: capture_format.n_samples_per_sec,
                channels: capture_format.n_channels,
                chosen: None,
                choice: 0,
                silence: None,
                stream: None,
                valve: None,
            });
            self.reselect(state);
            id
        });
        tracing::info!(
            rate = capture_format.n_samples_per_sec,
            channels = capture_format.n_channels,
            encoding = ?encode_format.format,
            packet_size,
            "Windows opened the microphone"
        );
        Ok(id)
    }

    /// Windows changed the encoding while capture stays open. `confirm` queues the confirmation; it
    /// runs while no packet can be delivered, so packets of the old encoding stay before it and
    /// those of the new one after.
    fn change_format(
        &self,
        encode_format: &AudioFormat,
        confirm: &mut dyn FnMut() -> PduResult<()>,
    ) -> PduResult<bool> {
        self.with_state(|state| {
            let Some(open) = state.open.as_mut() else {
                return Ok(false);
            };
            let capture_format = pcm_format(
                encode_format.n_channels,
                encode_format.n_samples_per_sec,
                16,
            );
            let encoder = match encoder_for(&capture_format, encode_format) {
                Ok(encoder) => encoder,
                Err(reason) => {
                    tracing::warn!(
                        ?encode_format,
                        reason,
                        "rejecting a microphone format change"
                    );
                    return Ok(false);
                }
            };
            let restart = open.rate != capture_format.n_samples_per_sec
                || open.channels != capture_format.n_channels;
            if restart {
                // The device is reopened at the new rate and channel count. The sources stop
                // before the pipeline is locked: the silent feed may be waiting for it.
                open.stop_sources();
                open.chosen = None;
            }
            {
                let mut pipeline = open.pipeline.inner.locked();
                pipeline.buffer.clear();
                pipeline.encoder = encoder;
                // No packet of the new encoding is delivered before the confirmation is queued.
                confirm()?;
            }
            open.rate = capture_format.n_samples_per_sec;
            open.channels = capture_format.n_channels;
            tracing::debug!(?encode_format, restart, "microphone encoding changed");
            self.reselect(state);
            Ok(true)
        })
    }

    /// Windows closed the capture opened as `id`.
    fn close(&self, id: u64) {
        self.with_state(|state| {
            if state.open.as_ref().is_some_and(|open| open.id == id) {
                state.open = None;
                tracing::info!("Windows closed the microphone");
            }
        });
    }

    /// Brings the source of the open capture in line with the wish and the devices present: the
    /// wanted microphone when it is on and present, silence otherwise. Nothing here waits for a
    /// device: silence flows while the microphone opens in the background, and [`Self::opened`]
    /// switches over.
    fn reselect(&self, state: &mut State) {
        let probe = state
            .wish
            .on
            .then(|| find_device(DeviceKind::Microphone, &state.wish.device));
        state.missing = probe
            .as_ref()
            .and_then(|found| found.as_ref().err().cloned());
        let wanted: Option<Device> = probe.and_then(Result::ok);
        // A failed device is not tried again until the device, the wish or the devices present
        // change (or Windows opens a new capture, see `open`).
        let mut retry = false;
        if let Some(failed) = &state.open_failed {
            let wanted_id = wanted.as_ref().map(|device| device.id.as_str());
            let present = present_ids(DeviceKind::Microphone);
            if !failed.holds(wanted_id, &present, Instant::now()) {
                retry = wanted_id == Some(failed.id.as_str());
                state.open_failed = None;
            }
        }
        let Some(open) = state.open.as_mut() else {
            return;
        };
        if retry {
            open.chosen = None;
        }
        let choice = wanted
            .as_ref()
            .map_or(Chosen::Silence, |device| Chosen::Device(device.id.clone()));
        if open.chosen.as_ref() == Some(&choice) {
            return;
        }
        // The old sources go first: the new one may need the same device. Closing the old stream
        // is queued on the worker ahead of opening the new one.
        open.stop_sources();
        state.choices += 1;
        open.choice = state.choices;
        open.chosen = Some(choice);
        open.start_silence();
        let Some(device) = wanted else {
            tracing::info!(
                problem = state.missing.as_deref(),
                "sending silence instead of a microphone"
            );
            return;
        };
        tracing::info!(device = %device.id, "opening the microphone");
        let target =
            matches!(state.wish.device, DeviceChoice::Device(_)).then(|| device.id.clone());
        let microphone = self.clone();
        let pipeline = Arc::clone(&open.pipeline);
        let (id, choice, rate, channels) = (open.id, open.choice, open.rate, open.channels);
        let valve = Valve::new();
        let gate = valve.handle();
        open.valve = Some(valve);
        self.inner.worker.run(move || {
            // Weak, like the camera's: the stream holds the callback, the microphone the stream.
            let ended: EndSink = {
                let (inner, device) = (Arc::downgrade(&microphone.inner), device.clone());
                Box::new(move |reason| {
                    if let Some(inner) = inner.upgrade() {
                        Microphone { inner }.ended(id, choice, &device, &reason);
                    }
                })
            };
            let opened = open_device(
                &device,
                target.as_deref(),
                rate,
                channels,
                pipeline,
                gate,
                ended,
            );
            microphone.opened(id, choice, &device, opened);
        });
    }

    /// The background open of the microphone chosen as `choice` of the capture `open_id` ended.
    fn opened(
        &self,
        open_id: u64,
        choice: u64,
        device: &Device,
        result: Result<CaptureStream, String>,
    ) {
        // A stream nobody wants any more is closed here, on the worker, after the lock is gone.
        let mut unwanted = None;
        self.with_state(|state| {
            let State {
                open, open_failed, ..
            } = state;
            let current = open
                .as_mut()
                .filter(|open| open.id == open_id && open.choice == choice);
            match (current, result) {
                (Some(open), Ok(stream)) => {
                    open.silence = None;
                    open.pipeline.inner.locked().buffer.clear();
                    open.stream =
                        Some((Instant::now(), Offloaded::new(stream, &self.inner.worker)));
                    *open_failed = None;
                    tracing::info!(device = %device.id, "sending the microphone");
                }
                (Some(_), Err(message)) => {
                    // Silence keeps flowing; the device stays chosen, so nothing tries again
                    // until something changes (see `OpenFailed`).
                    tracing::info!(problem = %message, "sending silence instead of a microphone");
                    *open_failed = Some(OpenFailed {
                        id: device.id.clone(),
                        message,
                        present: present_ids(DeviceKind::Microphone),
                        reopen_at: None,
                    });
                }
                (None, Ok(stream)) => unwanted = Some(stream),
                (None, Err(_)) => {}
            }
        });
        drop(unwanted);
    }

    /// The microphone chosen as `choice` of the capture `open_id` stopped by itself (called on the
    /// PipeWire thread). Silence takes over, as after a failed open, and the session loop opens the
    /// microphone again at `reopen_at` if it had been running for a while.
    fn ended(&self, open_id: u64, choice: u64, device: &Device, reason: &str) {
        let present = present_ids(DeviceKind::Microphone);
        let reopens = self.with_state(|state| {
            let State {
                open,
                open_failed,
                choices,
                ..
            } = state;
            let Some(open) = open
                .as_mut()
                .filter(|open| open.id == open_id && open.choice == choice)
            else {
                return false;
            };
            // Before `opened` took the stream, it ran for no time.
            let ran = open
                .stream
                .as_ref()
                .map_or(Duration::ZERO, |(opened_at, _)| opened_at.elapsed());
            open.stop_sources();
            open.start_silence();
            // A new number makes `opened` close a stream it is still about to take. The device
            // stays chosen, so nothing opens it again until something changes or `reopen_at`.
            *choices += 1;
            open.choice = *choices;
            let message = stopped_message(device, reason);
            tracing::info!(problem = %message, "sending silence instead of a microphone");
            let reopen_at = reopen_at(ran, Instant::now());
            *open_failed = Some(OpenFailed {
                id: device.id.clone(),
                message,
                present,
                reopen_at,
            });
            reopen_at.is_some()
        });
        if reopens {
            self.inner.recheck.notify_one();
        }
    }

    /// Wakes the session loop when [`Self::reopen_at`] changed.
    pub(in crate::session) fn recheck(&self) -> Arc<Notify> {
        Arc::clone(&self.inner.recheck)
    }

    /// When the session loop should apply the wish again to open a stopped microphone again.
    pub(in crate::session) fn reopen_at(&self) -> Option<Instant> {
        self.inner.state.locked().open_failed.as_ref()?.reopen_at
    }
}

/// Opens `device` (`target`: its node name, or `None` to follow the system default) and feeds its
/// PCM into `pipeline`. Blocks, so only on the worker.
fn open_device(
    device: &Device,
    target: Option<&str>,
    rate: u32,
    channels: u16,
    pipeline: Arc<Pipeline>,
    gate: ValveHandle,
    ended: EndSink,
) -> Result<CaptureStream, String> {
    let capture = shared_capture()?;
    capture
        .open_microphone(
            target,
            rate,
            channels,
            Box::new(move |data| {
                if gate.is_open() {
                    pipeline.push(data);
                }
            }),
            ended,
        )
        .map_err(|error| {
            tracing::warn!(device = %device.id, error = %format!("{error:#}"), "could not open the microphone");
            format!("Could not open {}: {error:#}", device.name)
        })
}

// ---- packets ---------------------------------------------------------------------------------

/// Cuts PCM into packets of `Open`'s size and encodes them. Real capture and silence both push into
/// it, one at a time.
struct Pipeline {
    inner: Mutex<PipelineState>,
}

struct PipelineState {
    sink: AudioPacketSink,
    packet_size: usize,
    buffer: Vec<u8>,
    /// For the negotiated format; `None` sends the PCM as it is.
    encoder: Option<AudioEncoder>,
    /// Samples of the packet being encoded, reused.
    pcm: Vec<i16>,
}

impl Pipeline {
    fn new(sink: AudioPacketSink, packet_size: usize, encoder: Option<AudioEncoder>) -> Self {
        Self {
            inner: Mutex::new(PipelineState {
                sink,
                packet_size,
                buffer: Vec::new(),
                encoder,
                pcm: Vec::new(),
            }),
        }
    }

    /// Takes PCM from the source; every full packet goes to the sink, encoded. The sink only queues
    /// it for the session loop and doesn't block.
    fn push(&self, data: &[u8]) {
        let mut guard = self.inner.locked();
        let state = &mut *guard;
        state.buffer.extend_from_slice(data);
        while let Some(packet) = next_packet(&state.buffer, state.packet_size) {
            let size = packet.len();
            let packet = match state.encoder.as_mut() {
                None => packet.to_vec(),
                Some(encoder) => {
                    state.pcm.clear();
                    state.pcm.extend(
                        packet
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|sample| i16::from_le_bytes(*sample)),
                    );
                    let mut encoded = Vec::with_capacity(size);
                    encoder.encode(&state.pcm, &mut encoded);
                    encoded
                }
            };
            state.buffer.drain(..size);
            // A packet shorter than one block leaves nothing to send until the next one.
            if !packet.is_empty() {
                (state.sink)(packet);
            }
        }
    }
}

/// The first `size` bytes of `buffer`, the next packet, if it holds that many.
fn next_packet(buffer: &[u8], size: usize) -> Option<&[u8]> {
    buffer.get(..size).filter(|_| size > 0)
}

/// How long a packet of `packet_size` bytes of 16-bit PCM lasts.
fn packet_interval(packet_size: usize, rate: u32, channels: u16) -> Duration {
    let frame_bytes = usize::from(channels.max(1)) * 2;
    let frames = (packet_size / frame_bytes).max(1) as u64;
    Duration::from_micros(frames * 1_000_000 / u64::from(rate.max(1))).max(Duration::from_millis(1))
}

// ---- formats ---------------------------------------------------------------------------------

/// Whether `format` is 16-bit PCM, plain or as the PCM sub-format of `WAVE_FORMAT_EXTENSIBLE`.
fn is_pcm16(format: &AudioFormat) -> bool {
    if format.bits_per_sample != 16 {
        return false;
    }
    match format.format {
        WaveFormat::PCM => true,
        WaveFormat::EXTENSIBLE => {
            // After the 22-byte header: valid bits (2), channel mask (4), then the sub-format GUID.
            format
                .data
                .as_deref()
                .and_then(|data| data.get(6..22))
                .is_some_and(|guid| guid == SUBTYPE_PCM)
        }
        _ => false,
    }
}

fn same_rate_and_channels(a: &AudioFormat, b: &AudioFormat) -> bool {
    a.n_channels == b.n_channels && a.n_samples_per_sec == b.n_samples_per_sec
}

/// The encoder from captured 16-bit PCM to `encode_format`; `None` when the PCM goes out as it is.
fn encoder_for(
    capture_format: &AudioFormat,
    encode_format: &AudioFormat,
) -> Result<Option<AudioEncoder>, &'static str> {
    if !is_pcm16(capture_format) {
        return Err("the capture format is not 16-bit PCM");
    }
    if !same_rate_and_channels(capture_format, encode_format) {
        return Err("the encoding has another sample rate or channel count than the capture");
    }
    if is_pcm16(encode_format) {
        return Ok(None);
    }
    AudioEncoder::new(encode_format)
        .map(Some)
        .map_err(|_| "no encoder for the encoding")
}

fn offered_formats() -> Vec<AudioFormat> {
    OFFERED_RATES
        .iter()
        .map(|&(channels, rate)| pcm_format(channels, rate, 16))
        .collect()
}

/// The formats to offer for the ones the server listed: every PCM format, and compressed ones this
/// client can encode, which come first so a server that takes the first usable format saves uplink
/// bandwidth.
///
/// The encoder needs the capture format's rate and channel count to equal the encoding's
/// (`encoder_for`), and Windows derives the capture format from the format it chooses. A compressed
/// format is therefore offered only when the server also lists PCM at its rate and channel count:
/// that PCM is a capture format this client can open, so the chosen encoding stays encodable.
fn choose_formats(server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
    let pcm: Vec<&AudioFormat> = server_formats.iter().filter(|f| is_pcm16(f)).collect();
    let mut chosen: Vec<AudioFormat> = server_formats
        .iter()
        .filter(|format| {
            is_pcm16(format)
                || (AudioEncoder::supports(format)
                    && pcm
                        .iter()
                        .any(|sibling| same_rate_and_channels(sibling, format)))
        })
        .cloned()
        .collect();
    chosen.sort_by_key(is_pcm16);
    chosen
}

// ---- the channel -----------------------------------------------------------------------------

/// Registers `AUDIO_INPUT`; creates a fresh client each time the server opens the channel.
pub(in crate::session) struct AudioInputListener {
    microphone: Microphone,
    uplink: Uplink,
}

impl DvcChannelListener for AudioInputListener {
    fn channel_name(&self) -> &str {
        ironrdp_rdpeai::CHANNEL_NAME
    }

    fn create(&mut self, _channel_id: u32) -> Option<Box<dyn DvcClientProcessor>> {
        Some(Box::new(
            RdpeaiClient::new(
                Box::new(Handler {
                    microphone: self.microphone.clone(),
                    formats: offered_formats(),
                    open: None,
                }),
                self.uplink.audio(),
            )
            .with_ordered_replies(),
        ))
    }

    fn is_available(&self) -> bool {
        true
    }
}

/// One channel's capture handler; the state lives in [`Microphone`].
struct Handler {
    microphone: Microphone,
    formats: Vec<AudioFormat>,
    /// The id of the capture this handler opened.
    open: Option<u64>,
}

impl RdpeaiCaptureHandler for Handler {
    fn supported_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        choose_formats(server_formats)
    }

    fn open(
        &mut self,
        capture_format: &AudioFormat,
        encode_format: &AudioFormat,
        packet_size: usize,
        sink: AudioPacketSink,
    ) -> i32 {
        self.close();
        match self.microphone.open(
            capture_format,
            encode_format,
            packet_size,
            audio_packets(sink),
        ) {
            Ok(id) => {
                self.open = Some(id);
                OpenReplyPdu::S_OK
            }
            Err(reason) => {
                tracing::warn!(
                    ?capture_format,
                    ?encode_format,
                    reason,
                    "refusing to open the microphone"
                );
                OpenReplyPdu::E_FAIL
            }
        }
    }

    fn set_format(&mut self, encode_format: &AudioFormat, _packet_size: usize) -> bool {
        self.microphone
            .change_format(encode_format, &mut || Ok(()))
            .unwrap_or(false)
    }

    fn set_format_ordered(
        &mut self,
        encode_format: &AudioFormat,
        _packet_size: usize,
        confirm: &mut dyn FnMut() -> PduResult<()>,
    ) -> PduResult<bool> {
        self.microphone.change_format(encode_format, confirm)
    }

    fn close(&mut self) {
        if let Some(id) = self.open.take() {
            self.microphone.close(id);
        }
    }
}

impl Drop for Handler {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp::rdpsnd::codec::{alaw_format, mulaw_format};

    #[test]
    fn a_packet_is_cut_only_from_a_full_buffer() {
        assert_eq!(next_packet(&[1, 2, 3], 2), Some(&[1, 2][..]));
        assert_eq!(next_packet(&[1], 2), None);
        assert_eq!(next_packet(&[1], 0), None);
    }

    #[test]
    fn pipeline_delivers_whole_packets_only() {
        let delivered = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let seen = Arc::clone(&delivered);
        let pipeline = Pipeline::new(
            Box::new(move |packet| seen.lock().unwrap().push(packet)),
            4,
            None,
        );
        pipeline.push(&[1, 2, 3]);
        assert!(delivered.lock().unwrap().is_empty());
        pipeline.push(&[4, 5, 6, 7, 8, 9]);
        assert_eq!(
            *delivered.lock().unwrap(),
            [vec![1, 2, 3, 4], vec![5, 6, 7, 8]]
        );
    }

    #[test]
    fn pipeline_encodes_to_the_negotiated_format() {
        let delivered = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let seen = Arc::clone(&delivered);
        let capture = pcm_format(1, 8000, 16);
        let encoder = encoder_for(&capture, &alaw_format(1, 8000)).unwrap();
        assert!(encoder.is_some());
        // 160 frames of 16-bit mono: 320 bytes of PCM become 160 bytes of A-law.
        let pipeline = Pipeline::new(
            Box::new(move |packet| seen.lock().unwrap().push(packet)),
            320,
            encoder,
        );
        pipeline.push(&[0u8; 320]);
        let delivered = delivered.lock().unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].len(), 160);
    }

    #[test]
    fn silence_pacing_follows_the_packet_duration() {
        // 20 ms of 48 kHz mono: 960 frames of 2 bytes.
        assert_eq!(packet_interval(1920, 48_000, 1), Duration::from_millis(20));
        // The same bytes as stereo are half the time.
        assert_eq!(packet_interval(1920, 48_000, 2), Duration::from_millis(10));
        assert_eq!(packet_interval(320, 8_000, 1), Duration::from_millis(20));
        assert!(packet_interval(0, 0, 0) >= Duration::from_millis(1));
    }

    #[test]
    fn recognizes_pcm_formats() {
        assert!(is_pcm16(&pcm_format(1, 48_000, 16)));
        assert!(!is_pcm16(&pcm_format(1, 48_000, 8)));
        assert!(!is_pcm16(&alaw_format(1, 8000)));
        let mut extensible = pcm_format(2, 48_000, 16);
        extensible.format = WaveFormat::EXTENSIBLE;
        let mut data = vec![0u8; 22];
        data[6..22].copy_from_slice(&SUBTYPE_PCM);
        extensible.data = Some(data);
        assert!(is_pcm16(&extensible));
        extensible.data = Some(vec![0u8; 22]);
        assert!(!is_pcm16(&extensible));
        extensible.data = None;
        assert!(!is_pcm16(&extensible));
    }

    #[test]
    fn an_encoding_needs_the_capture_rate_and_channels() {
        let capture = pcm_format(1, 16_000, 16);
        assert!(
            encoder_for(&capture, &pcm_format(1, 16_000, 16))
                .unwrap()
                .is_none()
        );
        assert!(encoder_for(&capture, &pcm_format(2, 16_000, 16)).is_err());
        assert!(encoder_for(&capture, &mulaw_format(1, 8000)).is_err());
        assert!(encoder_for(&pcm_format(1, 16_000, 8), &capture).is_err());
    }

    #[test]
    fn compressed_formats_are_offered_before_pcm() {
        let server = [
            pcm_format(1, 44_100, 16),
            alaw_format(1, 8000),
            pcm_format(1, 8000, 16),
            mulaw_format(1, 8000),
        ];
        let chosen = choose_formats(&server);
        assert_eq!(
            chosen,
            [
                alaw_format(1, 8000),
                mulaw_format(1, 8000),
                pcm_format(1, 44_100, 16),
                pcm_format(1, 8000, 16),
            ]
        );
    }

    #[test]
    fn compressed_formats_need_pcm_at_their_rate_and_channels() {
        // PCM only at 44.1 kHz stereo: A-law at 8 kHz mono could not be encoded from it.
        let server = [
            pcm_format(2, 44_100, 16),
            alaw_format(1, 8000),
            mulaw_format(2, 44_100),
        ];
        let chosen = choose_formats(&server);
        assert!(!chosen.contains(&alaw_format(1, 8000)));
        assert_eq!(chosen[0].format, mulaw_format(2, 44_100).format);
        assert_eq!(chosen.last(), Some(&pcm_format(2, 44_100, 16)));
        // Every offered format can be encoded from PCM of its own rate and channels.
        for format in &chosen {
            let capture = pcm_format(format.n_channels, format.n_samples_per_sec, 16);
            assert!(encoder_for(&capture, format).is_ok(), "{format:?}");
        }
    }

    #[test]
    fn a_failed_open_holds_only_for_the_same_device_and_devices_present() {
        let failed = OpenFailed {
            id: "mic.a".into(),
            message: "busy".into(),
            present: vec!["mic.a".into(), "mic.b".into()],
            reopen_at: None,
        };
        let present = ["mic.a".to_owned(), "mic.b".to_owned()];
        let now = Instant::now();
        assert!(failed.holds(Some("mic.a"), &present, now));
        assert!(
            !failed.holds(Some("mic.b"), &present, now),
            "another device"
        );
        assert!(!failed.holds(None, &present, now), "turned off or gone");
        assert!(
            !failed.holds(Some("mic.a"), &present[..1], now),
            "a device was unplugged"
        );
        let stopped = OpenFailed {
            reopen_at: Some(now + Duration::from_secs(2)),
            ..failed
        };
        assert!(stopped.holds(Some("mic.a"), &present, now));
        assert!(
            !stopped.holds(Some("mic.a"), &present, now + Duration::from_secs(2)),
            "time to open it again"
        );
    }

    #[test]
    fn offers_mono_first() {
        let formats = offered_formats();
        assert_eq!(formats.len(), OFFERED_RATES.len());
        assert_eq!(formats[0], pcm_format(1, 48_000, 16));
        assert!(formats.iter().all(is_pcm16));
    }
}
