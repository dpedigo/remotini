//! The frame path: decoded pixels into frame buffers the UI shows, the graphics pipeline client
//! with its H.264 decoding and tiles kept across reconnects, recovering from pipeline failures,
//! and the graphics counters.

pub(super) mod fallback;
pub(super) mod frame_memory;
pub(super) mod framebuffer;
mod h264;
pub(super) mod pipeline;
pub(super) mod stats;
mod tile_cache;
mod tile_threads;
