//! Audio playback (RDPSND): the static channel and the `AUDIO_PLAYBACK(_LOSSY)_DVC` dynamic channels
//! share one cpal playback backend.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use crate::sync::LockExt;
use std::time::{Duration, Instant};

use ironrdp::dvc::DrdynvcClient;
use ironrdp::rdpsnd::client::{
    Clock, DVC_CHANNEL_NAME, LOSSY_DVC_CHANNEL_NAME, Rdpsnd, RdpsndClientHandler, RdpsndDvcState,
};
use ironrdp::rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, QualityMode, VolumePdu};
use ironrdp_rdpsnd_native::cpal::{PlaybackConfig, RdpsndBackend};

const QUALITY: QualityMode = QualityMode::High;

/// Average audio kept buffered ahead of the device. Windows sends MS-ADPCM in chunks of about
/// 185 ms, so the buffer swings between its low point and one chunk above it, averaging the low
/// point plus 92 ms. 150 ms leaves about 57 ms for jitter before each chunk; IronRDP's 100 ms
/// default runs dry. Every millisecond here is also audio lag behind the video.
const PLAYBACK_LATENCY: Duration = Duration::from_millis(150);

/// Monotonic clock for Wave Confirm timing.
fn clock() -> Clock {
    let origin = Instant::now();
    Box::new(move || origin.elapsed())
}

/// The playback backend, shared by the static and dynamic audio channels.
///
/// Creating it opens no audio device: that happens when the first sound arrives, and a failure there is
/// logged by the backend without affecting the session.
#[derive(Debug, Clone)]
pub(super) struct SharedPlayback {
    backend: Arc<Mutex<RdpsndBackend>>,
    /// Snapshot of the backend's fallback format list, which never changes.
    formats: Arc<[AudioFormat]>,
    /// Signal-level diagnostics, logged at debug level about once a second.
    levels: Arc<Mutex<LevelMeter>>,
}

/// Measures the decoded level of incoming audio, to tell "the server sends silence" apart from
/// "playback loses the sound".
#[derive(Debug, Default)]
struct LevelMeter {
    decoder: Option<(AudioFormat, ironrdp::rdpsnd::codec::AudioDecoder)>,
    samples: Vec<i16>,
    peak: i32,
    sum_squares: f64,
    count: u64,
    waves: u32,
    since: Option<Instant>,
}

impl LevelMeter {
    fn measure(&mut self, format: &AudioFormat, data: &[u8]) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        if self
            .decoder
            .as_ref()
            .is_none_or(|(current, _)| current != format)
        {
            self.decoder = ironrdp::rdpsnd::codec::AudioDecoder::new(format)
                .ok()
                .map(|decoder| (format.clone(), decoder));
        }
        let Some((_, decoder)) = &mut self.decoder else {
            return;
        };
        self.samples.clear();
        if decoder.decode(data, &mut self.samples).is_err() {
            return;
        }
        for &sample in &self.samples {
            self.peak = self.peak.max(i32::from(sample).abs());
            self.sum_squares += f64::from(sample) * f64::from(sample);
        }
        self.count += self.samples.len() as u64;
        self.waves += 1;
        let since = *self.since.get_or_insert_with(Instant::now);
        if since.elapsed() >= Duration::from_secs(1) {
            let rms = (self.sum_squares / self.count.max(1) as f64).sqrt();
            tracing::debug!(
                waves = self.waves,
                samples = self.count,
                peak = self.peak,
                rms = format_args!("{rms:.0}"),
                "incoming audio level"
            );
            *self = Self {
                decoder: self.decoder.take(),
                ..Self::default()
            };
        }
    }
}

impl SharedPlayback {
    pub(super) fn new() -> Self {
        let backend = RdpsndBackend::with_config(PlaybackConfig {
            latency: PLAYBACK_LATENCY,
            ..PlaybackConfig::default()
        });
        let formats = backend.get_formats().into();
        Self {
            backend: Arc::new(Mutex::new(backend)),
            formats,
            levels: Arc::default(),
        }
    }

    fn with_backend<T>(&self, f: impl FnOnce(&mut RdpsndBackend) -> T) -> T {
        f(&mut self.backend.locked())
    }

    pub(super) fn static_channel(&self) -> Rdpsnd {
        Rdpsnd::new(Box::new(self.clone()))
            .with_quality_mode(QUALITY)
            .with_clock(clock())
    }

    /// Registers the audio output dynamic channels; both share one negotiation state.
    pub(super) fn attach_dynamic(&self, drdynvc: DrdynvcClient) -> DrdynvcClient {
        let state = RdpsndDvcState::new(Box::new(self.clone()))
            .with_quality_mode(QUALITY)
            .with_clock(clock());
        let lossy = state.clone();
        drdynvc
            .with_dynamic_channel_factory(DVC_CHANNEL_NAME, move || state.channel())
            .with_dynamic_channel_factory(LOSSY_DVC_CHANNEL_NAME, move || lossy.lossy_channel())
    }
}

impl RdpsndClientHandler for SharedPlayback {
    fn get_flags(&self) -> AudioFormatFlags {
        self.with_backend(|backend| backend.get_flags())
    }

    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_formats(&self, server_formats: &[AudioFormat]) -> Vec<AudioFormat> {
        self.with_backend(|backend| backend.choose_formats(server_formats))
    }

    fn wave(&mut self, format: &AudioFormat, ts: u32, data: Cow<'_, [u8]>) {
        self.levels.locked().measure(format, &data);
        self.with_backend(|backend| backend.wave(format, ts, data));
    }

    fn playback_latency(&self) -> Duration {
        self.with_backend(|backend| backend.playback_latency())
    }

    fn set_volume(&mut self, volume: VolumePdu) {
        self.with_backend(|backend| backend.set_volume(volume));
    }

    fn set_pitch(&mut self, pitch: PitchPdu) {
        self.with_backend(|backend| backend.set_pitch(pitch));
    }

    fn close(&mut self) {
        self.with_backend(RdpsndBackend::close);
    }
}
