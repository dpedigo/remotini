//! H.264 decoding for the graphics pipeline with the system's OpenH264 library.
//!
//! IronRDP's own OpenH264 decoder only loads Cisco's release binaries, which it checks against
//! their published hashes. Distributions build their own OpenH264 (Fedora's `openh264` package is
//! built by Fedora and distributed by Cisco), which those hashes do not match, so this loads the
//! installed library by name instead. No OpenH264 installed means no H.264: the graphics pipeline
//! then advertises only its other codecs.
//!
//! The decoder hands the pipeline YUV 4:2:0 planes, which it converts with the color transform the
//! protocol specifies and recombines for AVC444 (H.264 4:4:4), so both modes work.

use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{avc_to_annex_b_into, is_avc_format};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::formats::YUVSource as _;

/// Library names tried in order: `.so.8` is OpenH264 2.6 and 2.7, `.so.7` is 2.3.1 to 2.5.1
/// (Flathub's extension carries 2.5.1). Not the unversioned development link, which may point at
/// any version.
const LIBRARIES: &[&str] = &["libopenh264.so.8", "libopenh264.so.7"];

/// OpenH264 versions (major, minor, revision) that are accepted.
///
/// - ABI: `openh264-sys2` is generated from 2.7. Back to 2.1 the decoder's side of the public
///   headers is unchanged (2.3 and 2.6 only added encoder fields); 2.0 and older have a smaller
///   `SBufferInfo` and no thread-count option, and calling them through these bindings is
///   undefined behaviour.
/// - Security: versions up to 2.5.0 have a heap overflow in the decoder (CVE-2025-27091), fixed in
///   2.5.1 and 2.6.0. The stream comes from the server, so those are refused even though their ABI
///   fits.
///
/// Check the headers again when the `openh264` crate moves to a newer OpenH264.
const VERSIONS: std::ops::RangeInclusive<(u32, u32, u32)> = (2, 5, 1)..=(2, 7, u32::MAX);

pub(in crate::session) struct SystemOpenH264 {
    decoder: Decoder,
    /// The library that loaded, to create a fresh decoder on reset.
    library: &'static str,
    /// Its version, as the library reports it.
    version: String,
    /// Scratch space for converting AVC-format NAL units to Annex B, which OpenH264 reads.
    annex_b: Vec<u8>,
}

impl SystemOpenH264 {
    /// Loads the first installed OpenH264 library; the error lists what was tried.
    pub(in crate::session) fn load() -> Result<Self, String> {
        let mut failures = Vec::new();
        for &library in LIBRARIES {
            match Self::load_from(library) {
                Ok(decoder) => return Ok(decoder),
                Err(error) => failures.push(format!("{library}: {error}")),
            }
        }
        Err(failures.join("; "))
    }

    /// A decoder from `library`, one of [`LIBRARIES`] (as [`Self::library`] returned it).
    pub(in crate::session) fn load_from(library: &'static str) -> Result<Self, String> {
        let (decoder, version) = new_decoder(library)?;
        Ok(Self {
            decoder,
            library,
            version,
            annex_b: Vec::new(),
        })
    }

    pub(in crate::session) fn library(&self) -> &'static str {
        self.library
    }

    pub(in crate::session) fn version(&self) -> &str {
        &self.version
    }
}

/// Debug builds only: with `REMOTINI_TEST_H264_FAILURE` set, every H.264 picture fails to decode,
/// to test the fallback to classic graphics (`session/graphics/fallback.rs`).
#[cfg(debug_assertions)]
fn failure_injected() -> bool {
    static INJECTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *INJECTED.get_or_init(|| {
        let injected = std::env::var_os("REMOTINI_TEST_H264_FAILURE").is_some();
        if injected {
            tracing::warn!(
                "REMOTINI_TEST_H264_FAILURE is set: every H.264 picture fails to decode"
            );
        }
        injected
    })
}

/// A decoder from `library`, and the library's version.
fn new_decoder(library: &str) -> Result<(Decoder, String), String> {
    // SAFETY: loading runs no OpenH264 code beyond the library's initializers. `library` is one
    // of `LIBRARIES`, found on the system search path.
    let api =
        unsafe { OpenH264API::from_blob_path_unchecked(library) }.map_err(|e| e.to_string())?;
    // SAFETY: `WelsGetCodecVersion` takes no arguments and returns a plain struct of four
    // integers, unchanged in every OpenH264 2.x.
    let version = unsafe { openh264_sys2::API::WelsGetCodecVersion(&api) };
    let number = (version.uMajor, version.uMinor, version.uRevision);
    let version = format!("{}.{}.{}", number.0, number.1, number.2);
    if !VERSIONS.contains(&number) {
        return Err(format!("OpenH264 {version} is not a supported version"));
    }
    // The decoder calls below are sound: the version is one whose decoder ABI the bindings match.
    let decoder = Decoder::with_api_config(api, DecoderConfig::new()).map_err(|e| e.to_string())?;
    Ok((decoder, version))
}

impl H264Decoder for SystemOpenH264 {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        // The pipeline uses `decode_yuv420_into`; this serves any caller that wants RGBA directly.
        Ok(self.decode_yuv420(data)?.to_rgba())
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let mut picture = Yuv420Frame::default();
        self.decode_yuv420_into(data, &mut picture)?;
        Ok(picture)
    }

    fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
        #[cfg(debug_assertions)]
        if failure_injected() {
            return Err(DecoderError::msg("injected H.264 decoder failure"));
        }
        let input = if is_avc_format(data) {
            avc_to_annex_b_into(data, &mut self.annex_b);
            &self.annex_b
        } else {
            data
        };
        let picture = self
            .decoder
            .decode(input)
            .map_err(|e| DecoderError::new("OpenH264 decode failed", e))?
            .ok_or_else(|| DecoderError::msg("OpenH264 returned no picture"))?;
        let (width, height) = picture.dimensions();
        let (y_stride, u_stride, v_stride) = picture.strides();
        let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
            return Err(DecoderError::msg(
                "OpenH264 picture larger than 65535 pixels",
            ));
        };
        if u_stride != v_stride {
            return Err(DecoderError::msg(
                "OpenH264 chroma planes have different strides",
            ));
        }
        // The pipeline passes the same picture every time: a same-sized picture allocates nothing.
        out.refill(
            width,
            height,
            picture.y(),
            y_stride,
            picture.u(),
            picture.v(),
            u_stride,
        )
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        match new_decoder(self.library) {
            Ok((decoder, _)) => self.decoder = decoder,
            Err(error) => {
                tracing::warn!(%error, "could not restart the H.264 decoder; keeping the old one");
            }
        }
    }
}
