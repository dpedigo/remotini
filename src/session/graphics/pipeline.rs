//! The graphics pipeline (EGFX) client a connection registers: H.264 through the system
//! OpenH264, the bitmap cache kept across connections, and the counters behind the `graphics
//! traffic` line.

use std::sync::Arc;

use ironrdp_egfx::client::{BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_egfx::decode::H264Decoder;
use ironrdp_egfx::pdu::{
    CacheImportReplyPdu, CacheToSurfacePdu, CapabilitySet, Codec1Type, SolidFillPdu,
    SurfaceToSurfacePdu, WireToSurface2Pdu,
};

use super::h264::SystemOpenH264;
use super::stats::PipelineCounters;
use super::tile_cache;
use crate::session::ConnectParams;

/// The graphics pipeline (EGFX) channel. IronRDP's client keeps the surfaces and caches and
/// composites each finished frame into the session's image; `ActiveStage` drains it after every PDU.
/// H.264 is advertised only if OpenH264 loads. The bitmap cache is kept for the next connection to
/// the same account ([`tile_cache`]).
pub(in crate::session) fn client(
    params: &ConnectParams,
    counters: Arc<PipelineCounters>,
) -> GraphicsPipelineClient {
    let handler = Box::new(Counting(counters));
    let client = match SystemOpenH264::load() {
        Ok(decoder) => {
            tracing::info!(
                library = decoder.library(),
                version = decoder.version(),
                "H.264 decoding with the system OpenH264"
            );
            let library = decoder.library();
            GraphicsPipelineClient::new(handler, Some(Box::new(decoder)))
                // A fresh decoder for each new H.264 stream, from the library found above.
                .with_h264_decoder_factory(Box::new(move || {
                    SystemOpenH264::load_from(library)
                        .inspect_err(
                            |tried| tracing::warn!(%tried, "could not start an H.264 decoder"),
                        )
                        .ok()
                        .map(|d| Box::new(d) as Box<dyn H264Decoder>)
                }))
        }
        Err(tried) => {
            tracing::warn!(%tried, "no usable OpenH264 library; H.264 graphics are off (install the openh264 package)");
            GraphicsPipelineClient::new(handler, None)
        }
    };
    let key = tile_cache::StoreKey::new(
        &params.host,
        params.port,
        params.domain.as_deref(),
        &params.username,
    );
    client.with_persistent_cache(Box::new(tile_cache::TileStore::new(key)))
}

/// Counts what the graphics pipeline applies, for the `graphics traffic` log line. The pixels
/// themselves go through IronRDP's compositor, not this handler.
struct Counting(Arc<PipelineCounters>);

impl GraphicsPipelineHandler for Counting {
    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        tracing::info!(?caps, "graphics pipeline active");
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        let c = &self.0;
        PipelineCounters::add(match update.codec_id {
            Codec1Type::Avc420 => &c.avc420,
            Codec1Type::Avc444 | Codec1Type::Avc444v2 => &c.avc444,
            Codec1Type::ClearCodec => &c.clear,
            Codec1Type::Planar => &c.planar,
            Codec1Type::RemoteFx => &c.remotefx,
            Codec1Type::Uncompressed => &c.uncompressed,
            Codec1Type::Alpha => &c.alpha,
        });
    }

    fn on_wire_to_surface2(&mut self, _pdu: &WireToSurface2Pdu) {
        PipelineCounters::add(&self.0.progressive);
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        PipelineCounters::add(&self.0.frames);
    }

    fn on_solid_fill(&mut self, _pdu: &SolidFillPdu) {
        PipelineCounters::add(&self.0.solid_fill);
    }

    fn on_surface_to_surface(&mut self, _pdu: &SurfaceToSurfacePdu) {
        PipelineCounters::add(&self.0.surface_copy);
    }

    fn on_cache_to_surface(&mut self, _pdu: &CacheToSurfacePdu) {
        PipelineCounters::add(&self.0.cache_to_surface);
    }

    fn on_cache_import_reply(&mut self, pdu: &CacheImportReplyPdu) {
        let accepted = pdu.cache_slots.iter().filter(|&&slot| slot != 0).count();
        tracing::info!(
            tiles = accepted,
            "the server accepted graphics cache tiles from the previous connection"
        );
    }
}
