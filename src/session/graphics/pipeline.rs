//! The graphics pipeline (EGFX) client a connection registers: H.264 through the system
//! OpenH264, the bitmap cache kept across connections, Progressive tiles decoded on several
//! threads, and the counters behind the `graphics traffic` line.

use std::sync::Arc;

use ironrdp_egfx::client::{
    BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler, Surface,
};
use ironrdp_egfx::decode::H264Decoder;
use ironrdp_egfx::pdu::{
    CacheImportReplyPdu, CacheToSurfacePdu, CapabilitiesV8Flags, CapabilitiesV10Flags,
    CapabilitiesV81Flags, CapabilitiesV103Flags, CapabilitiesV104Flags, CapabilitiesV107Flags,
    CapabilitySet, Codec1Type, EvictCacheEntryPdu, SolidFillPdu, SurfaceToCachePdu,
    SurfaceToSurfacePdu, WireToSurface2Pdu,
};

use super::h264::SystemOpenH264;
use super::stats::PipelineCounters;
use super::tile_cache;
use super::tile_threads::TileThreads;
use crate::session::ConnectParams;

/// The graphics pipeline (EGFX) channel. IronRDP's client keeps the surfaces and caches and
/// composites each finished frame into the session's image; `ActiveStage` drains it after every PDU.
/// H.264 is advertised only if OpenH264 loads. The bitmap cache is kept for the next connection to
/// the same account ([`tile_cache`]).
pub(in crate::session) fn client(
    params: &ConnectParams,
    counters: Arc<PipelineCounters>,
) -> GraphicsPipelineClient {
    let handler = Box::new(Counting::new(counters));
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
    let client = client.with_persistent_cache(Box::new(tile_cache::TileStore::new(key)));
    match TileThreads::new() {
        Some(threads) => client.with_progressive_tile_executor(Box::new(threads)),
        None => client,
    }
}

/// Counts what the graphics pipeline applies, for the `graphics traffic` log line. The pixels
/// themselves go through IronRDP's compositor, not this handler.
struct Counting {
    counters: Arc<PipelineCounters>,
    /// Between `on_wire_to_surface2` and the next other callback: IronRDP reports that PDU's
    /// decoded tiles as `Uncompressed` updates and has no end-of-PDU callback. Assumes no real
    /// uncompressed bitmap directly follows a Progressive PDU (never in Windows 11 traffic: End
    /// Frame, another Progressive PDU or Surface to Cache comes next).
    in_progressive: bool,
}

impl Counting {
    fn new(counters: Arc<PipelineCounters>) -> Self {
        Self {
            counters,
            in_progressive: false,
        }
    }

    fn end_progressive(&mut self) {
        self.in_progressive = false;
    }
}

impl GraphicsPipelineHandler for Counting {
    /// Advertises the full bitmap cache (no `SMALL_CACHE`): Windows refills a 16 MB cache constantly.
    fn capabilities(&self) -> Vec<CapabilitySet> {
        vec![
            CapabilitySet::V10_7 {
                flags: CapabilitiesV107Flags::empty(),
            },
            CapabilitySet::V10_6 {
                flags: CapabilitiesV104Flags::empty(),
            },
            CapabilitySet::V10_5 {
                flags: CapabilitiesV104Flags::empty(),
            },
            CapabilitySet::V10_4 {
                flags: CapabilitiesV104Flags::empty(),
            },
            CapabilitySet::V10_3 {
                flags: CapabilitiesV103Flags::empty(),
            },
            CapabilitySet::V10_2 {
                flags: CapabilitiesV10Flags::empty(),
            },
            CapabilitySet::V10_1,
            CapabilitySet::V10 {
                flags: CapabilitiesV10Flags::empty(),
            },
            CapabilitySet::V8_1 {
                flags: CapabilitiesV81Flags::AVC420_ENABLED,
            },
            CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::empty(),
            },
        ]
    }

    fn on_capabilities_confirmed(&mut self, caps: &CapabilitySet) {
        self.end_progressive();
        tracing::info!(?caps, "graphics pipeline active");
    }

    fn on_reset_graphics(&mut self, _width: u32, _height: u32) {
        self.end_progressive();
    }

    fn on_reset_graphics_rejected(&mut self, _width: u32, _height: u32) {
        self.end_progressive();
    }

    fn on_surface_created(&mut self, _surface: &Surface) {
        self.end_progressive();
    }

    fn on_surface_deleted(&mut self, _surface_id: u16) {
        self.end_progressive();
    }

    fn on_close(&mut self) {
        self.end_progressive();
    }

    fn on_bitmap_updated(&mut self, update: &BitmapUpdate) {
        if update.codec_id != Codec1Type::Uncompressed {
            self.end_progressive();
        }
        let c = &self.counters;
        PipelineCounters::add(match update.codec_id {
            Codec1Type::Uncompressed if self.in_progressive => &c.progressive_tiles,
            Codec1Type::Uncompressed => &c.uncompressed,
            Codec1Type::Avc420 => &c.avc420,
            Codec1Type::Avc444 | Codec1Type::Avc444v2 => &c.avc444,
            Codec1Type::ClearCodec => &c.clear,
            Codec1Type::Planar => &c.planar,
            Codec1Type::RemoteFx => &c.remotefx,
            Codec1Type::Alpha => &c.alpha,
        });
    }

    fn on_wire_to_surface2(&mut self, _pdu: &WireToSurface2Pdu) {
        PipelineCounters::add(&self.counters.progressive);
        self.in_progressive = true;
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        self.end_progressive();
        PipelineCounters::add(&self.counters.frames);
    }

    fn on_solid_fill(&mut self, _pdu: &SolidFillPdu) {
        self.end_progressive();
        PipelineCounters::add(&self.counters.solid_fill);
    }

    fn on_surface_to_surface(&mut self, _pdu: &SurfaceToSurfacePdu) {
        self.end_progressive();
        PipelineCounters::add(&self.counters.surface_copy);
    }

    fn on_surface_to_cache(&mut self, _pdu: &SurfaceToCachePdu) {
        self.end_progressive();
    }

    fn on_cache_to_surface(&mut self, _pdu: &CacheToSurfacePdu) {
        self.end_progressive();
        PipelineCounters::add(&self.counters.cache_to_surface);
    }

    fn on_evict_cache_entry(&mut self, _pdu: &EvictCacheEntryPdu) {
        self.end_progressive();
    }

    fn on_cache_import_reply(&mut self, pdu: &CacheImportReplyPdu) {
        self.end_progressive();
        let accepted = pdu.cache_slots.iter().filter(|&&slot| slot != 0).count();
        tracing::info!(
            tiles = accepted,
            "the server accepted graphics cache tiles from the previous connection"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use ironrdp::core::encode_vec;
    use ironrdp::dvc::DvcProcessor as _;
    use ironrdp::graphics::progressive::{COEFFICIENTS_PER_COMPONENT, encode_first_pass};
    use ironrdp::graphics::zgfx::wrap_uncompressed;
    use ironrdp::pdu::codecs::rfx::RfxRectangle;
    use ironrdp::pdu::codecs::rfx::progressive::{
        ComponentCodecQuant, ProgressiveBlock, ProgressiveContextPdu, ProgressiveFrameBeginPdu,
        ProgressiveFrameEndPdu, ProgressiveRegion, ProgressiveSyncPdu, ProgressiveTile, TileSimple,
        encode_progressive_stream,
    };
    use ironrdp::pdu::geometry::ExclusiveRectangle;
    use ironrdp_egfx::client::GraphicsPipelineClient;
    use ironrdp_egfx::pdu::{
        CapabilitiesConfirmPdu, CapabilitiesV8Flags, CapabilitySet, Codec1Type, Codec2Type,
        CreateSurfacePdu, EndFramePdu, GfxPdu, PixelFormat, StartFramePdu, Timestamp,
        WireToSurface1Pdu,
    };

    use super::*;

    struct DefaultCapabilities;

    impl GraphicsPipelineHandler for DefaultCapabilities {}

    #[test]
    fn capabilities_use_the_full_cache() {
        let counters = Arc::new(PipelineCounters::default());
        let handler = Counting::new(counters);
        let caps = handler.capabilities();
        let default_versions: Vec<_> = DefaultCapabilities
            .capabilities()
            .iter()
            .map(CapabilitySet::version)
            .collect();
        let versions: Vec<_> = caps.iter().map(CapabilitySet::version).collect();
        assert_eq!(versions, default_versions);
        for cap in &caps {
            let (small_cache, thin_client) = match cap {
                CapabilitySet::V8 { flags } => (
                    flags.contains(CapabilitiesV8Flags::SMALL_CACHE),
                    flags.contains(CapabilitiesV8Flags::THIN_CLIENT),
                ),
                CapabilitySet::V8_1 { flags } => (
                    flags.contains(CapabilitiesV81Flags::SMALL_CACHE),
                    flags.contains(CapabilitiesV81Flags::THIN_CLIENT),
                ),
                CapabilitySet::V10 { flags } | CapabilitySet::V10_2 { flags } => {
                    (flags.contains(CapabilitiesV10Flags::SMALL_CACHE), false)
                }
                CapabilitySet::V10_3 { flags } => (
                    false,
                    flags.contains(CapabilitiesV103Flags::AVC_THIN_CLIENT),
                ),
                CapabilitySet::V10_4 { flags }
                | CapabilitySet::V10_5 { flags }
                | CapabilitySet::V10_6 { flags }
                | CapabilitySet::V10_6Err { flags } => (
                    flags.contains(CapabilitiesV104Flags::SMALL_CACHE),
                    flags.contains(CapabilitiesV104Flags::AVC_THIN_CLIENT),
                ),
                CapabilitySet::V10_7 { flags } => (
                    flags.contains(CapabilitiesV107Flags::SMALL_CACHE),
                    flags.contains(CapabilitiesV107Flags::AVC_THIN_CLIENT),
                ),
                CapabilitySet::V10_1
                | CapabilitySet::V12_1 { .. }
                | CapabilitySet::V12_2 { .. } => (false, false),
            };
            assert!(!small_cache, "SMALL_CACHE in {cap:?}");
            assert!(!thin_client, "thin client flag in {cap:?}");
        }
    }

    const TIMESTAMP: Timestamp = Timestamp {
        milliseconds: 0,
        seconds: 0,
        minutes: 0,
        hours: 0,
    };

    fn send(client: &mut GraphicsPipelineClient, pdu: &GfxPdu) {
        client
            .process(0, &wrap_uncompressed(&encode_vec(pdu).unwrap()))
            .expect("client processes the PDU");
    }

    /// A valid Progressive stream with one region covering two 64x64 tiles.
    fn tile_stream() -> Vec<u8> {
        let base_quant = ComponentCodecQuant::LOSSLESS;
        let mut component = [0i16; COEFFICIENTS_PER_COMPONENT];
        let mut component_data = [0u8; 8192];
        let component_len = encode_first_pass(
            &mut component,
            &mut component_data,
            &base_quant,
            &ComponentCodecQuant::LOSSLESS,
            false,
        )
        .unwrap();
        let data = &component_data[..component_len];
        let region = ProgressiveRegion {
            tile_size: 0x40,
            rects: vec![RfxRectangle {
                x: 0,
                y: 0,
                width: 128,
                height: 64,
            }],
            quant_vals: vec![base_quant],
            quant_prog_vals: vec![],
            flags: 0,
            tiles: [(0, 0), (1, 0)]
                .into_iter()
                .map(|(x_idx, y_idx)| {
                    ProgressiveTile::Simple(TileSimple {
                        quant_idx_y: 0,
                        quant_idx_cb: 0,
                        quant_idx_cr: 0,
                        x_idx,
                        y_idx,
                        flags: 0,
                        y_data: data,
                        cb_data: data,
                        cr_data: data,
                        tail_data: &[],
                    })
                })
                .collect(),
        };
        encode_progressive_stream(&[
            ProgressiveBlock::Sync(ProgressiveSyncPdu),
            ProgressiveBlock::Context(ProgressiveContextPdu {
                context_id: 0,
                tile_size: 0x0040,
                flags: 0,
            }),
            ProgressiveBlock::FrameBegin(ProgressiveFrameBeginPdu {
                frame_index: 0,
                region_count: 1,
            }),
            ProgressiveBlock::Region(region),
            ProgressiveBlock::FrameEnd(ProgressiveFrameEndPdu),
        ])
        .unwrap()
    }

    #[test]
    fn progressive_tiles_are_not_counted_as_uncompressed_bitmaps() {
        let counters = Arc::new(PipelineCounters::default());
        let mut client =
            GraphicsPipelineClient::new(Box::new(Counting::new(Arc::clone(&counters))), None);
        send(
            &mut client,
            &GfxPdu::CapabilitiesConfirm(CapabilitiesConfirmPdu::from_typed(&CapabilitySet::V8 {
                flags: CapabilitiesV8Flags::THIN_CLIENT,
            })),
        );
        send(
            &mut client,
            &GfxPdu::CreateSurface(CreateSurfacePdu {
                surface_id: 1,
                width: 128,
                height: 64,
                pixel_format: PixelFormat::XRgb,
            }),
        );
        send(
            &mut client,
            &GfxPdu::StartFrame(StartFramePdu {
                timestamp: TIMESTAMP,
                frame_id: 1,
            }),
        );
        send(
            &mut client,
            &GfxPdu::WireToSurface2(WireToSurface2Pdu {
                surface_id: 1,
                codec_id: Codec2Type::RemoteFxProgressive,
                codec_context_id: 7,
                pixel_format: PixelFormat::XRgb,
                bitmap_data: tile_stream(),
            }),
        );
        send(&mut client, &GfxPdu::EndFrame(EndFramePdu { frame_id: 1 }));
        send(
            &mut client,
            &GfxPdu::StartFrame(StartFramePdu {
                timestamp: TIMESTAMP,
                frame_id: 2,
            }),
        );
        send(
            &mut client,
            &GfxPdu::WireToSurface1(WireToSurface1Pdu {
                surface_id: 1,
                codec_id: Codec1Type::Uncompressed,
                pixel_format: PixelFormat::XRgb,
                destination_rectangle: ExclusiveRectangle {
                    left: 0,
                    top: 60,
                    right: 128,
                    bottom: 64,
                },
                bitmap_data: vec![0; 128 * 4 * 4],
            }),
        );
        send(&mut client, &GfxPdu::EndFrame(EndFramePdu { frame_id: 2 }));

        assert_eq!(counters.progressive.load(Ordering::Relaxed), 1);
        assert_eq!(counters.progressive_tiles.load(Ordering::Relaxed), 2);
        assert_eq!(counters.uncompressed.load(Ordering::Relaxed), 1);
    }
}
