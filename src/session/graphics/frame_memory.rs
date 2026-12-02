//! Memory for the frames handed to the UI: ordinary heap memory, or dmabufs that the GPU shows
//! without copying.
//!
//! GTK uploads a changed memory texture in full on every frame, whatever its update region. A
//! dmabuf texture is imported instead: the GPU reads the pixels where they are, so a frame costs
//! only the damaged rectangles the CPU writes into it. Two allocators make such buffers:
//!
//! - **udmabuf**: pages of a memfd exported as a dmabuf through `/dev/udmabuf`. Ordinary memory,
//!   so any GPU can import it and CPU writes run at memory speed. systemd's default rules give the
//!   seat's user access, and Flatpak's `--device=dri` includes the device.
//! - **GBM**: a linear buffer from the render node's driver (libgbm, loaded at run time), written
//!   through an mmap of its dmabuf. Used automatically only with a single render node, which must
//!   then be the GPU that GTK draws with.
//!
//! The CPU only ever writes these buffers: reading GPU-visible memory can be very slow.
//! `REMOTINI_FRAME_BUFFERS` (`auto`, `udmabuf`, `gbm`, `memory`) overrides the choice.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::Arc;

/// `DRM_FORMAT_XBGR8888`: R, G, B, X bytes in memory, the frame's layout.
pub const XB24: u32 = u32::from_le_bytes(*b"XB24");
/// `DRM_FORMAT_MOD_LINEAR`.
pub const LINEAR: u64 = 0;

const BYTES_PER_PIXEL: usize = 4;
/// Row alignment for udmabuf frames: GPUs commonly need 256-byte pitches for linear images.
const PITCH_ALIGN: usize = 256;

/// Where frame buffers come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferKind {
    Heap,
    Udmabuf,
    Gbm,
}

impl BufferKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Heap => "memory",
            Self::Udmabuf => "udmabuf",
            Self::Gbm => "gbm",
        }
    }
}

/// The allocator for a session's frame buffers.
pub struct FrameMemory {
    kind: BufferKind,
    udmabuf: Option<OwnedFd>,
    gbm: Option<Arc<Gbm>>,
}

impl std::fmt::Debug for FrameMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameMemory")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl Default for FrameMemory {
    fn default() -> Self {
        Self::heap()
    }
}

impl FrameMemory {
    pub fn heap() -> Self {
        Self {
            kind: BufferKind::Heap,
            udmabuf: None,
            gbm: None,
        }
    }

    /// Picks the allocator: `REMOTINI_FRAME_BUFFERS` if set, else udmabuf, then GBM, then heap
    /// memory. `dmabuf_supported` says whether the UI can show linear [`XB24`] dmabufs; without it
    /// only heap memory is used.
    pub fn choose(dmabuf_supported: bool) -> Self {
        let wanted = std::env::var("REMOTINI_FRAME_BUFFERS").unwrap_or_default();
        let wanted = wanted.trim().to_ascii_lowercase();
        if wanted == "memory" {
            return Self::heap();
        }
        if !dmabuf_supported {
            if !wanted.is_empty() && wanted != "auto" {
                tracing::warn!(
                    REMOTINI_FRAME_BUFFERS = %wanted,
                    "the display cannot show linear dmabufs; frames use ordinary memory"
                );
            }
            return Self::heap();
        }
        let udmabuf = || open_udmabuf().map(Self::with_udmabuf);
        let gbm = |any: bool| Gbm::open(any).map(Self::with_gbm);
        let chosen = match wanted.as_str() {
            "udmabuf" => udmabuf(),
            "gbm" => gbm(true),
            "" | "auto" => udmabuf().or_else(|_| gbm(false)),
            other => {
                tracing::warn!(
                    REMOTINI_FRAME_BUFFERS = other,
                    "unknown value (auto, udmabuf, gbm, memory); choosing automatically"
                );
                udmabuf().or_else(|_| gbm(false))
            }
        };
        chosen.unwrap_or_else(|reason| {
            tracing::debug!(%reason, "no dmabuf allocator; frames use ordinary memory");
            Self::heap()
        })
    }

    fn with_udmabuf(device: OwnedFd) -> Self {
        Self {
            kind: BufferKind::Udmabuf,
            udmabuf: Some(device),
            gbm: None,
        }
    }

    fn with_gbm(gbm: Gbm) -> Self {
        Self {
            kind: BufferKind::Gbm,
            udmabuf: None,
            gbm: Some(Arc::new(gbm)),
        }
    }

    pub fn kind(&self) -> BufferKind {
        self.kind
    }

    /// A buffer for a `width` x `height` frame. If the allocator fails, it logs why, falls back to
    /// heap memory for this and every later buffer, and returns a heap buffer.
    pub(super) fn allocate(&mut self, width: u32, height: u32) -> Storage {
        let result = match self.kind {
            BufferKind::Heap => return Storage::heap(width, height),
            BufferKind::Udmabuf => self
                .udmabuf
                .as_ref()
                .ok_or_else(|| "no udmabuf device".to_owned())
                .and_then(|device| Storage::udmabuf(device.as_fd(), width, height)),
            BufferKind::Gbm => self
                .gbm
                .as_ref()
                .ok_or_else(|| "no GBM device".to_owned())
                .and_then(|gbm| Storage::gbm(gbm, width, height)),
        };
        result.unwrap_or_else(|reason| {
            tracing::warn!(
                buffers = self.kind.name(),
                %reason,
                "allocating a frame buffer failed; frames use ordinary memory"
            );
            *self = Self::heap();
            Storage::heap(width, height)
        })
    }
}

/// The single plane of a dmabuf frame, for building a texture.
#[derive(Debug, Clone, Copy)]
pub struct DmabufPlane<'a> {
    pub fd: BorrowedFd<'a>,
    pub fourcc: u32,
    pub modifier: u64,
    pub offset: u32,
    pub stride: u32,
}

/// One frame buffer: heap memory, or a dmabuf mapped for writing.
pub(super) struct Storage {
    inner: Inner,
    stride: usize,
    height: u32,
}

enum Inner {
    Heap(Vec<u8>),
    Mapped(Mapped),
}

/// A dmabuf mapped into this process. Write-only from the CPU's side.
struct Mapped {
    map: NonNull<u8>,
    map_len: usize,
    dmabuf: OwnedFd,
    offset: u32,
    modifier: u64,
    kind: BufferKind,
    /// Keeps the memory behind the dmabuf alive; dropped after the unmap.
    _owner: Owner,
}

/// Holds what backs the memory; only dropping it matters.
enum Owner {
    Memfd { _memfd: OwnedFd },
    Gbm { _bo: GbmBo },
}

// SAFETY: the mapping and the GBM buffer belong to this value alone and are used only through
// `&mut self` or by dropping it. libgbm and the kernel allow using and freeing a buffer from any
// thread.
unsafe impl Send for Storage {}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storage")
            .field("kind", &self.kind())
            .field("stride", &self.stride)
            .field("height", &self.height)
            .finish()
    }
}

impl Storage {
    pub(super) fn heap(width: u32, height: u32) -> Self {
        let stride = width as usize * BYTES_PER_PIXEL;
        Self {
            inner: Inner::Heap(vec![0; stride * height as usize]),
            stride,
            height,
        }
    }

    /// Heap memory with padded rows, as dmabufs have, for tests.
    #[cfg(test)]
    pub(super) fn heap_with_stride(height: u32, stride: usize) -> Self {
        Self {
            inner: Inner::Heap(vec![0; stride * height as usize]),
            stride,
            height,
        }
    }

    fn udmabuf(device: BorrowedFd<'_>, width: u32, height: u32) -> Result<Self, String> {
        let stride = (width as usize * BYTES_PER_PIXEL).next_multiple_of(PITCH_ALIGN);
        let page = page_size();
        let len = (stride * height as usize).next_multiple_of(page);
        let memfd = memfd(len)?;
        #[repr(C)]
        struct UdmabufCreate {
            memfd: u32,
            flags: u32,
            offset: u64,
            size: u64,
        }
        /// `_IOW('u', 0x42, struct udmabuf_create)`.
        const UDMABUF_CREATE: libc::c_ulong = 0x4018_7542;
        const UDMABUF_FLAGS_CLOEXEC: u32 = 1;
        let create = UdmabufCreate {
            memfd: memfd.as_raw_fd() as u32,
            flags: UDMABUF_FLAGS_CLOEXEC,
            offset: 0,
            size: len as u64,
        };
        // SAFETY: `device` is an open /dev/udmabuf and `create` is the ioctl's argument struct.
        let fd = unsafe { libc::ioctl(device.as_raw_fd(), UDMABUF_CREATE, &create) };
        if fd < 0 {
            return Err(format!(
                "UDMABUF_CREATE: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: the ioctl returned a new descriptor that nothing else owns.
        let dmabuf = unsafe { OwnedFd::from_raw_fd(fd) };
        // The CPU writes through the memfd's own mapping: plain shared memory.
        let map = map_shared(memfd.as_fd(), len)?;
        Ok(Self {
            inner: Inner::Mapped(Mapped {
                map,
                map_len: len,
                dmabuf,
                offset: 0,
                modifier: LINEAR,
                kind: BufferKind::Udmabuf,
                _owner: Owner::Memfd { _memfd: memfd },
            }),
            stride,
            height,
        })
    }

    fn gbm(gbm: &Arc<Gbm>, width: u32, height: u32) -> Result<Self, String> {
        let bo = GbmBo::linear(gbm, width, height)?;
        let (dmabuf, stride, offset) = bo.export()?;
        let map_len = offset as usize + stride as usize * height as usize;
        let map = map_shared(dmabuf.as_fd(), map_len)?;
        Ok(Self {
            inner: Inner::Mapped(Mapped {
                map,
                map_len,
                dmabuf,
                offset,
                modifier: LINEAR,
                kind: BufferKind::Gbm,
                _owner: Owner::Gbm { _bo: bo },
            }),
            stride: stride as usize,
            height,
        })
    }

    pub(super) fn kind(&self) -> BufferKind {
        match &self.inner {
            Inner::Heap(_) => BufferKind::Heap,
            Inner::Mapped(mapped) => mapped.kind,
        }
    }

    pub(super) fn stride(&self) -> usize {
        self.stride
    }

    /// The pixels of a heap buffer; empty for a dmabuf, which the CPU must not read.
    pub(super) fn heap_bytes(&self) -> &[u8] {
        match &self.inner {
            Inner::Heap(pixels) => pixels,
            Inner::Mapped(_) => &[],
        }
    }

    pub(super) fn dmabuf(&self) -> Option<DmabufPlane<'_>> {
        match &self.inner {
            Inner::Heap(_) => None,
            Inner::Mapped(mapped) => Some(DmabufPlane {
                fd: mapped.dmabuf.as_fd(),
                fourcc: XB24,
                modifier: mapped.modifier,
                offset: mapped.offset,
                stride: self.stride as u32,
            }),
        }
    }

    /// Runs `write` with the buffer's rows (`stride` bytes each, `height` rows). The caller only
    /// writes: reading a dmabuf mapping may be very slow.
    pub(super) fn write(&mut self, write: impl FnOnce(&mut [u8])) {
        let len = self.stride * self.height as usize;
        match &mut self.inner {
            Inner::Heap(pixels) => write(&mut pixels[..len]),
            Inner::Mapped(mapped) => {
                dma_buf_sync(&mapped.dmabuf, SYNC_START | SYNC_WRITE);
                // SAFETY: the mapping is `map_len` bytes and holds `offset + len` of them; no
                // other reference to it exists while `&mut self` is held.
                let rows = unsafe {
                    std::slice::from_raw_parts_mut(
                        mapped.map.as_ptr().add(mapped.offset as usize),
                        len,
                    )
                };
                write(rows);
                dma_buf_sync(&mapped.dmabuf, SYNC_END | SYNC_WRITE);
            }
        }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `map_shared` mapped; nothing borrows it any more.
        unsafe { libc::munmap(self.map.as_ptr().cast(), self.map_len) };
    }
}

const SYNC_WRITE: u64 = 2;
const SYNC_START: u64 = 0;
const SYNC_END: u64 = 4;

/// Brackets CPU access to a dmabuf (`DMA_BUF_IOCTL_SYNC`), so caches are kept coherent.
fn dma_buf_sync(dmabuf: &OwnedFd, flags: u64) {
    /// `_IOW('b', 0, struct dma_buf_sync)`.
    const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;
    // SAFETY: `dmabuf` is a dmabuf and `flags` is the ioctl's `struct dma_buf_sync`.
    unsafe { libc::ioctl(dmabuf.as_raw_fd(), DMA_BUF_IOCTL_SYNC, &flags) };
}

fn page_size() -> usize {
    // SAFETY: sysconf has no preconditions.
    usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096)
}

fn open_udmabuf() -> Result<OwnedFd, String> {
    open_rw(c"/dev/udmabuf")
}

fn open_rw(path: &std::ffi::CStr) -> Result<OwnedFd, String> {
    // SAFETY: plain open(2) of a NUL-terminated path.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(format!(
            "{}: {}",
            path.to_string_lossy(),
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: open returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A sealed-against-shrinking memfd of `len` bytes, as udmabuf requires.
fn memfd(len: usize) -> Result<OwnedFd, String> {
    // SAFETY: memfd_create with a NUL-terminated name.
    let fd = unsafe {
        libc::memfd_create(
            c"remotini-frame".as_ptr(),
            libc::MFD_ALLOW_SEALING | libc::MFD_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    let memfd = unsafe { OwnedFd::from_raw_fd(fd) };
    let size = libc::off_t::try_from(len).map_err(|_| "frame too large".to_owned())?;
    // SAFETY: plain syscalls on a descriptor we own.
    unsafe {
        if libc::ftruncate(memfd.as_raw_fd(), size) != 0 {
            return Err(format!("ftruncate: {}", std::io::Error::last_os_error()));
        }
        if libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) != 0 {
            return Err(format!(
                "sealing the memfd: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(memfd)
}

fn map_shared(fd: BorrowedFd<'_>, len: usize) -> Result<NonNull<u8>, String> {
    // SAFETY: a fresh shared mapping of a descriptor we hold; the kernel checks the length.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        return Err(format!("mmap: {}", std::io::Error::last_os_error()));
    }
    NonNull::new(map.cast()).ok_or_else(|| "mmap returned null".to_owned())
}

// ---- GBM ---------------------------------------------------------------------------------------

type GbmDevice = *mut c_void;
type GbmBoPtr = *mut c_void;

/// `GBM_BO_USE_LINEAR`. Not combined with `GBM_BO_USE_RENDERING`, which NVIDIA refuses for linear
/// buffers and which a texture does not need.
const GBM_BO_USE_LINEAR: u32 = 1 << 4;

/// A GBM device on a render node, with libgbm loaded at run time.
struct Gbm {
    api: GbmApi,
    device: GbmDevice,
    _node: OwnedFd,
}

// SAFETY: libgbm devices may be used from any thread; buffers are created and freed through this
// shared handle only.
unsafe impl Send for Gbm {}
// SAFETY: as above.
unsafe impl Sync for Gbm {}

struct GbmApi {
    _library: libloading::Library,
    create_device: unsafe extern "C" fn(c_int) -> GbmDevice,
    device_destroy: unsafe extern "C" fn(GbmDevice),
    backend_name: unsafe extern "C" fn(GbmDevice) -> *const c_char,
    bo_create: unsafe extern "C" fn(GbmDevice, u32, u32, u32, u32) -> GbmBoPtr,
    bo_create_with_modifiers2:
        unsafe extern "C" fn(GbmDevice, u32, u32, u32, *const u64, c_uint, u32) -> GbmBoPtr,
    bo_destroy: unsafe extern "C" fn(GbmBoPtr),
    bo_get_fd: unsafe extern "C" fn(GbmBoPtr) -> c_int,
    bo_get_stride: unsafe extern "C" fn(GbmBoPtr) -> u32,
    bo_get_offset: unsafe extern "C" fn(GbmBoPtr, c_int) -> u32,
    bo_get_modifier: unsafe extern "C" fn(GbmBoPtr) -> u64,
}

impl GbmApi {
    fn load() -> Result<Self, String> {
        // SAFETY: libgbm's initializers are benign, and every symbol is read with the signature
        // its header declares.
        unsafe {
            let library = libloading::Library::new("libgbm.so.1").map_err(|e| e.to_string())?;
            macro_rules! symbol {
                ($name:literal) => {
                    *library
                        .get(concat!($name, "\0").as_bytes())
                        .map_err(|e| e.to_string())?
                };
            }
            Ok(Self {
                create_device: symbol!("gbm_create_device"),
                device_destroy: symbol!("gbm_device_destroy"),
                backend_name: symbol!("gbm_device_get_backend_name"),
                bo_create: symbol!("gbm_bo_create"),
                bo_create_with_modifiers2: symbol!("gbm_bo_create_with_modifiers2"),
                bo_destroy: symbol!("gbm_bo_destroy"),
                bo_get_fd: symbol!("gbm_bo_get_fd"),
                bo_get_stride: symbol!("gbm_bo_get_stride"),
                bo_get_offset: symbol!("gbm_bo_get_offset"),
                bo_get_modifier: symbol!("gbm_bo_get_modifier"),
                _library: library,
            })
        }
    }
}

impl Gbm {
    /// Opens the render node. With several, which GPU GTK draws with is unknown, so only `any`
    /// (an explicit choice) uses the first.
    fn open(any: bool) -> Result<Self, String> {
        let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
            .map_err(|e| format!("/dev/dri: {e}"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("renderD"))
            })
            .collect();
        nodes.sort();
        let node = match nodes.as_slice() {
            [] => return Err("no render node".to_owned()),
            [only] => only,
            [first, ..] if any => first,
            _ => {
                return Err(
                    "several render nodes; set REMOTINI_FRAME_BUFFERS=gbm to use the first"
                        .to_owned(),
                );
            }
        };
        let path = std::ffi::CString::new(node.as_os_str().as_encoded_bytes())
            .map_err(|_| "bad render node path".to_owned())?;
        let fd = open_rw(&path)?;
        let api = GbmApi::load()?;
        // SAFETY: `fd` is an open DRM render node.
        let device = unsafe { (api.create_device)(fd.as_raw_fd()) };
        if device.is_null() {
            return Err("gbm_create_device failed".to_owned());
        }
        // SAFETY: a valid device; the backend name is a static string.
        let backend = unsafe { std::ffi::CStr::from_ptr((api.backend_name)(device)) };
        tracing::debug!(node = %node.display(), backend = %backend.to_string_lossy(), "GBM device");
        Ok(Self {
            api,
            device,
            _node: fd,
        })
    }
}

impl Drop for Gbm {
    fn drop(&mut self) {
        // SAFETY: every buffer holds an `Arc<Gbm>`, so none is left when the device goes.
        unsafe { (self.api.device_destroy)(self.device) };
    }
}

/// A GBM buffer object; destroyed when dropped.
struct GbmBo {
    gbm: Arc<Gbm>,
    bo: GbmBoPtr,
}

impl GbmBo {
    fn linear(gbm: &Arc<Gbm>, width: u32, height: u32) -> Result<Self, String> {
        let api = &gbm.api;
        let modifiers = [LINEAR];
        // SAFETY: a valid device and a one-entry modifier list.
        let mut bo = unsafe {
            (api.bo_create_with_modifiers2)(
                gbm.device,
                width,
                height,
                XB24,
                modifiers.as_ptr(),
                1,
                0,
            )
        };
        if bo.is_null() {
            // SAFETY: a valid device.
            bo = unsafe { (api.bo_create)(gbm.device, width, height, XB24, GBM_BO_USE_LINEAR) };
        }
        if bo.is_null() {
            return Err(format!(
                "gbm_bo_create: {}",
                std::io::Error::last_os_error()
            ));
        }
        let bo = Self {
            gbm: Arc::clone(gbm),
            bo,
        };
        // SAFETY: a valid buffer.
        let modifier = unsafe { (api.bo_get_modifier)(bo.bo) };
        if modifier != LINEAR {
            return Err(format!("GBM gave modifier {modifier:#x}, not linear"));
        }
        Ok(bo)
    }

    /// A new dmabuf descriptor for the buffer, its stride and its offset.
    fn export(&self) -> Result<(OwnedFd, u32, u32), String> {
        let api = &self.gbm.api;
        // SAFETY: a valid buffer; gbm_bo_get_fd returns a new descriptor.
        let (fd, stride, offset) = unsafe {
            (
                (api.bo_get_fd)(self.bo),
                (api.bo_get_stride)(self.bo),
                (api.bo_get_offset)(self.bo, 0),
            )
        };
        if fd < 0 {
            return Err("gbm_bo_get_fd failed".to_owned());
        }
        // SAFETY: the descriptor is new and owned by nothing else.
        Ok((unsafe { OwnedFd::from_raw_fd(fd) }, stride, offset))
    }
}

impl Drop for GbmBo {
    fn drop(&mut self) {
        // SAFETY: a valid buffer, destroyed once; its mapping is gone (`Mapped` unmaps first).
        unsafe { (self.gbm.api.bo_destroy)(self.bo) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_storage_is_tightly_packed() {
        let mut storage = Storage::heap(3, 2);
        assert_eq!(storage.stride(), 12);
        assert!(storage.dmabuf().is_none());
        storage.write(|rows| rows.fill(7));
        assert_eq!(storage.heap_bytes(), &[7; 24]);
    }

    #[test]
    fn xb24_is_the_drm_fourcc() {
        // fourcc_code('X', 'B', '2', '4')
        assert_eq!(XB24, 0x3432_4258);
    }

    /// Allocates and writes a real udmabuf: run with `cargo test udmabuf -- --ignored`.
    #[test]
    #[ignore = "needs /dev/udmabuf"]
    fn udmabuf_storage_writes_and_exports() {
        let device = open_udmabuf().unwrap();
        let mut storage = Storage::udmabuf(device.as_fd(), 100, 10).unwrap();
        assert_eq!(storage.stride(), 512, "rows padded to 256 bytes");
        storage.write(|rows| rows.fill(1));
        let plane = storage.dmabuf().unwrap();
        assert_eq!(
            (plane.fourcc, plane.modifier, plane.offset),
            (XB24, LINEAR, 0)
        );
    }

    /// Allocates and writes a real GBM buffer: run with `cargo test gbm_storage -- --ignored`.
    #[test]
    #[ignore = "needs a render node and libgbm"]
    fn gbm_storage_writes_and_exports() {
        let gbm = Arc::new(Gbm::open(true).unwrap());
        let mut storage = Storage::gbm(&gbm, 100, 10).unwrap();
        assert!(storage.stride() >= 400);
        storage.write(|rows| rows.fill(1));
        assert_eq!(storage.dmabuf().unwrap().modifier, LINEAR);
    }
}
