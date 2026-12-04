// Copyright 2020 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[path = "native_blt_resources.rs"]
mod native_blt_resources;
pub(super) use native_blt_resources::NativeBltCompletion;
#[path = "native_blt_output.rs"]
mod native_blt_output;

use std::cell::RefCell;
use std::collections::BTreeMap as Map;
use std::collections::BTreeSet as Set;
use std::io::IoSliceMut;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::rc::Rc;
use std::result::Result;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use base::error;
use base::info;
use base::linux::MemoryMappingBuilderUnix;
#[cfg(unix)]
use base::AsRawDescriptor;
use base::FromRawDescriptor;
use base::IntoRawDescriptor;
use base::MappedRegion;
use base::MemoryMapping;
use base::MemoryMappingBuilder;
use base::Protection;
use base::SafeDescriptor;
use base::VolatileSlice;
use data_model::Le32;
use gpu_display::*;
use hypervisor::MemCacheType;
use hypervisor::VmAccept;
use libc::c_void;
use rutabaga_gfx::ResourceCreate3D;
use rutabaga_gfx::ResourceCreateBlob;
use rutabaga_gfx::Rutabaga;
use rutabaga_gfx::RutabagaDescriptor;
#[cfg(windows)]
use rutabaga_gfx::RutabagaError;
use rutabaga_gfx::RutabagaFence;
use rutabaga_gfx::RutabagaFromRawDescriptor;
use rutabaga_gfx::RutabagaHandle;
use rutabaga_gfx::RutabagaIntoRawDescriptor;
use rutabaga_gfx::RutabagaIovec;
use rutabaga_gfx::Transfer3D;
use rutabaga_gfx::RUTABAGA_HANDLE_TYPE_MEM_DMABUF;
use rutabaga_gfx::RUTABAGA_HANDLE_TYPE_MEM_OPAQUE_FD;
use rutabaga_gfx::RUTABAGA_MAP_ACCESS_MASK;
use rutabaga_gfx::RUTABAGA_MAP_ACCESS_READ;
use rutabaga_gfx::RUTABAGA_MAP_ACCESS_RW;
use rutabaga_gfx::RUTABAGA_MAP_ACCESS_WRITE;
use rutabaga_gfx::RUTABAGA_MAP_CACHE_CACHED;
use rutabaga_gfx::RUTABAGA_MAP_CACHE_MASK;
use serde::Deserialize;
use serde::Serialize;
use sync::Mutex;
use vm_control::gpu::DisplayMode;
use vm_control::gpu::DisplayParameters;
use vm_control::gpu::GpuControlCommand;
use vm_control::gpu::GpuControlResult;
use vm_control::gpu::MouseMode;
use vm_control::VmMemorySource;
use vm_memory::udmabuf::UdmabufDriver;
use vm_memory::udmabuf::UdmabufDriverTrait;
use vm_memory::GuestAddress;
use vm_memory::GuestMemory;

use super::protocol::virtio_gpu_rect;
use super::protocol::GpuResponse;
use super::protocol::GpuResponse::*;
use super::protocol::GpuResponsePlaneInfo;
use super::protocol::VirtioGpuResult;
use super::protocol::VIRTIO_GPU_BLOB_FLAG_CREATE_GUEST_HANDLE;
use super::protocol::VIRTIO_GPU_BLOB_FLAG_USE_NATIVE_AHB;
use super::protocol::VIRTIO_GPU_BLOB_MEM_GUEST;
use super::protocol::VIRTIO_GPU_BLOB_MEM_HOST3D;
use super::protocol::VIRTIO_GPU_BLOB_MEM_HOST3D_GUEST;
use super::protocol::VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM;
use super::protocol::VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM;
use super::protocol::VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM;
use super::protocol::VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM;
use super::protocol::VIRTIO_GPU_MAP_INFO_POOL;
use super::VirtioScanoutBlobData;
use crate::virtio::gpu::edid::DisplayInfo;
use crate::virtio::gpu::edid::EdidBytes;
use crate::virtio::gpu::snapshot::pack_directory_to_snapshot;
use crate::virtio::gpu::snapshot::unpack_snapshot_to_directory;
use crate::virtio::gpu::snapshot::DirectorySnapshot;
use crate::virtio::gpu::GpuDisplayParameters;
use crate::virtio::gpu::VIRTIO_GPU_MAX_SCANOUTS;
use crate::virtio::resource_bridge::BufferInfo;
use crate::virtio::resource_bridge::PlaneInfo;
use crate::virtio::resource_bridge::ResourceInfo;
use crate::virtio::resource_bridge::ResourceResponse;
use crate::virtio::SharedMemoryMapper;

const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const fn drm_fourcc(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8) | ((c as u32) << 16) | ((d as u32) << 24)
}

const DRM_FORMAT_XRGB8888: u32 = drm_fourcc(b'X', b'R', b'2', b'4');
const DRM_FORMAT_ARGB8888: u32 = drm_fourcc(b'A', b'R', b'2', b'4');
const DRM_FORMAT_XBGR8888: u32 = drm_fourcc(b'X', b'B', b'2', b'4');
const DRM_FORMAT_ABGR8888: u32 = drm_fourcc(b'A', b'B', b'2', b'4');
const DRM2KGSL_BAR_BASE_GUARD: u64 = 2 << 20;

/// Legacy scanout and cursor commands carry no format; retain their producer layout.
/// Virtio/virgl format names describe memory byte order, whereas DRM FourCC names
/// describe the little-endian pixel word. Alpha-first virgl formats are not aliases.
fn virtio_format_fourcc(format: u32) -> Option<u32> {
    match format {
        VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM => Some(DRM_FORMAT_XRGB8888),
        VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM => Some(DRM_FORMAT_ARGB8888),
        VIRTIO_GPU_FORMAT_R8G8B8A8_UNORM => Some(DRM_FORMAT_ABGR8888),
        VIRTIO_GPU_FORMAT_R8G8B8X8_UNORM => Some(DRM_FORMAT_XBGR8888),
        _ => None,
    }
}

fn fallback_scanout_fourcc(scanout_type: SurfaceType) -> u32 {
    match scanout_type {
        SurfaceType::Cursor => DRM_FORMAT_ARGB8888,
        SurfaceType::Scanout => DRM_FORMAT_XRGB8888,
    }
}

fn readback_fourcc(
    scanout_type: SurfaceType,
    resource_fourcc: Option<u32>,
    queried_fourcc: Option<u32>,
    scanout_fourcc: Option<u32>,
) -> u32 {
    resource_fourcc
        .or(queried_fourcc)
        .or(scanout_fourcc)
        .unwrap_or(fallback_scanout_fourcc(scanout_type))
}

fn surface_fourcc(
    scanout_type: SurfaceType,
    scanout_fourcc: Option<u32>,
    resource_fourcc: Option<u32>,
    queried_fourcc: Option<u32>,
) -> u32 {
    scanout_fourcc
        .or(resource_fourcc)
        .or(queried_fourcc)
        .unwrap_or(fallback_scanout_fourcc(scanout_type))
}

/// For a legacy SET_SCANOUT resource, the guest creation format is the
/// authoritative byte layout. The renderer query may describe a normalized
/// export view instead of the bytes written by the guest.
fn imported_resource_fourcc(resource_fourcc: Option<u32>, queried_fourcc: u32) -> u32 {
    resource_fourcc.unwrap_or(queried_fourcc)
}

fn drm2kgsl_bar_range_is_valid(
    requested_offset: u64,
    pool_offset: u64,
    resource_size: u64,
    arena_size: u64,
) -> bool {
    arena_size > DRM2KGSL_BAR_BASE_GUARD
        && pool_offset >= DRM2KGSL_BAR_BASE_GUARD
        && pool_offset <= arena_size
        && resource_size <= arena_size - pool_offset
        && requested_offset == pool_offset
}

fn pool_offset_to_wire(pool_offset: u64) -> Option<u32> {
    u32::try_from(pool_offset).ok()
}

/// Log the first bytes of the descriptor source used for a pre-backed native
/// control BAR mapping. This is intentionally diagnostic-only: the descriptor
/// remains owned by the source and the read does not alter its file position.
#[cfg(unix)]
fn diag_log_native_control_source(source: Option<&VmMemorySource>, guest_offset: u64) {
    if std::env::var("CROSVM_DRM2KGSL_DIAG").map_or(true, |value| value != "0") {
        let Some(VmMemorySource::Descriptor {
            descriptor,
            offset,
            size,
        }) = source
        else {
            base::info!(
                "GPU-MAPBLOB: native control source is not a descriptor (guest_offset={:#x})",
                guest_offset,
            );
            return;
        };

        let mut bytes = [0u8; 16];
        let representable =
            (*offset as libc::off_t) >= 0 && (*offset as libc::off_t as u64) == *offset;
        let read = if representable && *size >= bytes.len() as u64 {
            // SAFETY: `bytes` is writable for its full length and the descriptor
            // is borrowed for the duration of this call.
            unsafe {
                libc::pread(
                    descriptor.as_raw_descriptor(),
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                    *offset as libc::off_t,
                )
            }
        } else {
            -1
        };
        let words = [
            u32::from_ne_bytes(bytes[0..4].try_into().unwrap()),
            u32::from_ne_bytes(bytes[4..8].try_into().unwrap()),
            u32::from_ne_bytes(bytes[8..12].try_into().unwrap()),
            u32::from_ne_bytes(bytes[12..16].try_into().unwrap()),
        ];
        base::info!(
            "GPU-MAPBLOB: native control source fd={} guest_offset={:#x} file_offset={:#x} size={:#x} read={} representable={} words={:08x}/{:08x}/{:08x}/{:08x}",
            descriptor.as_raw_descriptor(),
            guest_offset,
            offset,
            size,
            read,
            representable,
            words[0],
            words[1],
            words[2],
            words[3],
        );
    }
}

#[cfg(not(unix))]
fn diag_log_native_control_source(_source: Option<&VmMemorySource>, _guest_offset: u64) {}

// A guest-pool blob must be at least this large to be retained as a possible scanout source (its
// udmabuf duped for direct display import in `try_import_resource_to_display`). Real scanouts are
// multi-MiB; gating on size keeps us from holding an extra fd for every small guest BO (which can
// be thousands under load). A blob below this can still reach the screen via the pool_scanout_iovecs
// CPU copy, so the gate only ever costs the accelerated path on a buffer too small to be a scanout.
const POOL_SCANOUT_DMABUF_MIN_SIZE: u64 = 512 * 1024;
// Keep failed display imports retryable without hammering export/query on every flush. A desktop
// at rest may only flush occasionally, so a long frame-count backoff can strand the display on
// CPU readback for minutes after the pool dmabuf or Android Surface becomes available.
const DISPLAY_IMPORT_RETRY_FRAMES: u32 = 8;

/// A single-plane 8888 RGB layout is the one case where a LINEAR modifier can be trusted
/// without a 3D query: stride and offset fully describe it, so the display backend can blit
/// it directly instead of falling back to a CPU copy.
fn is_single_plane_8888_rgb(format: u32) -> bool {
    matches!(
        format,
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 | DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888
    )
}

/// Validate the guest's SET_SCANOUT_BLOB view against the authenticated native
/// allocation. Native AHB resources are presented directly, so accepting a
/// merely in-bounds view here could make the presenter consume a different
/// format, plane, or row layout than the allocation it owns.
fn native_ahb_scanout_layout_is_valid(
    description: SharedAllocationDescription,
    data: VirtioScanoutBlobData,
    resource_size: u64,
) -> bool {
    description.valid(data.width, data.height)
        && resource_size == description.allocation_size
        && data.width == description.width
        && data.height == description.height
        && u32::from(data.drm_format) == description.fourcc
        && description.modifier == DRM_FORMAT_MOD_LINEAR
        && description.plane_count == 1
        && description.layout_flags == 1
        && data.strides[0] == description.plane_stride
        && u64::from(data.offsets[0]) == description.plane_offset
        && data.strides[1..].iter().all(|stride| *stride == 0)
        && data.offsets[1..].iter().all(|offset| *offset == 0)
}

/// Resolve the private zero-size negotiation sentinel to the allocator's real
/// extent. A zero size has no meaning for any ordinary blob and is accepted
/// here only while the private Native AHB flag remains present.
fn normalize_native_ahb_create(
    mut create: ResourceCreateBlob,
    allocation_size: u64,
) -> Option<(ResourceCreateBlob, bool)> {
    if create.blob_flags & VIRTIO_GPU_BLOB_FLAG_USE_NATIVE_AHB == 0
        || allocation_size == 0
        || (create.size != 0 && create.size != allocation_size)
    {
        return None;
    }
    let negotiated_layout = create.size == 0;
    create.size = allocation_size;
    Some((create, negotiated_layout))
}

fn native_ahb_v2_layout_is_supported(width: u32, height: u32, fourcc: u32) -> bool {
    width != 0
        && height != 0
        && width <= 8192
        && height <= 8192
        && matches!(fourcc, DRM_FORMAT_ABGR8888 | DRM_FORMAT_ARGB8888)
}

/// Falling back to the CPU copy path costs a full-frame copy on every present, and every way
/// into it used to be silent. Say why, once, so a display backend that quietly refuses the
/// import is visible instead of just slow.
fn note_no_import(reason: &str) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        base::warn!("zero-copy display import unavailable ({reason}); using CPU copy");
    }
}

/// Take the rutabaga transfer_read path for scanouts instead of mapping the exported blob.
///
/// A/B switch, not a tuning knob: the two differ in whether anything asks gfxstream to bring the
/// rendered frame into the memory being read, and that is the open question for a compositor whose
/// display freezes on its first frame. Read once; unset means the mapping path, as before.
fn force_transfer_read() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("GPU_SCANOUT_FORCE_TRANSFER").is_ok_and(|v| v != "0"))
}

/// Report which way `flush` went for a scanout, once per distinct outcome.
///
/// GPU_SCANOUT_TRACE answers this too, but not usefully here: it writes with `write(2)` on every
/// step of every present, and that is enough delay to change the result -- a KDE session that is
/// black without it comes up correctly with it. Anything used to diagnose that has to be quiet
/// enough not to move the thing it is measuring, so this logs each outcome the first time only,
/// through the buffered logger.
fn note_flush_route(outcome: &str) {
    static SEEN: std::sync::Mutex<Option<std::collections::BTreeSet<String>>> =
        std::sync::Mutex::new(None);
    let mut seen = SEEN.lock().unwrap();
    let set = seen.get_or_insert_with(Default::default);
    if set.insert(outcome.to_string()) {
        base::warn!("FLUSH-ROUTE: {outcome}");
    }
}

fn probe_transfer_read(resource_id: u32, counter: &mut u64, bytes: &[u8]) {
    *counter = counter.wrapping_add(1);
    if *counter % 64 != 1 {
        return;
    }
    let probe = &bytes[..4096.min(bytes.len())];
    // Count only color channels: XRGB frames commonly carry 0xff in every fourth byte, which
    // would make an all-black frame look non-zero.
    let rgb_nz = probe
        .chunks_exact(4)
        .flat_map(|pixel| &pixel[..3])
        .filter(|byte| **byte != 0)
        .count();
    let head: Vec<String> = probe[..16.min(probe.len())]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    scanout_trace_write(format_args!(
        "flush.transfer_read.probe res={} rgb_nonzero={} head=[{}]",
        resource_id,
        rgb_nz,
        head.join(" ")
    ));
    if rgb_nz == 0 {
        note_flush_route("transfer_read: readback is black");
    } else {
        note_flush_route("transfer_read: readback has color");
    }
}

/// Scanout tracing: `GPU_SCANOUT_TRACE=1` writes one marker per step of the scanout/flush path
/// straight to fd 2 with `write(2)`. The buffered loggers are useless for this path -- a guest
/// page flip can take the whole device down with it, and anything still sitting in a log buffer
/// (or in `tee`) is lost. Off by default; a raw write costs nothing when the flag is unset.
pub(crate) fn scanout_trace_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("GPU_SCANOUT_TRACE").is_ok_and(|v| v != "0"))
}

pub(crate) fn scanout_trace_write(args: std::fmt::Arguments) {
    if !scanout_trace_enabled() {
        return;
    }
    let line = format!("MKH {}\n", args);
    // SAFETY: writing `line.len()` initialized bytes from `line` to fd 2.
    unsafe {
        libc::write(2, line.as_ptr() as *const c_void, line.len());
    }
}

macro_rules! strace {
    ($($arg:tt)*) => { crate::virtio::gpu::virtio_gpu::scanout_trace_write(format_args!($($arg)*)) };
}

pub fn to_rutabaga_descriptor(s: SafeDescriptor) -> RutabagaDescriptor {
    // SAFETY:
    // Safe because we own the SafeDescriptor at this point.
    unsafe { RutabagaDescriptor::from_raw_descriptor(s.into_raw_descriptor()) }
}

fn to_safe_descriptor(r: RutabagaDescriptor) -> SafeDescriptor {
    // SAFETY:
    // Safe because we own the SafeDescriptor at this point.
    unsafe { SafeDescriptor::from_raw_descriptor(r.into_raw_descriptor()) }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum DisplayImportState {
    Unknown,
    Imported {
        import_id: u32,
        surface_id: u32,
    },
    /// CPU fallback is valid only for the display consumer generation in which the import
    /// failed. A replacement Android Surface gets a new generation and must be allowed to retry.
    CpuFallback {
        consumer_generation: u64,
    },
}

fn display_import_allowed_for_generation(
    state: &mut DisplayImportState,
    consumer_generation: u64,
) -> bool {
    match *state {
        DisplayImportState::CpuFallback {
            consumer_generation: failed_generation,
        } if failed_generation == consumer_generation => false,
        DisplayImportState::CpuFallback { .. } => {
            // The Surface/BufferQueue was replaced. Do not carry the old import failure into the
            // new consumer generation; this is the transition from a dead CPU fallback back to
            // the native import path.
            *state = DisplayImportState::Unknown;
            true
        }
        _ => true,
    }
}

fn next_native_blt_incarnation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_update(std::sync::atomic::Ordering::Relaxed,std::sync::atomic::Ordering::Relaxed,
        |old|old.checked_add(1)).expect("native Blt resource identity exhausted")
}

struct VirtioGpuResource {
    native_blt_incarnation: u64,
    native_blt_ordinary: bool,
    resource_id: u32,
    width: u32,
    height: u32,
    size: u64,
    format_fourcc: Option<u32>,
    shmem_offset: Option<u64>,
    scanout_data: Option<VirtioScanoutBlobData>,
    display_import_state: DisplayImportState,
    // Number of flushes to skip after a failed import. Resource blobs can be observed before
    // their pool-backed dmabuf is ready; pinning that first failure to CpuFallback permanently
    // strands the scanout on the CPU path.
    display_import_retry_frames: u32,
    rutabaga_external_mapping: bool,
    // DroidVM gfxstream pre-alloc: this host-visible blob lives in the boot-blessed GpuPool at
    // this byte offset. Its map was reported to the guest as a pool GPA (no runtime SHARE), so
    // unmap must NOT try to remove a (nonexistent) host mapping.
    pool_offset: Option<u64>,
    // blob_id 0 is the drm2kgsl native-context control/response shmem. It may be allocated from
    // the host arena, but Windows consumes it through the ordinary VirtIO PCI BAR mapping rather
    // than the pool-relative MAP_INFO_POOL contract used by guest-visible pool BOs.
    native_control_blob: bool,
    // The resource lives in the immutable drm2kgsl file that already backs the ordinary
    // host-visible PCI BAR. MAP_BLOB validates the requested offset but installs no runtime
    // mapping, because replacing pages after Gunyah starts would leave stale stage-2 PFNs.
    prebacked_bar: bool,

    // Only saved for snapshotting, so that we can re-attach backing iovecs with the correct new
    // host addresses.
    backing_iovecs: Option<Vec<(GuestAddress, usize)>>,

    // Ranges of a growable pool this resource holds a reference on, so unref_resource can release
    // exactly what create took. Kept separately from backing_iovecs, which a blob does not
    // necessarily set and which detach_backing clears independently.
    pool_refs: Option<Vec<(GuestAddress, usize)>>,

    // For a scanout blob backed by the guest/pre-alloc pool: host (ptr, len) segments into the
    // pool memory. virgl cannot read a guest-memory blob back for display, so `flush` reads the
    // composited frame directly from these segments into the display framebuffer.
    pool_scanout_iovecs: Option<Vec<(usize, usize)>>,

    // Cached host mapping of a blob-backed scanout colorbuffer's exported LINEAR dmabuf. These
    // colorbuffers have no Resource3DInfo (rutabaga.query() fails), so neither zero-copy import
    // (VNC can't) nor transfer_read works -- `flush` mmaps the exported dmabuf once and copies its
    // LINEAR rows into the display framebuffer. Keyed to this resource's lifetime.
    scanout_blob_map: Option<MemoryMapping>,

    // For a guest-pool scanout blob: a dup of the linear udmabuf that resource_create_blob built
    // over this blob's pool bytes. `flush` imports it straight to the display -- rutabaga's export
    // can't hand a guest-alloc blob's dmabuf back on the drm2kgsl/virgl route ("invalid rutabaga
    // handle"), so without this the frame falls to a per-frame CPU copy via pool_scanout_iovecs.
    // Only retained for blobs large enough to be a scanout (POOL_SCANOUT_DMABUF_MIN_SIZE).
    pool_scanout_dmabuf: Option<SafeDescriptor>,
    /// Authentic Android gralloc storage retained for the lifetime of a
    /// native-display blob. The display import points at this same holder;
    /// dropping it before the import is released would invalidate the
    /// process-local presenter token, so unref_resource transitions the
    /// display import first.
    shared_ahb: Option<Box<dyn HostSharedAllocation>>,
    /// Immutable producer orientation for this allocation, never current-mode stamping.
    native_geometry: Option<ScanoutGeometry>,
}

/// A display completion fence retained by the frontend.  The resource id is
/// carried alongside the typed fence so an early RESOURCE_UNREF can keep a
/// native AHB holder alive until every display reader has released it.
pub(crate) struct PendingDisplayFence {
    pub(crate) resource_id: u32,
    pub(crate) fence: FlipCompletionFence,
}

#[derive(Serialize, Deserialize)]
struct VirtioGpuResourceSnapshot {
    #[serde(default)]
    native_blt_ordinary: bool,
    resource_id: u32,
    width: u32,
    height: u32,
    size: u64,
    #[serde(default)]
    format_fourcc: Option<u32>,

    backing_iovecs: Option<Vec<(GuestAddress, usize)>>,
    shmem_offset: Option<u64>,
}

impl VirtioGpuResource {
    /// Creates a new VirtioGpuResource with the given metadata.  Width and height are used by the
    /// display, while size is useful for hypervisor mapping.
    pub fn new(resource_id: u32, width: u32, height: u32, size: u64) -> VirtioGpuResource {
        VirtioGpuResource {
            native_blt_incarnation: next_native_blt_incarnation(),
            native_blt_ordinary: false,
            resource_id,
            width,
            height,
            size,
            format_fourcc: None,
            shmem_offset: None,
            scanout_data: None,
            display_import_state: DisplayImportState::Unknown,
            display_import_retry_frames: 0,
            rutabaga_external_mapping: false,
            pool_offset: None,
            native_control_blob: false,
            prebacked_bar: false,
            backing_iovecs: None,
            pool_refs: None,
            pool_scanout_iovecs: None,
            scanout_blob_map: None,
            pool_scanout_dmabuf: None,
            shared_ahb: None,
            native_geometry: None,
        }
    }

    fn snapshot(&self) -> VirtioGpuResourceSnapshot {
        // Only the 2D backend is fully supported and it doesn't use these fields. 3D is WIP.
        assert!(self.scanout_data.is_none());
        assert!(!matches!(
            self.display_import_state,
            DisplayImportState::Imported { .. }
        ));
        assert!(
            self.shared_ahb.is_none(),
            "native AHB blobs are not snapshotable"
        );

        VirtioGpuResourceSnapshot {
            native_blt_ordinary: self.native_blt_ordinary,
            resource_id: self.resource_id,
            width: self.width,
            height: self.height,
            size: self.size,
            format_fourcc: self.format_fourcc,
            backing_iovecs: self.backing_iovecs.clone(),
            shmem_offset: self.shmem_offset,
        }
    }

    fn restore(s: VirtioGpuResourceSnapshot) -> Self {
        let mut resource = VirtioGpuResource::new(s.resource_id, s.width, s.height, s.size);
        resource.native_blt_ordinary = s.native_blt_ordinary;
        resource.format_fourcc = s.format_fourcc;
        resource.backing_iovecs = s.backing_iovecs;
        resource
    }

    fn transition_display_import(&mut self, display: &mut GpuDisplay, next: DisplayImportState) {
        if let DisplayImportState::Imported {
            import_id,
            surface_id,
        } = std::mem::replace(&mut self.display_import_state, next)
        {
            display.release_import(import_id, surface_id);
        }
    }
}

struct VirtioGpuScanout {
    width: u32,
    height: u32,
    native_geometry: Option<ScanoutGeometry>,
    native_profile: Option<gpu_display::ScanoutProfile>,
    scanout_type: SurfaceType,
    // If this scanout is a primary scanout, the scanout id.
    scanout_id: Option<u32>,
    // If this scanout is a primary scanout, the display properties.
    display_params: Option<GpuDisplayParameters>,
    // If this scanout is a cursor scanout, the scanout that this is cursor is overlayed onto.
    parent_surface_id: Option<u32>,

    surface_id: Option<u32>,
    // The scanout id half of the same fact `parent_surface_id` records: which scanout this cursor
    // is currently overlayed onto. Snapshot/restore has always read it, but nothing ever wrote it
    // -- it stayed None for the device's whole life, so a restored cursor came back parented to
    // nothing. It is written where the parenting actually happens (`update_scanout_resource`), and
    // it is what `move_cursor` compares the guest's scanout_id against to notice a crossing.
    parent_scanout_id: Option<u32>,

    resource_id: Option<NonZeroU32>,
    position: Option<(i32, i32)>,
    // Reused packed staging buffer for flushes into padded-stride window buffers.
    flush_staging: Vec<u8>,
    flush_probe_counter: u64,
    // The pool branch needs its own counter: sharing one with the transfer_read probe means a
    // low-frequency path can sit on the wrong side of the modulus forever and never report.
    pool_probe_counter: u64,
}

#[derive(Serialize, Deserialize)]
struct VirtioGpuScanoutSnapshot {
    width: u32,
    height: u32,
    scanout_type: SurfaceType,
    scanout_id: Option<u32>,
    display_params: Option<GpuDisplayParameters>,

    // The surface IDs aren't guest visible. Instead of storing them and then having to fix up
    // `gpu_display` internals, we'll allocate new ones on restore. So, we just need to store
    // whether a surface was allocated and the parent's scanout ID.
    has_surface: bool,
    parent_scanout_id: Option<u32>,

    resource_id: Option<NonZeroU32>,
    position: Option<(i32, i32)>,
}

impl VirtioGpuScanout {
    fn new_primary(scanout_id: u32, params: GpuDisplayParameters) -> VirtioGpuScanout {
        let (width, height) = params.get_virtual_display_size();
        VirtioGpuScanout {
            width,
            height,
            scanout_type: SurfaceType::Scanout,
            native_geometry: None,
            scanout_id: Some(scanout_id),
            native_profile: None,
            display_params: Some(params),
            parent_surface_id: None,
            surface_id: None,
            parent_scanout_id: None,
            resource_id: None,
            position: None,
            flush_staging: Vec::new(),
            flush_probe_counter: 0,
            pool_probe_counter: 0,
        }
    }

    fn new_cursor() -> VirtioGpuScanout {
        // Per virtio spec: "The mouse cursor image is a normal resource, except that it must be
        // 64x64 in size."
        VirtioGpuScanout {
            width: 64,
            height: 64,
            scanout_type: SurfaceType::Cursor,
            native_geometry: None,
            scanout_id: None,
            native_profile: None,
            display_params: None,
            parent_surface_id: None,
            surface_id: None,
            parent_scanout_id: None,
            resource_id: None,
            position: None,
            flush_probe_counter: 0,
            pool_probe_counter: 0,
            flush_staging: Vec::new(),
        }
    }

    fn snapshot(&self) -> VirtioGpuScanoutSnapshot {
        VirtioGpuScanoutSnapshot {
            width: self.width,
            height: self.height,
            has_surface: self.surface_id.is_some(),
            resource_id: self.resource_id,
            scanout_type: self.scanout_type,
            scanout_id: self.scanout_id,
            display_params: self.display_params.clone(),
            parent_scanout_id: self.parent_scanout_id,
            position: self.position,
        }
    }

    fn restore(
        &mut self,
        snapshot: VirtioGpuScanoutSnapshot,
        parent_surface_id: Option<u32>,
        display: &Rc<RefCell<GpuDisplay>>,
    ) -> VirtioGpuResult {
        // Scanouts are mainly controlled by the host, we just need to make sure it looks same,
        // restore the resource_id association, and create a surface in the display.

        assert_eq!(self.width, snapshot.width);
        assert_eq!(self.height, snapshot.height);
        assert_eq!(self.scanout_type, snapshot.scanout_type);
        assert_eq!(self.scanout_id, snapshot.scanout_id);
        assert_eq!(self.display_params, snapshot.display_params);

        self.resource_id = snapshot.resource_id;
        // The parent the caller just resolved `parent_surface_id` from. Now that the field decides
        // whether a MOVE_CURSOR is a crossing, a restored cursor that claims no parent would make
        // the guest's next move look like one.
        self.parent_scanout_id = snapshot.parent_scanout_id;
        if snapshot.has_surface {
            self.create_surface(display, parent_surface_id, None)?;
        } else {
            self.release_surface(display);
        }
        if let Some((x, y)) = snapshot.position {
            self.set_position(display, x, y)?;
        }

        Ok(OkNoData)
    }

    fn create_surface(
        &mut self,
        display: &Rc<RefCell<GpuDisplay>>,
        new_parent_surface_id: Option<u32>,
        new_scanout_rect: Option<virtio_gpu_rect>,
    ) -> VirtioGpuResult {
        let mut need_to_create = false;

        if self.surface_id.is_none() {
            need_to_create = true;
        }

        if self.parent_surface_id != new_parent_surface_id {
            self.parent_surface_id = new_parent_surface_id;
            need_to_create = true;
        }

        if let Some(new_scanout_rect) = new_scanout_rect {
            // The guest may request a new scanout size when modesetting happens (i.e. display
            // resolution change). Detect when that happens and re-allocate a surface with the new
            // size.
            //
            // Note that we do NOT update |self.display_params|, which is sourced from user input
            // (initial display parameters), and (as of the time of writing) only matters to EDID
            // information. EDID info shall remain the same for a given display even if the active
            // resolution has changed.
            let new_width = new_scanout_rect.width.to_native();
            let new_height = new_scanout_rect.height.to_native();
            if !(self.width == new_width && self.height == new_height) {
                self.width = new_width;
                self.height = new_height;
                need_to_create = true;
            }
        }

        if !need_to_create {
            return Ok(OkNoData);
        }

        self.release_surface(display);

        let mut display = display.borrow_mut();

        let display_params = match self.display_params.clone() {
            Some(mut params) => {
                // The sizes in |self.display_params| doesn't necessarily match the requested
                // surface size (see above note about when guest modesetting happens). Always
                // override display mode to match the requested size.
                params.mode = DisplayMode::Windowed(self.width, self.height);
                params
            }
            None => {
                DisplayParameters::default_with_mode(DisplayMode::Windowed(self.width, self.height))
            }
        };
        let surface_id = display.create_surface(
            self.parent_surface_id,
            self.scanout_id,
            &display_params,
            self.scanout_type,
        )?;

        self.surface_id = Some(surface_id);

        Ok(OkNoData)
    }

    fn release_surface(&mut self, display: &Rc<RefCell<GpuDisplay>>) {
        if let Some(surface_id) = self.surface_id {
            display.borrow_mut().release_surface(surface_id);
        }

        self.surface_id = None;
    }

    fn set_mouse_mode(
        &mut self,
        display: &Rc<RefCell<GpuDisplay>>,
        mouse_mode: MouseMode,
    ) -> VirtioGpuResult {
        if let Some(surface_id) = self.surface_id {
            display
                .borrow_mut()
                .set_mouse_mode(surface_id, mouse_mode)?;
        }
        Ok(OkNoData)
    }

    fn set_position(
        &mut self,
        display: &Rc<RefCell<GpuDisplay>>,
        x: i32,
        y: i32,
    ) -> VirtioGpuResult {
        if let Some(surface_id) = self.surface_id {
            display.borrow_mut().set_position(surface_id, x, y)?;
            self.position = Some((x, y));
        }
        Ok(OkNoData)
    }

    fn set_cursor_visible(
        &mut self,
        display: &Rc<RefCell<GpuDisplay>>,
        visible: bool,
    ) -> VirtioGpuResult {
        if let Some(surface_id) = self.surface_id {
            display
                .borrow_mut()
                .set_cursor_visible(surface_id, visible)?;
        }
        Ok(OkNoData)
    }

    fn set_cursor_hotspot(
        &mut self,
        display: &Rc<RefCell<GpuDisplay>>,
        hot_x: u32,
        hot_y: u32,
    ) -> VirtioGpuResult {
        if let Some(surface_id) = self.surface_id {
            display
                .borrow_mut()
                .set_cursor_hotspot(surface_id, hot_x, hot_y)?;
        }
        Ok(OkNoData)
    }

    fn commit(&self, display: &Rc<RefCell<GpuDisplay>>) -> VirtioGpuResult {
        if let Some(surface_id) = self.surface_id {
            display.borrow_mut().commit(surface_id)?;
        }
        Ok(OkNoData)
    }

    fn flush(
        &mut self,
        display: &Rc<RefCell<GpuDisplay>>,
        resource: &mut VirtioGpuResource,
        rutabaga: &mut Rutabaga,
        direct_flip_accepted: &mut bool,
    ) -> VirtioGpuResult {
        *direct_flip_accepted = false;
        let surface_id = match self.surface_id {
            Some(id) => id,
            _ => return Ok(OkNoData),
        };
        if self.native_geometry != resource.native_geometry &&
            (self.native_geometry.is_some() || resource.native_geometry.is_some()) {
            return Err(ErrInvalidParameter);
        }
        strace!(
            "flush.enter res={} surface={} {}x{} scanout_data={:?} pool_iovecs={}",
            resource.resource_id,
            surface_id,
            self.width,
            self.height,
            resource
                .scanout_data
                .map(|d| (d.width, d.height, d.strides[0], d.offsets[0])),
            resource.pool_scanout_iovecs.is_some(),
        );

        if resource.shared_ahb.is_some() && display_copy_mode() == DisplayCopyMode::ForceCpu {
            base::error!(
                "NATIVE-AHB: transport-cap=cpu conflicts with an explicitly native resource {}",
                resource.resource_id
            );
            return Err(ErrUnspec);
        }

        // Prefer the gfxstream host colorbuffer. For the normal scanout path AND for guest-alloc
        // colorbuffers, the GPU renders into a HOST-side VkImage (optimally tiled), not into the
        // guest pool the guest maps -- so the pool bytes stay black. When the resource has an
        // exportable host colorbuffer, let the display import + flip it (gfxstream detiles/posts
        // correctly). Only guest-memory blobs with NO host colorbuffer (real pool scanout,
        // where rutabaga export returns EINVAL) fall through to the pool direct-read below.
        //
        // Cursors are excluded: a virtio cursor is an ordinary small guest-backed resource with
        // no dmabuf provenance to import, so attempting it once per cursor move only produces a
        // rejection to log before doing the 64x64 copy we were always going to do.
        // Zero-copy display import is skipped entirely in force-CPU mode. On devices whose
        // SurfaceFlinger RenderEngine (Skia-GL) cannot import our guest-blob dmabuf, the import
        // "succeeds" at the crosvm boundary but the frame never composites -- and crosvm, which
        // no longer owns the bytes, cannot correct it. The CPU-copy path below produces a plain
        // RGBA_8888 window buffer that every RenderEngine accepts and whose bytes crosvm fully
        // controls (swizzle, format). The app selects this per device via GPU_DISPLAY_COPY_MODE;
        // `zero`/`auto` keep the fast path. See display_copy_mode().
        if matches!(self.scanout_type, SurfaceType::Scanout)
            && display_copy_mode() != DisplayCopyMode::ForceCpu
        {
            strace!("flush.import.begin res={}", resource.resource_id);
            let imported = VirtioGpuScanout::import_resource_to_display(
                display, surface_id, resource, rutabaga,
            );
            strace!("flush.import.end imported={:?}", imported);
            if let Some(import_id) = imported {
                strace!("flush.flip_to.begin import={}", import_id);
                // Bind the flip result to a `let` so the `RefMut` is dropped at the end of this
                // statement. Holding it as a `match` scrutinee keeps the borrow alive across the
                // arms, and the error arm below borrows `display` again to release the import.
                let flip_result = if let Some(geometry) = resource.native_geometry {
                    display.borrow_mut().flip_to_geometry(surface_id, import_id, geometry)
                } else {
                    display.borrow_mut().flip_to(surface_id, import_id, None, None, None)
                };
                match flip_result {
                    Ok(_) => {
                        strace!("flush.flip_to.end");
                        *direct_flip_accepted = true;
                        return Ok(OkNoData);
                    }
                    // A flip can fail while SurfaceFlinger replaces the producer or while the
                    // backing pool is still being established. Release the import and retry after
                    // a short backoff; permanently pinning the resource to CPU here prevents
                    // recovery and leaves continuous rendering at readback speed.
                    Err(e) => {
                        error!(
                            "flip_to failed; releasing display import for retry: {:#}",
                            e
                        );
                        strace!("flush.flip_to.fail");
                        resource.transition_display_import(
                            &mut display.borrow_mut(),
                            DisplayImportState::Unknown,
                        );
                        resource.display_import_retry_frames = 1;
                    }
                }
            }
        }
        if resource.shared_ahb.is_some() {
            // Native mode is an explicit negotiated contract. Neither a
            // failed direct scanout nor an unsupported native cursor may
            // enter any of the copying paths below. A scanout whose direct
            // flip was refused (no Android surface while the native display
            // is closed) drops the frame: no reader was taken, so the guest
            // may reuse the buffer, and the import is retried next present.
            if matches!(self.scanout_type, SurfaceType::Scanout) {
                return Ok(OkNoData);
            }
            return Err(ErrUnspec);
        }

        // Guest/pre-alloc pool scanout: read the composited frame straight from the pool
        // memory into the display framebuffer. virgl can't transfer_read/export a guest-memory
        // blob for display (it returns EINVAL), so bypass rutabaga entirely for these resources.
        if resource.pool_scanout_iovecs.is_some() {
            note_flush_route("pool: direct read from guest pool memory");
            let packed_stride = self.width as usize * 4;
            let (src_stride, src_offset) = match resource.scanout_data {
                Some(d) => (d.strides[0] as usize, d.offsets[0] as usize),
                None => (packed_stride, 0),
            };
            let mut display = display.borrow_mut();
            if display.next_buffer_in_use(surface_id) {
                note_flush_route("pool: display buffer busy, frame dropped");
                return Ok(OkNoData);
            }
            // Gather the (possibly fragmented) pool run segments into a contiguous staging buffer.
            let segs = resource.pool_scanout_iovecs.as_ref().unwrap();
            let total: usize = segs.iter().map(|&(_, l)| l).sum();
            if self.flush_staging.len() < total {
                self.flush_staging.resize(total, 0);
            }
            // The rows we are about to read must exist in the gathered segments: src_stride and
            // src_offset come from the guest's SET_SCANOUT_BLOB, and a short blob would otherwise
            // walk off the end of the staging buffer below.
            let last_row_end = (self.height as usize)
                .checked_sub(1)
                .and_then(|rows| rows.checked_mul(src_stride))
                .and_then(|span| span.checked_add(src_offset))
                .and_then(|start| start.checked_add(packed_stride));
            match last_row_end {
                Some(end) if src_stride >= packed_stride && end <= total => {}
                _ => {
                    error!(
                        "pool scanout res={} invalid stride={} row={} or extent={:?} > {}",
                        resource.resource_id, src_stride, packed_stride, last_row_end, total
                    );
                    // No framebuffer was locked here. Posting an uninitialized next buffer
                    // would replace the last valid frame with stale or partially drawn pixels.
                    return Err(ErrUnspec);
                }
            }
            let mut off = 0usize;
            for &(ptr, len) in segs {
                // SAFETY: (ptr, len) is a subrange of the VM-lifetime pool memory, validated when
                // the blob was created (all entries were in-bounds of the pool).
                let src = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
                self.flush_staging[off..off + len].copy_from_slice(src);
                off += len;
            }
            // Whether the pool actually holds a frame. `transfer_read` has had this probe for a
            // while and reports colour, but that is a different branch on a different resource --
            // nothing has ever looked at the bytes this branch copies, so "the host can read the
            // guest pool" and "the guest pool contains the composited frame" were never
            // distinguished. Count colour channels only: XRGB carries 0xff in every fourth byte.
            self.pool_probe_counter = self.pool_probe_counter.wrapping_add(1);
            // Behind the switch, and the scan with it: this ran on the display path and put a
            // line in the log several times a second on an idle desktop, which is where anyone
            // looking for a real message has to find it. GFXSTREAM_DIAG=1 brings it back.
            // Always expose the first three pool samples.  This is intentionally bounded: it
            // makes a black-screen boot diagnosable even when the production process has no
            // GFXSTREAM_DIAG environment, without turning an idle desktop into a log source.
            if self.pool_probe_counter <= 3
                || (gpu_diag_enabled() && self.pool_probe_counter % 64 == 0)
            {
                // Read the RAW guest bytes (RGBX) before the R<->B swizzle below.
                let staging = &self.flush_staging[..total];
                let probe = &staging[src_offset.min(staging.len())..];
                let probe = &probe[..4096.min(probe.len())];
                let rgb_nz = probe
                    .chunks_exact(4)
                    .flat_map(|px| &px[..3])
                    .filter(|b| **b != 0)
                    .count();
                let head: Vec<String> = probe[..16.min(probe.len())]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                // fb_stride is gone from this line: the destination is not fetched here any more,
                // and locking a window buffer to put a number in a diagnostic would be a worse
                // trade than losing the number.
                base::warn!(
                    "POOL-SCANOUT#{} res={} {}x{} src_stride={} src_off={} total={} segs={} rgb_nonzero={} head=[{}]",
                    self.pool_probe_counter,
                    resource.resource_id,
                    self.width,
                    self.height,
                    src_stride,
                    src_offset,
                    total,
                    segs.len(),
                    rgb_nz,
                    head.join(" "),
                );
            }
            // Preserve the bytes exactly as the guest produced them. The source fourcc and the
            // sink framebuffer's fourcc meet in present_frame, which performs any required
            // channel conversion at the display edge.
            let frame = ScanoutFrame {
                bytes: &self.flush_staging[src_offset.min(total)..total],
                stride: src_stride as u32,
                width: self.width,
                height: self.height,
                fourcc: readback_fourcc(
                    self.scanout_type,
                    resource.format_fourcc,
                    None,
                    resource.scanout_data.map(|data| data.drm_format.0),
                ),
                damage: Damage::Full,
            };
            if matches!(
                display.present_frame(surface_id, &frame),
                PresentOutcome::NoFramebuffer
            ) {
                note_flush_route("pool: no framebuffer for the surface");
                return Err(ErrUnspec);
            }
            return Ok(OkNoData);
        }

        // Blob-backed scanout colorbuffer (gfxstream host-visible / pre-alloc pool / udmabuf under
        // `udmabuf=true`): these have a valid exported LINEAR dmabuf but NO Resource3DInfo, so both
        // the zero-copy display import (unsupported by VNC) and rutabaga.transfer_read() fail,
        // leaving the frame black. mmap the exported dmabuf once (it aliases the host colorbuffer
        // the GPU composited into) and copy its LINEAR rows into the display framebuffer.
        // A mapped colorbuffer is only worth reading if something keeps it current. gfxstream
        // renders into a tiled VkImage and the exported dmabuf is a separate linear copy, so if
        // nothing asks for a readback the mapping stays at whatever it held when it was made --
        // which looks exactly like a frozen display. GPU_SCANOUT_FORCE_TRANSFER=1 skips the
        // mapping entirely and takes the transfer_read path, which does ask, so the two can be
        // compared on one build instead of two.
        if resource.scanout_data.is_some() && !force_transfer_read() {
            strace!("flush.blob.branch res={}", resource.resource_id);
            let queryable = rutabaga.query(resource.resource_id).is_ok();
            if resource.scanout_blob_map.is_none() && !queryable {
                strace!("flush.blob.export.begin res={}", resource.resource_id);
                let exported = rutabaga.export_blob(resource.resource_id);
                strace!("flush.blob.export.end ok={}", exported.is_ok());
                // The error text distinguishes the cases that matter here without pulling in
                // RutabagaError, which is only imported on Windows: "invalid rutabaga handle" is
                // gfxstream reporting success with fd -1, anything else is the export itself
                // failing. One line per distinct message, so this cannot run away.
                match &exported {
                    Ok(_) => note_flush_route("blob: export ok"),
                    Err(e) => note_flush_route(&format!("blob: export failed: {e}")),
                }
                if let Ok(handle) = exported {
                    let desc = to_safe_descriptor(handle.os_handle);
                    let data = resource.scanout_data.unwrap();
                    let map_size =
                        data.offsets[0] as usize + data.strides[0] as usize * data.height as usize;
                    // A pool-resident blob exports the whole pool's memfd, not a descriptor for
                    // the buffer: where the buffer actually lives is the pool offset. Mapping from
                    // zero therefore reads whatever is at the start of the pool, which is right
                    // exactly once -- for the first blob allocated, at offset zero -- and wrong
                    // for every buffer after it. That is what a compositor cycling through
                    // buffers looks like: the first composited frame appears and the display then
                    // never changes again, with no error anywhere, because the copy keeps
                    // succeeding against the buffer that is no longer being drawn into.
                    let pool_offset = rutabaga.resource_pool_offset(resource.resource_id);
                    strace!(
                        "flush.blob.mmap.begin size={} pool_offset={:?}",
                        map_size,
                        pool_offset
                    );
                    note_flush_route(match pool_offset {
                        Some(_) => "blob: mapping at a pool offset",
                        None => "blob: mapping a whole descriptor",
                    });
                    let mut builder = MemoryMappingBuilder::new(map_size).from_descriptor(&desc);
                    if let Some(off) = pool_offset {
                        builder = builder.offset(off);
                    }
                    let mapped = builder.build();
                    strace!("flush.blob.mmap.end ok={}", mapped.is_ok());
                    if let Ok(m) = mapped {
                        resource.scanout_blob_map = Some(m);
                    }
                }
            }
            if resource.scanout_blob_map.is_none() && queryable {
                // rutabaga has Resource3DInfo for this one, so the blob mmap is skipped and the
                // transfer_read path below is supposed to handle it.
                note_flush_route("blob: skipped, resource is 3D-queryable");
            }
            if let Some(ref m) = resource.scanout_blob_map {
                note_flush_route("blob: copying from the mapped colorbuffer");
                let data = resource.scanout_data.unwrap();
                let src_stride = data.strides[0] as usize;
                let src_offset = data.offsets[0] as usize;
                let transfer_fourcc = readback_fourcc(
                    self.scanout_type,
                    resource.format_fourcc,
                    resource.format_fourcc.is_none().then(|| {
                        rutabaga
                            .query(resource.resource_id)
                            .ok()
                            .map(|query| query.drm_fourcc)
                    }).flatten(),
                    resource.scanout_data.map(|data| data.drm_format.0),
                );
                let mut display = display.borrow_mut();
                if display.next_buffer_in_use(surface_id) {
                    return Ok(OkNoData);
                }
                let fb = display
                    .framebuffer_region(surface_id, 0, 0, self.width, self.height)
                    .ok_or(ErrUnspec)?;
                // SAFETY: `m` maps at least `map_size` bytes of the exported dmabuf; we read within.
                let src = unsafe { std::slice::from_raw_parts(m.as_ptr() as *const u8, m.size()) };
                strace!(
                    "flush.blob.copy.begin src_len={} src_stride={} src_off={} rows={}",
                    src.len(),
                    src_stride,
                    src_offset,
                    self.height,
                );
                let source_size = src_stride
                    .checked_mul(self.height as usize)
                    .and_then(|size| src_offset.checked_add(size));
                let copy_result = if source_size.is_some_and(|end| end <= src.len()) {
                    fb.copy_from_frame(&ScanoutFrame {
                        bytes: &src[src_offset..],
                        stride: src_stride as u32,
                        width: self.width,
                        height: self.height,
                        fourcc: transfer_fourcc,
                        damage: Damage::Full,
                    });
                    Ok(OkNoData)
                } else {
                    Err(ErrUnspec)
                };
                strace!("flush.blob.copy.end");
                // Always release the locked window buffer, even when the copy failed above.
                display.flip(surface_id);
                strace!("flush.blob.flip.end");
                return copy_result;
            }
        }

        // Import failed, fall back to a copy.
        strace!("flush.transfer_read.branch res={}", resource.resource_id);
        note_flush_route("transfer_read: rutabaga readback into the framebuffer");
        // Legacy renderer export queries may return RGBA even for a BGRA resource.
        // The creation format describes transfer_read bytes; blob metadata describes a view.
        let queried_fourcc = resource.format_fourcc.is_none().then(|| {
            rutabaga.query(resource.resource_id).ok().map(|query| query.drm_fourcc)
        }).flatten();
        let transfer_fourcc = readback_fourcc(
            self.scanout_type,
            resource.format_fourcc,
            queried_fourcc,
            resource.scanout_data.map(|data| data.drm_format.0),
        );
        let mut display = display.borrow_mut();

        // Prevent overwriting a buffer that is currently being used by the compositor.
        if display.next_buffer_in_use(surface_id) {
            return Ok(OkNoData);
        }

        let fb = display
            .framebuffer_region(surface_id, 0, 0, self.width, self.height)
            .ok_or(ErrUnspec)?;

        // Everything from here to the flip runs with the window buffer LOCKED
        // (framebuffer_region above). A readback error used to `?`-return past the flip and leave
        // the ANativeWindow locked, after which every later lock failed ("Failed to lock window")
        // and the display was dead until the VM was closed -- seen on every stock (unprovisioned)
        // guest the moment KDE started (transfer_read -> ComponentError(-22)). Do the readback in
        // a closure and release the buffer on both paths.
        let readback: VirtioGpuResult = (|| {
            let packed_stride = self.width as usize * 4;
            let fb_stride = fb.stride() as usize;
            // The Android lock buffer is RGBA (AB24), while legacy guest scanout and
            // cursor resources are commonly BGRX/BGRA (XR24/AR24). A packed row
            // is safe to read directly only when the byte layouts agree; otherwise
            // stage it so copy_from_frame performs the single R/B conversion.
            if fb_stride == packed_stride && fb.can_copy_direct_from(transfer_fourcc) {
                let mut transfer = Transfer3D::new_2d(0, 0, self.width, self.height, 0);
                transfer.stride = fb.stride();
                let fb_slice = fb.as_volatile_slice();
                let buf = IoSliceMut::new(
                    // SAFETY: trivially safe
                    unsafe {
                        std::slice::from_raw_parts_mut(fb_slice.as_mut_ptr(), fb_slice.size())
                    },
                );
                rutabaga.transfer_read(0, resource.resource_id, transfer, Some(buf))?;
                // Whether the readback produced anything, every 64th frame: a black display can mean
                // the copy went to the wrong place or that these bytes were zero to begin with, and
                // nothing else distinguishes the two.
                self.flush_probe_counter = self.flush_probe_counter.wrapping_add(1);
                if self.flush_probe_counter % 64 == 1 {
                    let probe = unsafe {
                        std::slice::from_raw_parts(
                            fb_slice.as_mut_ptr() as *const u8,
                            4096.min(fb_slice.size()),
                        )
                    };
                    // Count only the color channels: XRGB frames carry 0xff in every fourth byte,
                    // which made an all-black frame read as "25% nonzero" and pass for content.
                    let rgb_nz = probe
                        .chunks_exact(4)
                        .flat_map(|px| &px[..3])
                        .filter(|b| **b != 0)
                        .count();
                    let head: Vec<String> = probe[..16.min(probe.len())]
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    strace!(
                        "flush.transfer_read.probe res={} rgb_nonzero={} head=[{}]",
                        resource.resource_id,
                        rgb_nz,
                        head.join(" ")
                    );
                    if rgb_nz == 0 {
                        note_flush_route("transfer_read: readback is black");
                    } else {
                        note_flush_route("transfer_read: readback has color");
                    }
                }
            } else {
                // The window buffer rows are padded (gralloc stride alignment), and the readback
                // backend writes tightly-packed rows no matter what Transfer3D::stride says (observed
                // with gfxstream at widths whose row size isn't aligned, e.g. 1440x900) -- every row
                // lands progressively shifted and the image smears. Read into a packed staging buffer
                // and re-stride into the window buffer by row.
                let mut transfer = Transfer3D::new_2d(0, 0, self.width, self.height, 0);
                transfer.stride = packed_stride as u32;
                let size = packed_stride * self.height as usize;
                if self.flush_staging.len() < size {
                    self.flush_staging.resize(size, 0);
                }
                let staging = &mut self.flush_staging[..size];
                rutabaga.transfer_read(
                    0,
                    resource.resource_id,
                    transfer,
                    Some(IoSliceMut::new(staging)),
                )?;
                probe_transfer_read(resource.resource_id, &mut self.flush_probe_counter, staging);
                fb.copy_from_frame(&ScanoutFrame {
                    bytes: staging,
                    stride: packed_stride as u32,
                    width: self.width,
                    height: self.height,
                    fourcc: transfer_fourcc,
                    damage: Damage::Full,
                });
            }

            Ok(OkNoData)
        })();
        strace!("flush.transfer_read.copy.end");
        display.flip(surface_id);
        strace!("flush.transfer_read.flip.end");
        readback
    }

    fn import_resource_to_display(
        display: &Rc<RefCell<GpuDisplay>>,
        surface_id: u32,
        resource: &mut VirtioGpuResource,
        rutabaga: &mut Rutabaga,
    ) -> Option<u32> {
        let consumer_generation = display.borrow().consumer_generation();
        match resource.display_import_state {
            DisplayImportState::Imported {
                import_id,
                surface_id: import_surface_id,
            } if import_surface_id == surface_id => {
                return Some(import_id);
            }
            DisplayImportState::Imported { .. } => {
                resource.transition_display_import(
                    &mut display.borrow_mut(),
                    DisplayImportState::Unknown,
                );
            }
            DisplayImportState::CpuFallback { .. } => {}
            DisplayImportState::Unknown => {}
        }
        if !display_import_allowed_for_generation(
            &mut resource.display_import_state,
            consumer_generation,
        ) {
            return None;
        }

        if resource.display_import_retry_frames != 0 {
            resource.display_import_retry_frames -= 1;
            return None;
        }

        if !display.borrow_mut().is_dmabuf_import_supported() {
            note_no_import("display backend has no dmabuf import");
            resource.display_import_state = DisplayImportState::CpuFallback {
                consumer_generation,
            };
            return None;
        }

        // Import failure can be transient: gfxstream may expose the resource before its pool
        // dmabuf is available, or the Android Surface may be between generations. Keep the
        // resource retryable, but back off so a permanently unsupported resource does not pay an
        // export/query attempt on every frame.
        let imported =
            Self::try_import_resource_to_display(display, surface_id, resource, rutabaga);
        if imported.is_none() {
            resource.display_import_state = DisplayImportState::Unknown;
            resource.display_import_retry_frames = DISPLAY_IMPORT_RETRY_FRAMES;
        } else {
            resource.display_import_retry_frames = 0;
        }
        imported
    }

    fn try_import_resource_to_display(
        display: &Rc<RefCell<GpuDisplay>>,
        surface_id: u32,
        resource: &mut VirtioGpuResource,
        rutabaga: &mut Rutabaga,
    ) -> Option<u32> {
        // Native-display blobs already contain the exact gralloc allocation
        // that the Android SurfaceControl presenter owns. Do not export or
        // invoke the Vulkan blit path for them: any such fallback would turn a
        // requested zero-copy resource into a different allocation. A failed
        // direct import is retryable only through the same direct variant and
        // is ultimately reported as a display failure by the caller.
        if let Some(allocation) = resource.shared_ahb.as_ref() {
            let import_result = display.borrow_mut().import_resource(
                surface_id,
                DisplayExternalResourceImport::SharedAhb {
                    allocation: allocation.as_ref(),
                },
            );
            match import_result {
                Ok(import_id) => {
                    let description = allocation.description();
                    base::info!(
                        "NATIVE-AHB: direct display import res={} buffer_id={} {}x{} stride={}",
                        resource.resource_id,
                        description.buffer_id,
                        description.width,
                        description.height,
                        description.plane_stride,
                    );
                    resource.display_import_state = DisplayImportState::Imported {
                        import_id,
                        surface_id,
                    };
                    return Some(import_id);
                }
                Err(error) => {
                    base::error!(
                        "NATIVE-AHB: direct display import rejected res={}: {error:#}",
                        resource.resource_id
                    );
                    return None;
                }
            }
        }

        // Guest-pool scanout fast path: we already hold a linear udmabuf over exactly this blob's
        // pool bytes (duped in resource_create_blob). Import it directly. The rutabaga export below
        // cannot hand a guest-alloc blob's dmabuf back on the drm2kgsl/virgl route ("invalid
        // rutabaga handle"), so without this the frame falls to a per-frame CPU copy via
        // pool_scanout_iovecs. Requires SET_SCANOUT_BLOB geometry (scanout_data) to describe it.
        if resource.pool_scanout_dmabuf.is_some() {
            if let Some(data) = resource.scanout_data {
                let width = data.width;
                let height = data.height;
                let format: u32 = data.drm_format.into();
                let stride = data.strides[0];
                let source_offset = data.offsets[0];
                let min_stride = width.checked_mul(4);
                let image_size = u64::from(stride).checked_mul(u64::from(height));
                let image_end = image_size.and_then(|s| u64::from(source_offset).checked_add(s));
                // The udmabuf is a window over exactly this blob, so byte zero is the image start.
                let linear_layout_verified = source_offset == 0
                    && min_stride.is_some_and(|m| stride >= m)
                    && image_end.is_some_and(|end| end <= resource.size)
                    && is_single_plane_8888_rgb(format);
                // Scope the &-borrow of pool_scanout_dmabuf so the resource is free to mutate after.
                let import_result = {
                    let dmabuf = resource.pool_scanout_dmabuf.as_ref().unwrap();
                    display.borrow_mut().import_resource(
                        surface_id,
                        DisplayExternalResourceImport::Dmabuf {
                            descriptor: dmabuf,
                            offset: 0,
                            stride,
                            modifiers: DRM_FORMAT_MOD_LINEAR,
                            linear_layout_verified,
                            width,
                            height,
                            fourcc: format,
                        },
                    )
                };
                match import_result {
                    Ok(import_id) => {
                        // One line per process confirms the accelerated path engaged; the
                        // per-resource detail stays at debug so the log is not spammed as the
                        // compositor cycles scanout buffers.
                        static ENGAGED: std::sync::atomic::AtomicBool =
                            std::sync::atomic::AtomicBool::new(false);
                        if !ENGAGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            base::warn!(
                                "pool-scanout udmabuf import engaged (drm2kgsl 1-gpu-copy): \
                                 res={} {}x{} fourcc={:#x} stride={}",
                                resource.resource_id,
                                width,
                                height,
                                format,
                                stride,
                            );
                        } else {
                            base::debug!(
                                "pool-scanout udmabuf import res={} {}x{} fourcc={:#x} stride={} linear_verified={}",
                                resource.resource_id, width, height, format, stride, linear_layout_verified,
                            );
                        }
                        resource.display_import_state = DisplayImportState::Imported {
                            import_id,
                            surface_id,
                        };
                        return Some(import_id);
                    }
                    Err(e) => {
                        note_no_import(&format!(
                            "pool udmabuf import refused {width}x{height} fourcc={format:#x} stride={stride}: {e:#}"
                        ));
                        // fall through to the rutabaga export path below
                    }
                }
            }
        }

        // Virgl's normal export for a pool/arena-backed resource is a shared-memory fd covering
        // the WHOLE pool, which must not be handed to the display. The display-only export
        // builds a UDMABUF window over just this resource's range and leaves the guest export
        // contract untouched. gfxstream has no such export, so it falls back to export_blob.
        let display_export = rutabaga.export_display_blob(resource.resource_id);
        let display_exported = display_export.is_ok();
        let exported = match display_export.or_else(|_| rutabaga.export_blob(resource.resource_id))
        {
            Ok(handle) => handle,
            Err(e) => {
                note_no_import(&format!("export_blob failed: {e:#}"));
                return None;
            }
        };
        let handle_type = exported.handle_type;
        // Pool-resident gfxstream blobs export as MEM_POOL: a dup of the pool memfd, not a
        // dmabuf. The display backend cannot import one, and those resources reach the screen
        // through pool_scanout_iovecs instead.
        if handle_type != RUTABAGA_HANDLE_TYPE_MEM_DMABUF {
            note_no_import(&format!(
                "exported handle type {handle_type:#x} is not a dmabuf"
            ));
            return None;
        }
        let dmabuf = to_safe_descriptor(exported.os_handle);
        // gfxstream blob-backed scanout colorbuffers (host-visible / pre-alloc pool / udmabuf) have
        // a valid exported LINEAR dmabuf but no Resource3DInfo, so rutabaga.query() returns
        // "no 3d info available". Don't treat that as fatal: when the guest supplied scanout
        // geometry via SET_SCANOUT_BLOB (resource.scanout_data), import the dmabuf directly using
        // that geometry with a LINEAR modifier. Only require the 3d query when there is no
        // scanout_data (plain SET_SCANOUT path).
        let query_opt = rutabaga.query(resource.resource_id).ok();

        let (width, height, format, stride, source_offset, modifier) = match resource.scanout_data {
            Some(data) => (
                data.width,
                data.height,
                data.drm_format.into(),
                data.strides[0],
                data.offsets[0],
                // These blobs are converted to LINEAR by gfxstream; use the query modifier when
                // available, else DRM_FORMAT_MOD_LINEAR (0).
                query_opt
                    .as_ref()
                    .map(|q| q.modifier)
                    .unwrap_or(DRM_FORMAT_MOD_LINEAR),
            ),
            None => match query_opt {
                Some(ref query) => (
                    resource.width,
                    resource.height,
                    imported_resource_fourcc(resource.format_fourcc, query.drm_fourcc),
                    query.strides[0],
                    query.offsets[0],
                    query.modifier,
                ),
                None => {
                    note_no_import("no scanout geometry and no 3d query");
                    return None;
                }
            },
        };
        // The display-only UDMABUF is a window over exactly this resource, so byte zero of the
        // new fd is already the start of the image.
        let offset = if display_exported { 0 } else { source_offset };
        let min_stride = width.checked_mul(4);
        let image_size = u64::from(stride).checked_mul(u64::from(height));
        let image_end = image_size.and_then(|size| u64::from(source_offset).checked_add(size));
        // Tell the backend when stride and offset fully describe the buffer, so it can blit
        // without a modifier it would otherwise have to distrust. Everything here has to hold:
        // a window export starting at byte zero, a stride that covers the row, an image that
        // fits inside the resource, single-plane 8888 RGB, and a modifier that is either LINEAR
        // or absent.
        let linear_layout_verified = display_exported
            && source_offset == 0
            && min_stride.is_some_and(|minimum| stride >= minimum)
            && image_end.is_some_and(|end| end <= resource.size)
            && is_single_plane_8888_rgb(format)
            && matches!(modifier, DRM_FORMAT_MOD_INVALID | DRM_FORMAT_MOD_LINEAR);

        strace!(
            "import res={} handle_type={:#x} display_export={} linear_verified={} \
             source_offset={:#x} import_offset={:#x} stride={} modifier={:#x} {}x{} fourcc={:#x}",
            resource.resource_id,
            handle_type,
            display_exported,
            linear_layout_verified,
            source_offset,
            offset,
            stride,
            modifier,
            width,
            height,
            format,
        );

        let import_id = match display.borrow_mut().import_resource(
            surface_id,
            DisplayExternalResourceImport::Dmabuf {
                descriptor: &dmabuf,
                offset,
                stride,
                modifiers: modifier,
                linear_layout_verified,
                width,
                height,
                fourcc: format,
            },
        ) {
            Ok(id) => id,
            Err(e) => {
                note_no_import(&format!(
                    "display backend refused dmabuf {width}x{height} \
                     fourcc={format:#x} stride={stride} modifier={modifier:#x}: {e:#}"
                ));
                return None;
            }
        };
        resource.display_import_state = DisplayImportState::Imported {
            import_id,
            surface_id,
        };
        Some(import_id)
    }
}

/// Handles functionality related to displays, input events and hypervisor memory management.
pub struct VirtioGpu {
    native_blt_outputs: native_blt_output::NativeBltOutputs,
    #[cfg(test)]
    pub(super) native_blt_test_submits: u64,
    #[cfg(test)]
    pub(super) native_blt_test_poll_hook: Option<Box<dyn Fn()>>,
    display: Rc<RefCell<GpuDisplay>>,
    scanouts: Map<u32, VirtioGpuScanout>,
    scanouts_updated: Arc<AtomicBool>,
    cursor_scanout: VirtioGpuScanout,
    mapper: Arc<Mutex<Option<Box<dyn SharedMemoryMapper>>>>,
    // Keep a clone of the active guest memory so a device reset can release any
    // growable-pool grants held by guest-backed blobs after the renderer drops
    // its resources.  GuestMemory is Arc-backed, so this does not duplicate RAM.
    guest_memory: Option<GuestMemory>,
    rutabaga: Rutabaga,
    resources: Map<u32, VirtioGpuResource>,
    external_blob: bool,
    fixed_blob_mapping: bool,
    udmabuf_driver: Option<UdmabufDriver>,
    snapshot_scratch_directory: Option<PathBuf>,
    deferred_snapshot_load: Option<VirtioGpuSnapshot>,
    /// Every display reader started by the current command, including partial failures.
    /// The frontend takes these together and refuses snapshots until they complete.
    pending_flip_fences: Vec<PendingDisplayFence>,
    /// Import retry delays belong to the actual display consumer incarnation.
    native_ahb_consumer_generation: u64,
    native_geometry_reset_generation: u64,
    native_geometry_native_only: bool,
    native_profile_prepared: bool,
    /// Bounded ordinary-present diagnostics after a consumer transition.
    native_ahb_generation_trace_remaining: u8,
    /// Native AHB holders detached by an early RESOURCE_UNREF.  The renderer
    /// resource may be gone, but SurfaceControl can still hold the raw token
    /// until the corresponding release event fires.
    deferred_shared_ahb: Map<u32, Box<dyn HostSharedAllocation>>,
    /// Resource ids whose native holder must move to `deferred_shared_ahb`
    /// after the renderer unref succeeds. Keeping this intent separate makes
    /// an unref failure retryable without losing the authentic holder.
    deferred_native_ahb_ids: Set<u32>,
    /// The guest has a scanout bound to a resource, i.e. it intends to display through this
    /// device. Set by SET_SCANOUT, cleared when the guest unbinds it or resets the device.
    guest_scanout_bound: bool,
    /// When the guest last actually presented (RESOURCE_FLUSH on a scanout resource).
    last_guest_present: Option<Instant>,
    /// A guest that bound a scanout and then went quiet for this long is treated as having
    /// stopped displaying, so another source (`ExternalScanout`) may take over. Long enough that
    /// an idle desktop -- which still presents its blinking cursor every second or so -- never
    /// crosses it.
    guest_idle_grace: Duration,
    /// An external source has painted since the guest last did.
    external_had_display: bool,
}

/// First takeover: the guest bound a scanout but has shown nothing for this long.
const GUEST_IDLE_GRACE: Duration = Duration::from_secs(5);
/// After the guest has taken the display back from an external source once, be much more
/// reluctant to hand it over again -- that pattern is a slow guest, not a dead one, and swapping
/// back and forth is worse than being late.
const GUEST_IDLE_GRACE_AFTER_RECLAIM: Duration = Duration::from_secs(30);

// Only the 2D mode is supported. Notes on `VirtioGpu` fields:
//
//   * display: re-initialized from scratch using the scanout snapshots
//   * scanouts: snapshot'd
//   * scanouts_updated: snapshot'd
//   * cursor_scanout: snapshot'd
//   * mapper: not needed for 2d mode
//   * rutabaga: re-initialized from scatch using the resource snapshots
//   * resources: snapshot'd
//   * external_blob: not needed for 2d mode
//   * udmabuf_driver: not needed for 2d mode
#[derive(Serialize, Deserialize)]
pub struct VirtioGpuSnapshot {
    scanouts: Map<u32, VirtioGpuScanoutSnapshot>,
    scanouts_updated: bool,
    cursor_scanout: VirtioGpuScanoutSnapshot,
    rutabaga: DirectorySnapshot,
    resources: Map<u32, VirtioGpuResourceSnapshot>,
}

#[derive(Serialize, Deserialize)]
struct RutabagaResourceSnapshotSerializable {
    resource_id: u32,

    width: u32,
    height: u32,
    host_mem_size: usize,

    backing_iovecs: Option<Vec<(GuestAddress, usize)>>,
    component_mask: u8,
    size: u64,
}

fn sglist_to_rutabaga_iovecs(
    vecs: &[(GuestAddress, usize)],
    mem: &GuestMemory,
) -> Result<Vec<RutabagaIovec>, ()> {
    let mut rutabaga_iovecs: Vec<RutabagaIovec> = Vec::with_capacity(vecs.len());
    for &(addr, len) in vecs {
        let slice = mem.get_slice_at_addr(addr, len).map_err(|_| ())?;
        rutabaga_iovecs.push(RutabagaIovec {
            base: slice.as_mut_ptr() as *mut c_void,
            len,
        });
    }
    Ok(rutabaga_iovecs)
}

/// Bound a guest blob's scatter/gather list to its declared size. A final SG entry
/// may cover more guest memory than this resource owns; exporting that tail would
/// expose a neighbouring allocation through the display dma-buf.
fn guest_blob_iovecs(
    vecs: &[(GuestAddress, usize)],
    size: u64,
) -> Result<Vec<(GuestAddress, usize)>, GpuResponse> {
    let mut remaining = usize::try_from(size).map_err(|_| ErrInvalidParameter)?;
    if remaining == 0 {
        return Err(ErrInvalidParameter);
    }
    let mut bounded = Vec::new();
    for &(address, length) in vecs {
        let used = length.min(remaining);
        if used == 0 || address.offset().checked_add(used as u64).is_none() {
            return Err(ErrInvalidParameter);
        }
        bounded.push((address, used));
        remaining -= used;
        if remaining == 0 {
            return Ok(bounded);
        }
    }
    Err(ErrInvalidParameter)
}

pub enum ProcessDisplayResult {
    Success,
    CloseRequested,
    Error(GpuDisplayError),
}

/// One switch for the per-operation gpu traces on this route, shared with gfxstream's host side so
/// that a single variable turns both halves on. Read once; a site that is off costs a load.
fn gpu_diag_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("GFXSTREAM_DIAG").map_or(false, |v| !v.is_empty() && v != "0")
    })
}

/// Master kill-switch for the pool-direct-read R<->B swap. The swap itself is applied per-frame
/// only when the scanout's declared fourcc is R-first (see the call site) -- a drm2kgsl desktop
/// scanout arrives RGBX (ABGR8888) and must land BGRX for the one-copy consumers, while fbcon's
/// XRGB8888 is already BGRX and is left alone. This returns whether the swap is permitted at all;
/// GPU_POOL_SCANOUT_NO_SWIZZLE=1 disables it globally for regression bisects.
fn pool_scanout_swizzle() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("GPU_POOL_SCANOUT_NO_SWIZZLE").map_or(true, |v| v.is_empty() || v == "0")
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DisplayCopyMode {
    /// Try zero-copy dmabuf import + flip first; fall back to CPU copy only on failure (default).
    Auto,
    /// Never import: always CPU-copy the scanout into a plain RGBA_8888 window buffer. For devices
    /// whose SurfaceFlinger cannot composite our guest-blob dmabuf (Skia-GL RenderEngine), where a
    /// zero-copy flip is accepted at the boundary but never reaches the screen.
    ForceCpu,
}

/// Host-side display path selector, set by the app from the device's compositing capability.
/// `GPU_DISPLAY_COPY_MODE=cpu` forces the CPU-copy path; `zero`/`auto`/unset keep the zero-copy
/// fast path (which the flip fence orders). Read once.
fn display_copy_mode() -> DisplayCopyMode {
    static MODE: std::sync::OnceLock<DisplayCopyMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("GPU_DISPLAY_COPY_MODE") {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "cpu" | "one-copy" | "onecopy" | "force-cpu" => {
                base::info!("GPU: display copy mode = force-cpu (zero-copy import disabled)");
                DisplayCopyMode::ForceCpu
            }
            _ => DisplayCopyMode::Auto,
        },
        Err(_) => DisplayCopyMode::Auto,
    })
}

impl VirtioGpu {
    /// Creates a new instance of the VirtioGpu state tracker.
    pub fn new(
        display: GpuDisplay,
        display_params: Vec<GpuDisplayParameters>,
        display_event: Arc<AtomicBool>,
        rutabaga: Rutabaga,
        mapper: Arc<Mutex<Option<Box<dyn SharedMemoryMapper>>>>,
        external_blob: bool,
        fixed_blob_mapping: bool,
        udmabuf: bool,
        snapshot_scratch_directory: Option<PathBuf>,
    ) -> Option<VirtioGpu> {
        let mut udmabuf_driver = None;
        if udmabuf {
            udmabuf_driver = Some(
                UdmabufDriver::new()
                    .map_err(|e| error!("failed to initialize udmabuf: {}", e))
                    .ok()?,
            );
        }

        let scanouts = display_params
            .iter()
            .enumerate()
            .map(|(display_index, display_param)| {
                (
                    display_index as u32,
                    VirtioGpuScanout::new_primary(display_index as u32, display_param.clone()),
                )
            })
            .collect::<Map<_, _>>();
        let cursor_scanout = VirtioGpuScanout::new_cursor();

        Some(VirtioGpu {
            native_blt_outputs: Default::default(),
            display: Rc::new(RefCell::new(display)),
            scanouts,
            scanouts_updated: display_event,
            cursor_scanout,
            mapper,
            guest_memory: None,
            rutabaga,
            #[cfg(test)]
            native_blt_test_submits: 0,
            #[cfg(test)]
            native_blt_test_poll_hook: None,
            resources: Default::default(),
            external_blob,
            fixed_blob_mapping,
            udmabuf_driver,
            deferred_snapshot_load: None,
            pending_flip_fences: Vec::new(),
            native_ahb_consumer_generation: 0,
            native_geometry_reset_generation: 1,
            native_geometry_native_only: false,
            native_profile_prepared: false,
            native_ahb_generation_trace_remaining: 0,
            deferred_shared_ahb: Map::new(),
            deferred_native_ahb_ids: Set::new(),
            guest_scanout_bound: false,
            last_guest_present: None,
            guest_idle_grace: GUEST_IDLE_GRACE,
            external_had_display: false,
            snapshot_scratch_directory,
        })
    }

    /// Imports the event device
    pub fn import_event_device(&mut self, event_device: EventDevice) -> VirtioGpuResult {
        let mut display = self.display.borrow_mut();
        let _event_device_id = display.import_event_device(event_device)?;
        Ok(OkNoData)
    }

    /// Gets a reference to the display passed into `new`.
    pub fn display(&mut self) -> &Rc<RefCell<GpuDisplay>> {
        &self.display
    }

    /// Gets the list of supported display resolutions as a slice of `(width, height, enabled)`
    /// tuples.
    pub fn display_info(&self) -> Vec<(u32, u32, bool)> {
        (0..VIRTIO_GPU_MAX_SCANOUTS)
            .map(|scanout_id| scanout_id as u32)
            .map(|scanout_id| {
                self.scanouts
                    .get(&scanout_id)
                    .map_or((0, 0, false), |scanout| {
                        (scanout.width, scanout.height, true)
                    })
            })
            .collect::<Vec<_>>()
    }

    // Connects new displays to the device.
    fn add_displays(&mut self, displays: Vec<DisplayParameters>) -> GpuControlResult {
        let requested_num_scanouts = self.scanouts.len() + displays.len();
        if requested_num_scanouts > VIRTIO_GPU_MAX_SCANOUTS {
            return GpuControlResult::TooManyDisplays {
                allowed: VIRTIO_GPU_MAX_SCANOUTS,
                requested: requested_num_scanouts,
            };
        }

        let mut available_scanout_ids = (0..VIRTIO_GPU_MAX_SCANOUTS)
            .map(|s| s as u32)
            .collect::<Set<u32>>();

        self.scanouts.keys().for_each(|scanout_id| {
            available_scanout_ids.remove(scanout_id);
        });

        for display_params in displays.into_iter() {
            let new_scanout_id = *available_scanout_ids.iter().next().unwrap();
            available_scanout_ids.remove(&new_scanout_id);

            self.scanouts.insert(
                new_scanout_id,
                VirtioGpuScanout::new_primary(new_scanout_id, display_params),
            );
        }

        self.scanouts_updated.store(true, Ordering::Relaxed);

        GpuControlResult::DisplaysUpdated
    }

    /// Returns the list of displays currently connected to the device.
    fn list_displays(&self) -> GpuControlResult {
        GpuControlResult::DisplayList {
            displays: self
                .scanouts
                .iter()
                .filter_map(|(scanout_id, scanout)| {
                    scanout
                        .display_params
                        .as_ref()
                        .cloned()
                        .map(|display_params| (*scanout_id, display_params))
                })
                .collect(),
        }
    }

    /// Removes the specified displays from the device.
    fn remove_displays(&mut self, display_ids: Vec<u32>) -> GpuControlResult {
        for display_id in display_ids {
            if let Some(mut scanout) = self.scanouts.remove(&display_id) {
                scanout.release_surface(&self.display);
            } else {
                return GpuControlResult::NoSuchDisplay { display_id };
            }
        }

        self.scanouts_updated.store(true, Ordering::Relaxed);
        GpuControlResult::DisplaysUpdated
    }

    fn set_display_mouse_mode(
        &mut self,
        display_id: u32,
        mouse_mode: MouseMode,
    ) -> GpuControlResult {
        match self.scanouts.get_mut(&display_id) {
            Some(scanout) => match scanout.set_mouse_mode(&self.display, mouse_mode) {
                Ok(_) => GpuControlResult::DisplayMouseModeSet,
                Err(e) => GpuControlResult::ErrString(e.to_string()),
            },
            None => GpuControlResult::NoSuchDisplay { display_id },
        }
    }

    /// Performs the given command to interact with or modify the device.
    pub fn process_gpu_control_command(&mut self, cmd: GpuControlCommand) -> GpuControlResult {
        match cmd {
            GpuControlCommand::AddDisplays { displays } => self.add_displays(displays),
            GpuControlCommand::ListDisplays => self.list_displays(),
            GpuControlCommand::RemoveDisplays { display_ids } => self.remove_displays(display_ids),
            GpuControlCommand::SetDisplayMouseMode {
                display_id,
                mouse_mode,
            } => self.set_display_mouse_mode(display_id, mouse_mode),
        }
    }

    /// Processes the internal `display` events and returns `true` if any display was closed.
    pub fn process_display(&mut self) -> ProcessDisplayResult {
        let mut display = self.display.borrow_mut();
        let result = display.dispatch_events();
        match result {
            Ok(_) => (),
            Err(e) => {
                error!("failed to dispatch events: {}", e);
                return ProcessDisplayResult::Error(e);
            }
        }

        for scanout in self.scanouts.values() {
            let close_requested = scanout
                .surface_id
                .map(|surface_id| display.close_requested(surface_id))
                .unwrap_or(false);

            if close_requested {
                return ProcessDisplayResult::CloseRequested;
            }
        }

        ProcessDisplayResult::Success
    }

    /// Sets the given resource id as the source of scanout to the display.
    pub fn set_scanout(
        &mut self,
        mut scanout_rect: virtio_gpu_rect,
        scanout_id: u32,
        resource_id: u32,
        scanout_data: Option<VirtioScanoutBlobData>,
    ) -> VirtioGpuResult {
        strace!(
            "set_scanout.enter scanout={} res={} rect={}x{}+{}+{} blob={:?}",
            scanout_id,
            resource_id,
            scanout_rect.width.to_native(),
            scanout_rect.height.to_native(),
            scanout_rect.x.to_native(),
            scanout_rect.y.to_native(),
            scanout_data.map(|d| (d.width, d.height, d.strides[0], d.offsets[0])),
        );
        if resource_id != 0 {
            let scanout = self.scanouts.get(&scanout_id).ok_or(ErrInvalidScanoutId)?;
            if !self.scanout_profile_current(scanout) { return Err(ErrInvalidParameter); }
            let resource = self.resources.get(&resource_id).ok_or(ErrInvalidResourceId)?;
            if self.native_geometry_native_only && resource.shared_ahb.is_none() {
                return Err(ErrInvalidParameter);
            }
            if let Some(geometry) = scanout.native_geometry {
                if resource.native_geometry != Some(geometry) || resource.shared_ahb.is_none()
                    || scanout_rect.x.to_native() != 0 || scanout_rect.y.to_native() != 0
                    || scanout_rect.width.to_native() != geometry.storage_width
                    || scanout_rect.height.to_native() != geometry.storage_height {
                    return Err(ErrInvalidParameter);
                }
                // Only the logical destination changes here. The allocation,
                // scanout_data, stride and source rectangle stay authentic.
                scanout_rect.width = geometry.logical_width.into();
                scanout_rect.height = geometry.logical_height.into();
            } else if resource.native_geometry.is_some() {
                return Err(ErrInvalidParameter);
            }
        }
        // Native AHB resources are only valid with the authenticated layout
        // returned by the host allocator. In particular, do not let a plain
        // SET_SCANOUT silently bypass the blob geometry contract.
        if resource_id != 0 {
            let resource = self
                .resources
                .get(&resource_id)
                .ok_or(ErrInvalidResourceId)?;
            if let Some(allocation) = resource.shared_ahb.as_ref() {
                let data = scanout_data.ok_or(ErrInvalidParameter)?;
                if !native_ahb_scanout_layout_is_valid(
                    allocation.description(),
                    data,
                    resource.size,
                ) {
                    error!(
                        "NATIVE-AHB: SET_SCANOUT_BLOB layout rejected res={} {}x{} stride={} offset={} fourcc={:#x}",
                        resource_id,
                        data.width,
                        data.height,
                        data.strides[0],
                        data.offsets[0],
                        u32::from(data.drm_format),
                    );
                    return Err(ErrInvalidParameter);
                }
            }
        }

        // The geometry in SET_SCANOUT_BLOB is guest-controlled and `flush` turns it into raw
        // pointer arithmetic over the resource's mapping. Reject anything that would read past
        // the resource here: a guest must not be able to fault the VMM (a Vulkan KMS client, for
        // instance, hands over whatever stride and offset its swapchain image happens to have).
        if let (Some(data), true) = (scanout_data, resource_id != 0) {
            let resource = self
                .resources
                .get(&resource_id)
                .ok_or(ErrInvalidResourceId)?;
            let bytes_needed = (data.height as u64)
                .checked_sub(1)
                .and_then(|rows| rows.checked_mul(data.strides[0] as u64))
                .and_then(|span| span.checked_add(data.offsets[0] as u64))
                .and_then(|start| start.checked_add((data.width as u64).checked_mul(4)?));
            let fits = match bytes_needed {
                Some(needed) => needed <= resource.size,
                None => false,
            };
            if data.width == 0
                || data.height == 0
                || (data.strides[0] as u64) < data.width as u64 * 4
                || !fits
            {
                error!(
                    "SET_SCANOUT_BLOB res={} rejects {}x{} stride={} offset={} against size={}",
                    resource_id,
                    data.width,
                    data.height,
                    data.strides[0],
                    data.offsets[0],
                    resource.size,
                );
                return Err(ErrUnspec);
            }
        }

        // Disabling a scanout takes down whatever was overlayed on it. Until now the cursor layer
        // only ever came down when the guest volunteered UPDATE_CURSOR with resource_id 0, which is
        // goodwill rather than a guarantee: a guest that shows a pointer and then simply stops
        // driving virtio-gpu (an OS handover to a driver that scans out some other way) left the
        // last cursor image floating over the frozen last frame, because releasing the surface only
        // drops crosvm's handle -- neither sink tears down what the viewer sees. Say it at the
        // device's own edge instead, while the surface still exists to carry the message, and in
        // the same two steps update_cursor's resource_id==0 arm uses.
        if resource_id == 0 && self.cursor_scanout.parent_scanout_id == Some(scanout_id) {
            self.cursor_scanout
                .set_cursor_visible(&self.display, false)?;
            self.update_scanout_resource(SurfaceType::Cursor, None, scanout_id, None, 0)?;
        }

        let r = self.update_scanout_resource(
            SurfaceType::Scanout,
            Some(scanout_rect),
            scanout_id,
            scanout_data,
            resource_id,
        );
        // Binding a resource to a scanout is the guest saying "I display through this device".
        // It is a state, not an event, which is what makes it a usable owner signal: it holds
        // while the guest is merely idle, and only a guest that unbinds (or resets) gives it up.
        if r.is_ok() {
            self.guest_scanout_bound = resource_id != 0;
            if scanout_id == 0 && resource_id == 0 {
                self.native_blt_outputs.clear_current();
            }
            if resource_id != 0 {
                self.last_guest_present = Some(Instant::now());
            }
        }
        strace!("set_scanout.exit ok={}", r.is_ok());
        r
    }

    /// Whether the guest is the one putting a picture on the display right now.
    ///
    /// True while it has a scanout bound and has presented within the grace period. A guest that
    /// never binds one (Windows: no virtio-gpu driver, it only writes the firmware framebuffer)
    /// is never the owner, so the simplefb bridge can have the display from the start.
    pub fn guest_owns_display(&self) -> bool {
        if !self.guest_scanout_bound {
            return false;
        }
        match self.last_guest_present {
            Some(t) => t.elapsed() < self.guest_idle_grace,
            None => true,
        }
    }

    /// Presents a frame that did not come from the guest's virtio-gpu driver -- the VMM's simplefb
    /// bridge. Does nothing while the guest owns the display.
    ///
    /// Reuses scanout 0's surface: there is only one Surface to draw on, and this is what keeps
    /// the two sources from fighting over it (they are both this thread).
    pub fn present_external(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        fourcc: u32,
        data: &[u8],
    ) -> VirtioGpuResult {
        if self.guest_owns_display() || self.native_geometry_native_only
            || self.native_blt_outputs.has_current() {
            return Ok(OkNoData);
        }
        let scanout = self.scanouts.get_mut(&0).ok_or(ErrInvalidScanoutId)?;
        if scanout.surface_id.is_none() {
            let rect = virtio_gpu_rect {
                x: Le32::from(0),
                y: Le32::from(0),
                width: Le32::from(width),
                height: Le32::from(height),
            };
            scanout.create_surface(&self.display, None, Some(rect))?;
        }
        let surface_id = match scanout.surface_id {
            Some(id) => id,
            None => return Err(ErrUnspec),
        };

        let mut display = self.display.borrow_mut();
        if display.next_buffer_in_use(surface_id) {
            // The compositor still holds the last buffer; dropping this frame is right -- the
            // bridge will offer another one in 33 ms.
            return Ok(OkNoData);
        }
        let copy_height = std::cmp::min(height, scanout.height);
        let fb = display
            .framebuffer_region(surface_id, 0, 0, scanout.width, copy_height)
            .ok_or(ErrUnspec)?;
        let source_size = (stride as usize)
            .checked_mul(copy_height as usize)
            .ok_or(ErrUnspec)?;
        if source_size > data.len() {
            display.flip(surface_id);
            return Err(ErrUnspec);
        }
        // The external producer is the simplefb framebuffer. Its FourCC comes
        // from the same DT format used to configure the guest, while the
        // Android framebuffer is AB24/RGBA_8888. Keep the conversion at this
        // producer-to-sink edge; a raw row copy exchanges red and blue for the
        // EDK2 logo and any legacy framebuffer that uses XR24/AR24.
        fb.copy_from_frame(&ScanoutFrame {
            bytes: &data[..source_size],
            stride,
            width: width.min(scanout.width),
            height: copy_height,
            fourcc,
            damage: Damage::Full,
        });
        display.flip(surface_id);
        drop(display);
        self.external_had_display = true;
        Ok(OkNoData)
    }

    /// If the resource is the scanout resource, flush it to the display.
    pub fn flush_resource(&mut self, resource_id: u32) -> VirtioGpuResult {
        if resource_id == 0 {
            return Ok(OkNoData);
        }
        if self.is_native_ahb_resource(resource_id) && !self.native_resource_geometry_current(resource_id) {
            return Err(ErrInvalidParameter);
        }
        strace!("flush_resource.enter res={}", resource_id);

        // Observe before choosing one resource: an attach may race ordinary
        // PRESENT before its refresh event is handled. Every native buffer's
        // old retry delay must expire, including the next replacement front.
        self.update_native_ahb_consumer_generation();

        #[cfg(windows)]
        match self.rutabaga.resource_flush(resource_id) {
            Ok(_) => return Ok(OkNoData),
            Err(RutabagaError::Unsupported) => {}
            Err(e) => return Err(ErrRutabaga(e)),
        }

        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(ErrInvalidResourceId)?;

        // `resource_id` has already been verified to be non-zero
        let resource_id = match NonZeroU32::new(resource_id) {
            Some(id) => Some(id),
            None => return Ok(OkNoData),
        };
        let pending_resource_id = resource_id.expect("non-zero resource id").get();

        for scanout in self.scanouts.values_mut() {
            if scanout.resource_id == resource_id {
                if self.external_had_display {
                    // The guest is presenting again after an external source had the display:
                    // give it back at once, but raise the bar for handing it over a second time.
                    // Swapping back and forth costs a surface reconfigure and a visible jump
                    // each way, so a slow guest must not be able to trigger it repeatedly.
                    self.external_had_display = false;
                    self.guest_idle_grace = GUEST_IDLE_GRACE_AFTER_RECLAIM;
                }
                self.last_guest_present = Some(Instant::now());
                let mut direct_flip_accepted = false;
                let result = scanout.flush(&self.display, resource, &mut self.rutabaga,
                                          &mut direct_flip_accepted);
                // A zero-copy flip may leave a completion fence on the surface: a sync_file that
                // signals when the display's async blit has finished READING the flipped buffer.
                // Park every reader for the frontend, which defers this RESOURCE_FLUSH until
                // all have fired -- that orders the guest's next render into this dmabuf against
                // the blit. The CPU-copy paths (VNC, CpuFallback) never reach flip_to and leave
                // this None, keeping their synchronous completion.
                if let Some(id) = scanout.surface_id {
                    if let Some(fence) = self.display.borrow_mut().take_flip_completion_fence(id) {
                        self.pending_flip_fences.push(PendingDisplayFence {
                            resource_id: pending_resource_id,
                            fence,
                        });
                    }
                }
                // A later failure must not discard readers already started by this command.
                result?;
                if direct_flip_accepted {
                    self.native_blt_outputs.clear_current();
                }
            }
        }
        if self.cursor_scanout.resource_id == resource_id {
            let result = self
                .cursor_scanout
                .flush(&self.display, resource, &mut self.rutabaga, &mut false);
            if let Some(id) = self.cursor_scanout.surface_id {
                if let Some(fence) = self.display.borrow_mut().take_flip_completion_fence(id) {
                    self.pending_flip_fences.push(PendingDisplayFence {
                        resource_id: pending_resource_id,
                        fence,
                    });
                }
            }
            result?;
        }

        strace!("flush_resource.exit res={:?}", resource_id);
        Ok(OkNoData)
    }

    /// Whether the resource owns an authentic host allocation.
    pub(crate) fn is_native_ahb_resource(&self, resource_id: u32) -> bool {
        self.resources.get(&resource_id).is_some_and(|resource| resource.shared_ahb.is_some())
    }

    pub(super) fn query_native_geometry(&self, scanout_id: u32) -> VirtioGpuResult {
        if scanout_id != 0 { return Err(ErrInvalidScanoutId); }
        let scanout = self.scanouts.get(&scanout_id).ok_or(ErrInvalidScanoutId)?;
        let geometry = scanout.native_geometry.unwrap_or_else(||
            ScanoutGeometry::identity(scanout.width, scanout.height, self.native_geometry_reset_generation, 0));
        Ok(OkNativeGeometry { scanout_id, configured: scanout.native_geometry.is_some(), geometry: geometry.into() })
    }

    pub(super) fn configure_native_geometry(&mut self, scanout_id: u32, geometry: ScanoutGeometry) -> VirtioGpuResult {
        self.configure_native_geometry_internal(scanout_id, geometry, None)
    }

    pub(super) fn prepare_native_scanout_profile(&mut self) -> VirtioGpuResult {
        let scanout = self.scanouts.get_mut(&0).ok_or(ErrInvalidScanoutId)?;
        // This initializes the logical wrapper only, not a resource, AHB,
        // import, committed geometry or displayed frame. Queries stay read-only.
        let result = scanout.create_surface(&self.display, None, None)?;
        self.native_profile_prepared = true;
        Ok(result)
    }

    pub(super) fn query_native_profile(&self, scanout_id: u32) -> VirtioGpuResult {
        if scanout_id != 0 { return Err(ErrInvalidScanoutId); }
        let scanout = self.scanouts.get(&scanout_id).ok_or(ErrInvalidScanoutId)?;
        let profile = match scanout.surface_id {
            Some(surface) => self.display.borrow_mut().query_scanout_profile(surface).map_err(|_| ErrUnspec)?,
            None => gpu_display::ScanoutProfile::empty(),
        };
        Ok(OkNativeProfile { scanout_id, profile: profile.into(), reset_generation: self.native_geometry_reset_generation })
    }

    pub(super) fn configure_native_profile(&mut self, scanout_id: u32, geometry: ScanoutGeometry,
                                         endpoint: u64, profile: u64) -> VirtioGpuResult {
        self.configure_native_geometry_internal(scanout_id, geometry, Some((endpoint, profile)))
    }

    fn configure_native_geometry_internal(&mut self, scanout_id: u32, geometry: ScanoutGeometry,
                                         profile_tokens: Option<(u64, u64)>) -> VirtioGpuResult {
        if scanout_id != 0 { return Err(ErrInvalidScanoutId); }
        if !geometry.valid() || geometry.reset_generation != self.native_geometry_reset_generation {
            return Err(ErrInvalidParameter);
        }
        let scanout = self.scanouts.get_mut(&scanout_id).ok_or(ErrInvalidScanoutId)?;
        if (scanout.width, scanout.height) != (geometry.logical_width, geometry.logical_height)
            || scanout.native_geometry.is_some_and(|old| !geometry.can_replace(old)) {
            return Err(ErrInvalidParameter);
        }
        // Do not create/reconfigure a headless parent while negotiating. A
        // refused backend transaction leaves the old mode and bindings intact.
        let surface = scanout.surface_id.ok_or(ErrInvalidScanoutId)?;
        let profile = if let Some((endpoint, profile)) = profile_tokens {
            let current = self.display.borrow_mut().query_scanout_profile(surface).map_err(|_| ErrUnspec)?;
            if !current.matches(geometry, endpoint, profile) ||
                (scanout.native_profile != Some(current) && scanout.native_geometry.is_some_and(|old|
                    old.reset_generation == geometry.reset_generation && old.mode_generation >= geometry.mode_generation)) {
                return Err(ErrInvalidParameter);
            }
            // The bridge repeats this comparison under the submission mutex.
            self.display.borrow_mut().configure_scanout_profile(surface, geometry, endpoint, profile).map_err(|_| ErrUnspec)?;
            Some(current)
        } else {
            if scanout.native_profile.is_some() { return Err(ErrInvalidParameter); }
            self.display.borrow_mut().configure_scanout_geometry(surface, geometry).map_err(|e| {
                base::warn!("native geometry configure refused: {e:#}"); ErrUnspec
            })?;
            None
        };
        scanout.native_geometry = Some(geometry);
        scanout.native_profile = profile;
        self.native_geometry_native_only = true;
        Ok(OkNoData)
    }

    pub(super) fn native_resource_geometry(&self, resource_id: u32) -> Option<ScanoutGeometry> {
        self.resources.get(&resource_id)?.native_geometry
    }

    pub(super) fn native_geometry_matches(&self, resource_id: u32, reset: u64, mode: u64) -> bool {
        self.native_resource_geometry(resource_id).is_some_and(|bound|
            bound.matches_ids(reset, mode) && self.scanouts.get(&0).is_some_and(|s|
                s.native_geometry == Some(bound) && self.scanout_profile_current(s)))
    }

    fn scanout_profile_current(&self, scanout: &VirtioGpuScanout) -> bool {
        scanout.native_profile.is_none_or(|bound| scanout.surface_id.is_some_and(|surface|
            self.display.borrow_mut().query_scanout_profile(surface).is_ok_and(|current| current == bound)))
    }

    pub(super) fn native_resource_geometry_current(&self, resource_id: u32) -> bool {
        match self.native_resource_geometry(resource_id) {
            Some(bound) => self.native_geometry_matches(resource_id, bound.reset_generation, bound.mode_generation),
            None => self.scanouts.get(&0).is_none_or(|scanout| scanout.native_geometry.is_none()),
        }
    }

    pub(super) fn bind_native_geometry(&mut self, resource_id: u32, scanout_id: u32,
                                      reset: u64, mode: u64) -> VirtioGpuResult {
        if scanout_id != 0 { return Err(ErrInvalidScanoutId); }
        if !self.scanouts.get(&scanout_id).is_some_and(|s| self.scanout_profile_current(s)) {
            return Err(ErrInvalidParameter);
        }
        let geometry = self.scanouts.get(&scanout_id).and_then(|s| s.native_geometry).ok_or(ErrInvalidParameter)?;
        if !geometry.matches_ids(reset, mode) { return Err(ErrInvalidParameter); }
        let resource = self.resources.get_mut(&resource_id).ok_or(ErrInvalidResourceId)?;
        let allocation = resource.shared_ahb.as_ref().ok_or(ErrInvalidResourceId)?;
        let desc = allocation.description();
        if !desc.valid(geometry.storage_width, geometry.storage_height)
            || resource.native_geometry.is_some_and(|bound| bound != geometry) {
            return Err(ErrInvalidParameter);
        }
        resource.native_geometry = Some(geometry);
        Ok(OkNoData)
    }

    pub(super) fn native_ahb_allocation(&self, resource_id: u32) -> Option<&dyn HostSharedAllocation> {
        self.resources.get(&resource_id)?.shared_ahb.as_deref()
    }

    pub(super) fn native_ahb_allocated_bytes(&self) -> u64 {
        self.resources.values().filter_map(|resource| resource.shared_ahb.as_deref())
            .chain(self.deferred_shared_ahb.values().map(|holder| holder.as_ref()))
            .fold(0u64, |total, holder| total.saturating_add(holder.description().allocation_size))
            .saturating_add(self.native_blt_outputs.bytes())
    }

    fn log_native_ahb_budget_rejection(&self, resource_id: u32, requested: u64, stage: &str) {
        let deferred = self.deferred_shared_ahb.values()
            .fold(0u64, |total, holder| total.saturating_add(holder.description().allocation_size));
        let active = self.native_ahb_allocated_bytes().saturating_sub(deferred);
        base::error!(
            "NATIVE-AHB: budget rejected res={} stage={} request={} active={} deferred={} active_count={} deferred_count={} limit={}",
            resource_id, stage, requested, active, deferred,
            self.resources.values().filter(|resource| resource.shared_ahb.is_some()).count(),
            self.deferred_shared_ahb.len(), super::protocol::VIRTIO_GPU_NATIVE_AHB_BUDGET,
        );
    }

    pub(crate) fn native_ahb_buffer_id(&self, resource_id: u32) -> Option<u64> {
        self.resources.get(&resource_id)
            .and_then(|resource| resource.shared_ahb.as_ref())
            .or_else(|| self.deferred_shared_ahb.get(&resource_id))
            .map(|allocation| allocation.description().buffer_id)
    }

    pub(crate) fn is_scanout_resource(&self, resource_id: u32) -> bool {
        self.scanouts.values().chain(std::iter::once(&self.cursor_scanout))
            .any(|scanout| scanout.resource_id.is_some_and(|id| id.get() == resource_id))
    }

    pub(super) fn prepare_native_ahb_refresh(&mut self, resource_id: u32) {
        // The caller owns a new read reservation. Do not let a normal
        // frame-count backoff swallow its sole explicit refresh attempt.
        if let Some(resource) = self.resources.get_mut(&resource_id) {
            if resource.shared_ahb.is_some() {
                resource.display_import_retry_frames = 0;
            }
        }
    }

    fn update_native_ahb_consumer_generation(&mut self) {
        let generation = self.display.borrow().consumer_generation();
        if generation == self.native_ahb_consumer_generation {
            return;
        }
        let previous = self.native_ahb_consumer_generation;
        self.native_ahb_consumer_generation = generation;
        self.native_ahb_generation_trace_remaining = 4;
        // Invalidation only permits a new import attempt. It neither submits
        // a frame nor changes any accepted sequence or outstanding reader.
        let mut cleared = 0;
        for resource in self.resources.values_mut() {
            if resource.shared_ahb.is_some() {
                cleared += usize::from(resource.display_import_retry_frames != 0);
                resource.display_import_retry_frames = 0;
            }
        }
        base::info!("NATIVE-AHB-GENERATION: event=changed previous={} generation={} cleared_backoffs={}",
                    previous, generation, cleared);
    }

    pub(super) fn display_timing(&self) -> Option<gpu_display::DisplayTimingSample> {
        self.display.borrow().display_timing()
    }

    pub(super) fn trace_native_ahb_generation_present(&mut self, resource_id: u32, sequence: u64,
                                                     has_reader: bool, accepted: bool) {
        if self.native_ahb_generation_trace_remaining == 0 {
            return;
        }
        self.native_ahb_generation_trace_remaining -= 1;
        let outcome = if !accepted { "error" } else if has_reader { "accepted" } else { "undisplayed" };
        let retry = self.resources.get(&resource_id).map(|resource| resource.display_import_retry_frames);
        base::info!("NATIVE-AHB-GENERATION: event=ordinary-present generation={} res={} sequence={} outcome={} reader={} retry_frames={:?} remaining={}",
                    self.native_ahb_consumer_generation, resource_id, sequence, outcome, has_reader,
                    retry, self.native_ahb_generation_trace_remaining);
    }

    /// Takes all display readers started by the most recent command.
    pub fn take_pending_flip_fences(&mut self) -> Vec<PendingDisplayFence> {
        std::mem::take(&mut self.pending_flip_fences)
    }

    #[cfg(test)]
    pub(super) fn set_display_timing_provider_for_test(&mut self, display: GpuDisplay) {
        self.display = Rc::new(RefCell::new(display));
    }

    #[cfg(test)]
    pub(super) fn expire_guest_present_for_test(&mut self) {
        self.last_guest_present = Some(Instant::now() - self.guest_idle_grace - Duration::from_secs(1));
    }

    #[cfg(test)]
    pub(super) fn set_native_refresh_display_for_test(&mut self, display: GpuDisplay, resource_id: u32) {
        self.display = Rc::new(RefCell::new(display));
        let params = GpuDisplayParameters::default();
        self.scanouts.insert(0, VirtioGpuScanout::new_primary(0, params));
        self.bind_native_refresh_resource_for_test(resource_id);
    }

    #[cfg(test)]
    pub(super) fn set_native_geometry_display_for_test(&mut self, display: GpuDisplay, width: u32, height: u32) {
        self.set_native_geometry_display_without_surface_for_test(display, width, height);
        self.prepare_native_scanout_profile().unwrap();
    }

    #[cfg(test)]
    pub(super) fn set_native_geometry_display_without_surface_for_test(&mut self, display: GpuDisplay, width: u32, height: u32) {
        self.display = Rc::new(RefCell::new(display));
        let params = GpuDisplayParameters::default_with_mode(DisplayMode::Windowed(width, height));
        self.scanouts.insert(0, VirtioGpuScanout::new_primary(0, params));
    }

    #[cfg(test)]
    pub(super) fn inject_geometry_resource_for_test(&mut self, resource_id: u32, allocation: Box<dyn HostSharedAllocation>) {
        let desc = allocation.description();
        self.inject_native_ahb_for_test(resource_id, allocation);
        let resource = self.resources.get_mut(&resource_id).unwrap();
        resource.size = desc.allocation_size;
        resource.width = desc.width; resource.height = desc.height;
    }

    #[cfg(test)]
    pub(super) fn bind_native_refresh_resource_for_test(&mut self, resource_id: u32) {
        self.resources.get_mut(&resource_id).unwrap().size = 4;
        self.set_scanout(virtio_gpu_rect { width: 1.into(), height: 1.into(), ..Default::default() },
                         0, resource_id, Some(VirtioScanoutBlobData {
            width: 1, height: 1, drm_format: DRM_FORMAT_ABGR8888.into(),
            strides: [4, 0, 0, 0], offsets: [0; 4],
        })).unwrap();
    }

    #[cfg(test)]
    pub(super) fn inject_native_ahb_for_test(
        &mut self,
        resource_id: u32,
        allocation: Box<dyn HostSharedAllocation>,
    ) {
        self.resource_create_3d(resource_id, ResourceCreate3D {
            target: rutabaga_gfx::RUTABAGA_PIPE_TEXTURE_2D, format: 1,
            bind: rutabaga_gfx::RUTABAGA_PIPE_BIND_RENDER_TARGET, width: 1, height: 1,
            depth: 1, array_size: 1, last_level: 0, nr_samples: 0, flags: 0,
        }).unwrap();
        self.resources.get_mut(&resource_id).unwrap().shared_ahb = Some(allocation);
    }

    #[cfg(test)]
    pub(super) fn inject_native_ahb_readers_for_test(
        &mut self,
        resource_id: u32,
        fences: Vec<FlipCompletionFence>,
    ) {
        self.inject_flip_completion_fences_for_test(fences);
        for reader in &mut self.pending_flip_fences {
            reader.resource_id = resource_id;
        }
    }

    #[cfg(test)]
    pub(super) fn inject_flip_fences_for_test(&mut self, fences: Vec<base::SafeDescriptor>) {
        assert!(self.pending_flip_fences.is_empty());
        self.pending_flip_fences = fences
            .into_iter()
            .map(|fence| PendingDisplayFence {
                resource_id: 0,
                fence: FlipCompletionFence::SyncFile(fence),
            })
            .collect();
    }

    #[cfg(test)]
    pub(super) fn inject_flip_completion_fences_for_test(
        &mut self,
        fences: Vec<FlipCompletionFence>,
    ) {
        assert!(self.pending_flip_fences.is_empty());
        self.pending_flip_fences = fences
            .into_iter()
            .map(|fence| PendingDisplayFence {
                resource_id: 0,
                fence,
            })
            .collect();
    }

    /// Preserve the native AHB holder when the guest destroys a resource
    /// before SurfaceControl has signalled its last display reader.
    pub(crate) fn defer_native_ahb_drop(&mut self, resource_id: u32) {
        if self
            .resources
            .get(&resource_id)
            .is_some_and(|resource| resource.shared_ahb.is_some())
        {
            self.deferred_native_ahb_ids.insert(resource_id);
        }
    }

    /// Release a deferred holder after one display reader retires.  Multiple
    /// readers of one command keep the holder until the last one is gone.
    pub(crate) fn release_deferred_native_ahb(
        &mut self,
        resource_id: u32,
        resource_still_pending: bool,
    ) {
        if !resource_still_pending {
            self.deferred_shared_ahb.remove(&resource_id);
            self.deferred_native_ahb_ids.remove(&resource_id);
        }
    }

    pub(crate) fn has_deferred_native_ahb(&self) -> bool {
        !self.deferred_shared_ahb.is_empty() || !self.deferred_native_ahb_ids.is_empty()
    }

    #[cfg(test)]
    pub(super) fn inject_deferred_native_ahb_id_for_test(&mut self, resource_id: u32) {
        self.deferred_native_ahb_ids.insert(resource_id);
    }

    /// Updates the cursor's memory to the given resource_id, and sets its position to the given
    /// coordinates.
    pub fn update_cursor(
        &mut self,
        resource_id: u32,
        scanout_id: u32,
        x: i32,
        y: i32,
        hot_x: u32,
        hot_y: u32,
    ) -> VirtioGpuResult {
        // resource_id 0 is the guest hiding its pointer (a switch to a text console does exactly
        // this). Tell the backend BEFORE update_scanout_resource releases the surface, or the last
        // cursor image simply stays on screen with nothing left to take it down.
        if resource_id == 0 {
            self.cursor_scanout
                .set_cursor_visible(&self.display, false)?;
            return self.update_scanout_resource(
                SurfaceType::Cursor,
                None,
                scanout_id,
                None,
                resource_id,
            );
        }
        self.update_scanout_resource(SurfaceType::Cursor, None, scanout_id, None, resource_id)?;
        self.cursor_scanout
            .set_cursor_visible(&self.display, true)?;

        // What the guest actually asked for. Two cursor complaints need this and neither can be
        // settled by reading the code: a VNC client's own pointer drifting up-left from the one
        // crosvm composites, worst on the double-headed resize cursor, and the native path
        // freezing the position once the pointer nears the left edge. Both would follow from a
        // hotspot applied on one path and not the other, or a position clamped after subtracting
        // it -- so print the four numbers and compare them with what lands on screen.
        if gpu_diag_enabled() {
            base::warn!(
                "CURSOR: res={} pos=({},{}) hot=({},{})",
                resource_id,
                x,
                y,
                hot_x,
                hot_y
            );
        }
        // Before flush_resource, which is what hands the pixels to the backend: a backend that
        // publishes image and hotspot together (VNC's rfbSetCursor does) would otherwise publish
        // this frame's image with the previous frame's hotspot.
        self.cursor_scanout
            .set_cursor_hotspot(&self.display, hot_x, hot_y)?;
        self.cursor_scanout.set_position(&self.display, x, y)?;

        self.flush_resource(resource_id)
    }

    /// Moves the cursor's position to the given coordinates, on the given scanout.
    ///
    /// MOVE_CURSOR is the whole message a guest sends while the pointer travels with an unchanged
    /// image, crossing between scanouts included -- so the scanout_id it carries is the only notice
    /// the device gets that the single cursor surface now belongs somewhere else. Dropping it left
    /// the surface parented to the scanout of the last UPDATE_CURSOR while wearing coordinates
    /// meant for a different one: the pointer draws on the wrong screen, or at an offset on the
    /// right one, and nothing reports an error.
    pub fn move_cursor(&mut self, scanout_id: u32, x: i32, y: i32) -> VirtioGpuResult {
        if gpu_diag_enabled() {
            base::warn!("CURSOR-MOVE: scanout={} pos=({},{})", scanout_id, x, y);
        }
        // Re-parent through the exact call update_cursor makes, so the two paths cannot describe
        // the move differently. A single-scanout guest never reaches it: scanout_id is 0 forever
        // and the cursor is already parented to 0, leaving position + commit as the whole of this
        // function, as before.
        //
        // Only for a cursor that is actually somewhere -- a surface on screen and a live resource
        // behind it. Re-parenting means building a new surface for the image to be flushed into,
        // so with either missing there is nothing to move and every call below would be a
        // surface-gated no-op anyway; asking for the move with a resource the guest has already
        // unref'd would turn one into an error response instead.
        //
        // A cursor with a live resource but no surface needs the same rebuild. UPDATE_CURSOR that
        // arrives while its scanout has no surface of its own -- the guest sets its first pointer
        // shape during the boot-time mode switches -- keeps the resource and creates nothing, and
        // a guest does not restate an image that has not changed. Without this the hardware
        // cursor stayed invisible until the pointer next changed shape.
        let needs_surface = match self.cursor_scanout.surface_id {
            Some(_) => self.cursor_scanout.parent_scanout_id != Some(scanout_id),
            None => {
                self.cursor_scanout.resource_id.is_some()
                    && self
                        .scanouts
                        .get(&scanout_id)
                        .map_or(false, |scanout| scanout.surface_id.is_some())
            }
        };
        if needs_surface {
            let cursor_resource_id = self
                .cursor_scanout
                .resource_id
                .map(|id| id.get())
                .filter(|id| self.resources.contains_key(id));
            if let Some(resource_id) = cursor_resource_id {
                self.update_scanout_resource(
                    SurfaceType::Cursor,
                    None,
                    scanout_id,
                    None,
                    resource_id,
                )?;
                self.cursor_scanout
                    .set_cursor_visible(&self.display, true)?;
                // The new surface is empty until something writes the cursor image into it, and a
                // move carries no image of its own. Push the resource the cursor already has, the
                // same flush update_cursor ends on. (Its hotspot does not come along: MOVE_CURSOR
                // has no hotspot field, and only VNC's RFB cursor uses one -- it keeps the last
                // one it was given, server-wide, until the next UPDATE_CURSOR restates it.)
                self.flush_resource(resource_id)?;
            }
        }
        self.cursor_scanout.set_position(&self.display, x, y)?;
        self.cursor_scanout.commit(&self.display)?;
        Ok(OkNoData)
    }

    /// Returns a uuid for the resource.
    pub fn resource_assign_uuid(&self, resource_id: u32) -> VirtioGpuResult {
        if !self.resources.contains_key(&resource_id) {
            return Err(ErrInvalidResourceId);
        }

        // TODO(stevensd): use real uuids once the virtio wayland protocol is updated to
        // handle more than 32 bits. For now, the virtwl driver knows that the uuid is
        // actually just the resource id.
        let mut uuid: [u8; 16] = [0; 16];
        for (idx, byte) in resource_id.to_be_bytes().iter().enumerate() {
            uuid[12 + idx] = *byte;
        }
        Ok(OkResourceUuid { uuid })
    }

    /// If supported, export the resource with the given `resource_id` to a file.
    pub fn export_resource(&mut self, resource_id: u32) -> ResourceResponse {
        let handle = match self.rutabaga.export_blob(resource_id) {
            Ok(handle) => to_safe_descriptor(handle.os_handle),
            Err(_) => return ResourceResponse::Invalid,
        };

        let q = match self.rutabaga.query(resource_id) {
            Ok(query) => query,
            Err(_) => return ResourceResponse::Invalid,
        };

        ResourceResponse::Resource(ResourceInfo::Buffer(BufferInfo {
            handle,
            planes: [
                PlaneInfo {
                    offset: q.offsets[0],
                    stride: q.strides[0],
                },
                PlaneInfo {
                    offset: q.offsets[1],
                    stride: q.strides[1],
                },
                PlaneInfo {
                    offset: q.offsets[2],
                    stride: q.strides[2],
                },
                PlaneInfo {
                    offset: q.offsets[3],
                    stride: q.strides[3],
                },
            ],
            modifier: q.modifier,
            guest_cpu_mappable: q.guest_cpu_mappable,
        }))
    }

    /// Virgl's global callback ABI needs a private host token, not a guest cookie.
    pub fn uses_virgl_global_fences(&self) -> bool {
        self.rutabaga.default_component_type() == rutabaga_gfx::RutabagaComponentType::VirglRenderer
    }

    /// If supported, export the fence with the given `fence_id` to a file.
    pub fn export_fence(&mut self, fence_id: u64) -> ResourceResponse {
        match self.rutabaga.export_fence(fence_id) {
            Ok(handle) => ResourceResponse::Resource(ResourceInfo::Fence {
                handle: to_safe_descriptor(handle.os_handle),
            }),
            Err(_) => ResourceResponse::Invalid,
        }
    }

    /// Gets rutabaga's capset information associated with `index`.
    pub fn get_capset_info(&self, index: u32) -> VirtioGpuResult {
        if let Ok((capset_id, version, size)) = self.rutabaga.get_capset_info(index) {
            Ok(OkCapsetInfo {
                capset_id,
                version,
                size,
            })
        } else {
            // Any capset_id > 63 is invalid according to the virtio-gpu spec, so we can
            // intentionally poison the capset without stalling the guest kernel driver.
            base::warn!(
                "virtio-gpu get_capset_info(index={}) failed. intentionally poisoning response",
                index
            );
            Ok(OkCapsetInfo {
                capset_id: u32::MAX,
                version: 0,
                size: 0,
            })
        }
    }

    /// Gets a capset from rutabaga.
    pub fn get_capset(&self, capset_id: u32, version: u32) -> VirtioGpuResult {
        let capset = self.rutabaga.get_capset(capset_id, version)?;
        Ok(OkCapset(capset))
    }

    /// Forces rutabaga to use it's default context.
    pub fn force_ctx_0(&self) {
        self.rutabaga.force_ctx_0()
    }

    /// Returns whether `ctx_id` was created for `capset_id`.
    pub fn context_uses_capset(&self, ctx_id: u32, capset_id: u32) -> bool {
        self.rutabaga.context_uses_capset(ctx_id, capset_id)
    }

    /// Creates a fence with the RutabagaFence that can be used to determine when the previous
    /// command completed.
    pub fn create_fence(&mut self, rutabaga_fence: RutabagaFence) -> VirtioGpuResult {
        self.rutabaga.create_fence(rutabaga_fence)?;
        Ok(OkNoData)
    }

    /// Polls the Rutabaga backend.
    pub fn event_poll(&self) {
        self.rutabaga.event_poll();
        #[cfg(test)]
        if let Some(hook) = &self.native_blt_test_poll_hook { hook(); }
    }

    /// Gets a pollable eventfd that signals the device to wakeup and poll the
    /// Rutabaga backend.
    pub fn poll_descriptor(&self) -> Option<SafeDescriptor> {
        self.rutabaga.poll_descriptor().map(to_safe_descriptor)
    }

    pub(super) fn resource_create_2d(&mut self, resource_id: u32,
        create: ResourceCreate3D) -> VirtioGpuResult {
        let result = self.resource_create_3d(resource_id, create)?;
        self.resources.get_mut(&resource_id).ok_or(ErrInvalidResourceId)?.native_blt_ordinary = true;
        Ok(result)
    }

    /// Creates a 3D resource with the given properties and resource_id.
    pub fn resource_create_3d(
        &mut self,
        resource_id: u32,
        resource_create_3d: ResourceCreate3D,
    ) -> VirtioGpuResult {
        if self.deferred_shared_ahb.contains_key(&resource_id)
            || self.deferred_native_ahb_ids.contains(&resource_id)
        {
            return Err(ErrInvalidResourceId);
        }
        self.rutabaga
            .resource_create_3d(resource_id, resource_create_3d)?;

        let mut resource = VirtioGpuResource::new(
            resource_id,
            resource_create_3d.width,
            resource_create_3d.height,
            0,
        );
        resource.format_fourcc = virtio_format_fourcc(resource_create_3d.format);
        if let Some(fourcc) = resource.format_fourcc {
            if gpu_diag_enabled() {
                base::info!(
                    "GPU-RESOURCE-FORMAT: res={} {}x{} virtio={} fourcc={:#x}",
                    resource_id, resource.width, resource.height,
                    resource_create_3d.format, fourcc,
                );
            }
        }

        // Rely on rutabaga to check for duplicate resource ids.
        self.resources.insert(resource_id, resource);
        Ok(self.result_from_query(resource_id))
    }

    /// Attaches backing memory to the given resource, represented by a `Vec` of `(address, size)`
    /// tuples in the guest's physical address space. Converts to RutabagaIovec from the memory
    /// mapping.
    pub fn attach_backing(
        &mut self,
        resource_id: u32,
        mem: &GuestMemory,
        vecs: Vec<(GuestAddress, usize)>,
    ) -> VirtioGpuResult {
        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(ErrInvalidResourceId)?;

        let rutabaga_iovecs = sglist_to_rutabaga_iovecs(&vecs[..], mem).map_err(|_| ErrUnspec)?;
        self.rutabaga.attach_backing(resource_id, rutabaga_iovecs)?;
        resource.native_blt_incarnation = next_native_blt_incarnation();
        resource.backing_iovecs = Some(vecs);
        Ok(OkNoData)
    }

    /// Detaches any previously attached iovecs from the resource.
    pub fn detach_backing(&mut self, resource_id: u32) -> VirtioGpuResult {
        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(ErrInvalidResourceId)?;

        self.rutabaga.detach_backing(resource_id)?;
        resource.native_blt_incarnation = next_native_blt_incarnation();
        resource.backing_iovecs = None;
        Ok(OkNoData)
    }

    /// Releases guest kernel reference on the resource.
    /// `mem` is only for releasing growable-pool grants this resource was holding. It is a
    /// parameter rather than a field because VirtioGpu does not otherwise keep GuestMemory, and
    /// the caller has it.
    pub fn unref_resource(&mut self, mem: &GuestMemory, resource_id: u32) -> VirtioGpuResult {
        let mut resource = self
            .resources
            .remove(&resource_id)
            .ok_or(ErrInvalidResourceId)?;

        // Keep the pool reference until the renderer has actually dropped the resource. If an
        // unmap/unref fails, put the resource back so a later cleanup can retry; releasing the
        // grant before that point would let the guest reuse pages still held by the renderer.
        let result = (|| -> VirtioGpuResult {
            resource.transition_display_import(
                &mut self.display.borrow_mut(),
                DisplayImportState::Unknown,
            );

            if resource.rutabaga_external_mapping {
                self.rutabaga.unmap(resource_id)?;
                resource.rutabaga_external_mapping = false;
            }

            self.rutabaga.unref_resource(resource_id)?;
            Ok(OkNoData)
        })();

        if result.is_err() {
            self.resources.insert(resource_id, resource);
            return result;
        }

        // UNREF is synchronous on this worker. Revoke only this resource's
        // snapshot identity after the renderer confirms deletion; keep the
        // separate output allocation and every Android reader until released.
        self.native_blt_outputs.retire_resource(resource_id);

        // Keep the authentic holder alive independently of the renderer
        // resource. The frontend will drop it after the final display reader
        // signals; if unref failed above, the resource and intent remain
        // intact for a later retry.
        if self.deferred_native_ahb_ids.remove(&resource_id) {
            if let Some(allocation) = resource.shared_ahb.take() {
                self.deferred_shared_ahb.insert(resource_id, allocation);
            }
        }

        // Release the growable-pool grants only after the renderer no longer owns the resource.
        // Paired with the ref taken in resource_create_blob; the ranges are stored on the resource
        // rather than recomputed here because backing_iovecs can be detached independently.
        if let Some(refs) = resource.pool_refs.take() {
            mem.pool_unref_iovecs(&refs[..]);
        }

        result
    }

    /// Copies data to host resource from the attached iovecs. Can also be used to flush caches.
    pub fn transfer_write(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        transfer: Transfer3D,
    ) -> VirtioGpuResult {
        self.rutabaga
            .transfer_write(ctx_id, resource_id, transfer)?;
        Ok(OkNoData)
    }

    /// Copies data from the host resource to:
    ///    1) To the optional volatile slice
    ///    2) To the host resource's attached iovecs
    ///
    /// Can also be used to invalidate caches.
    pub fn transfer_read(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        transfer: Transfer3D,
        buf: Option<VolatileSlice>,
    ) -> VirtioGpuResult {
        let buf = buf.map(|vs| {
            IoSliceMut::new(
                // SAFETY: trivially safe
                unsafe { std::slice::from_raw_parts_mut(vs.as_mut_ptr(), vs.size()) },
            )
        });
        self.rutabaga
            .transfer_read(ctx_id, resource_id, transfer, buf)?;
        Ok(OkNoData)
    }

    /// Creates a blob resource using rutabaga.
    pub fn resource_create_blob(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        resource_create_blob: ResourceCreateBlob,
        vecs: Vec<(GuestAddress, usize)>,
        mem: &GuestMemory,
    ) -> VirtioGpuResult {
        if self.deferred_shared_ahb.contains_key(&resource_id)
            || self.deferred_native_ahb_ids.contains(&resource_id)
        {
            return Err(ErrInvalidResourceId);
        }
        if resource_create_blob.blob_flags & VIRTIO_GPU_BLOB_FLAG_USE_NATIVE_AHB != 0 {
            return self.resource_create_native_ahb_v1(
                ctx_id,
                resource_id,
                resource_create_blob,
                vecs,
            );
        }
        let mut descriptor = None;
        let mut guest_scanout_dmabuf = None;
        let mut rutabaga_iovecs = None;
        let mut pool_iovecs: Option<Vec<(usize, usize)>> = None;
        let mut pool_refs: Option<Vec<(GuestAddress, usize)>> = None;

        // CREATE_GUEST_HANDLE is the host-backed half of HOST3D_GUEST.  A
        // BLOB_MEM_GUEST resource never calls the renderer's get_blob() hook,
        // so parking a dma-buf for that combination would leave an fd pending
        // until context teardown and would not create a GPU object.
        if resource_create_blob.blob_flags & VIRTIO_GPU_BLOB_FLAG_CREATE_GUEST_HANDLE != 0
            && (resource_create_blob.blob_mem != VIRTIO_GPU_BLOB_MEM_HOST3D_GUEST
                || vecs.is_empty())
        {
            base::error!(
                "GUEST-ALLOC: invalid CREATE_GUEST_HANDLE blob res={} mem={} nvecs={}",
                resource_id,
                resource_create_blob.blob_mem,
                vecs.len(),
            );
            return Err(ErrInvalidParameter);
        }

        if resource_create_blob.blob_flags & VIRTIO_GPU_BLOB_FLAG_CREATE_GUEST_HANDLE != 0 {
            // debug!, like the GPU-MAPBLOB traces below: this fires once per blob creation,
            // which is hundreds per desktop session and thousands under a benchmark.
            base::debug!(
                "GUEST-ALLOC: create_blob CREATE_GUEST_HANDLE res={} mem={} nvecs={} first={:#x} len={} udmabuf={}",
                resource_id,
                resource_create_blob.blob_mem,
                vecs.len(),
                vecs.first().map(|v| v.0.offset()).unwrap_or(0),
                vecs.first().map(|v| v.1).unwrap_or(0),
                self.udmabuf_driver.is_some(),
            );
            // Refuse an import over unbacked pool memory, and hold the grants until this
            // resource is gone. The udmabuf path resolves addresses through find_region, which
            // check_host_access does not gate, so nothing else would catch a guest handing over
            // an address inside the declared window that has never been granted -- and reading a
            // hole in the sparse pool memfd allocates host memory rather than failing.
            if let Err(e) = mem.pool_ref_iovecs(&vecs[..]) {
                base::error!(
                    "GUEST-ALLOC: refusing blob res={}: iovecs are not backed by a live grant ({:?})",
                    resource_id, e
                );
                return Err(ErrUnspec);
            }
            pool_refs = Some(vecs.clone());
            descriptor = match self.udmabuf_driver {
                Some(ref driver) => Some(driver.create_udmabuf(mem, &vecs[..]).map_err(|e| {
                    mem.pool_unref_iovecs(&vecs[..]);
                    base::error!(
                        "GUEST-ALLOC: create_udmabuf failed res={}: {:?}",
                        resource_id,
                        e
                    );
                    ErrUnspec
                })?),
                None => {
                    mem.pool_unref_iovecs(&vecs[..]);
                    base::error!("GUEST-ALLOC: udmabuf_driver is None (need /dev/udmabuf)");
                    return Err(ErrUnspec);
                }
            };
            // DroidVM guest-alloc scanout: the composited frame lives in the guest pool
            // (GpuPoolGuest, a host-accessible GuestMemory region). gfxstream can't
            // transfer_read/export a guest-alloc blob back for display (black frame), so keep
            // host pointers to the pool slices and let the scanout flush read the frame directly
            // -- the pool-scanout mechanism, resolved via GuestMemory.
            if !vecs.is_empty() {
                let mut segs = Vec::with_capacity(vecs.len());
                let mut all_ok = true;
                for &(addr, len) in vecs.iter() {
                    match mem.get_slice_at_addr(addr, len) {
                        Ok(s) => segs.push((s.as_ptr() as usize, len)),
                        Err(_) => {
                            all_ok = false;
                            break;
                        }
                    }
                }
                if all_ok {
                    pool_iovecs = Some(segs);
                }
            }

            // HOST3D_GUEST means both storages: the renderer's context produces the host object
            // AND the guest supplies the pages. virglrenderer enforces the second half -- it
            // rejects the blob if the iovecs do not cover its size -- so a guest-allocated blob
            // on that path needs the iovecs as well as the dma-buf, not one or the other. The
            // udmabuf above is what the GPU ends up bound to; these are what makes the resource
            // legal to create in the first place.
            if resource_create_blob.blob_mem == VIRTIO_GPU_BLOB_MEM_HOST3D_GUEST {
                let iovs = match sglist_to_rutabaga_iovecs(&vecs[..], mem) {
                    Ok(iovs) => iovs,
                    Err(_) => {
                        mem.pool_unref_iovecs(&vecs[..]);
                        return Err(ErrUnspec);
                    }
                };
                rutabaga_iovecs = Some(iovs);
            }
        } else if resource_create_blob.blob_mem != VIRTIO_GPU_BLOB_MEM_HOST3D {
            let guest_vecs = if resource_create_blob.blob_mem == VIRTIO_GPU_BLOB_MEM_GUEST {
                guest_blob_iovecs(&vecs[..], resource_create_blob.size)?
            } else {
                vecs.clone()
            };
            let iovs = sglist_to_rutabaga_iovecs(&guest_vecs[..], mem).map_err(|_| ErrUnspec)?;
            rutabaga_iovecs = Some(iovs);

            // A plain BLOB_MEM_GUEST scanout is ordinary guest RAM rather than a
            // CREATE_GUEST_HANDLE pool allocation. virgl cannot transfer_read or
            // export this resource for display (it returns EINVAL), so retain a
            // display-only udmabuf and host pointers for the existing fallback.
            // These pages are ordinary GuestMemory and their lifetime is tied to the resource.
            if resource_create_blob.blob_mem == VIRTIO_GPU_BLOB_MEM_GUEST {
                if resource_create_blob.size >= POOL_SCANOUT_DMABUF_MIN_SIZE {
                    if let Some(driver) = self.udmabuf_driver.as_ref() {
                        match driver.create_udmabuf(mem, &guest_vecs[..]) {
                            Ok(dmabuf) => guest_scanout_dmabuf = Some(dmabuf),
                            Err(e) => base::warn!(
                                "GUEST-BLOB-SCANOUT: res={} udmabuf creation failed: {:?}",
                                resource_id,
                                e
                            ),
                        }
                    }
                }

                let mut segs = Vec::with_capacity(guest_vecs.len());
                let mut all_ok = true;
                for &(addr, len) in guest_vecs.iter() {
                    match mem.get_slice_at_addr(addr, len) {
                        Ok(slice) => segs.push((slice.as_ptr() as usize, len)),
                        Err(e) => {
                            base::error!(
                                "GUEST-BLOB-SCANOUT: res={} cannot resolve guest segment {:#x}+{:#x} ({:?}); leaving it to non-pool routes",
                                resource_id,
                                addr.offset(),
                                len,
                                e,
                            );
                            all_ok = false;
                            break;
                        }
                    }
                }
                if all_ok {
                    base::debug!(
                        "GUEST-BLOB-SCANOUT: res={} host pointers over {} guest segment(s), {} bytes",
                        resource_id,
                        segs.len(),
                        segs.iter().map(|&(_, len)| len).sum::<usize>(),
                    );
                    pool_iovecs = Some(segs);
                }
            }
        }

        // Retain a dup of the pool udmabuf so `flush` can import it straight to the display; see
        // the pool_scanout_dmabuf field. Must happen before `descriptor` is moved into rutabaga.
        let pool_scanout_dmabuf = if resource_create_blob.size >= POOL_SCANOUT_DMABUF_MIN_SIZE {
            guest_scanout_dmabuf.or_else(|| descriptor.as_ref().and_then(|d| d.try_clone().ok()))
        } else {
            None
        };

        let native_control_blob = resource_create_blob.blob_id == 0
            && resource_create_blob.blob_mem == VIRTIO_GPU_BLOB_MEM_HOST3D;
        let create_result = self.rutabaga.resource_create_blob(
            ctx_id,
            resource_id,
            resource_create_blob,
            rutabaga_iovecs,
            descriptor.map(|descriptor| RutabagaHandle {
                os_handle: to_rutabaga_descriptor(descriptor),
                handle_type: RUTABAGA_HANDLE_TYPE_MEM_DMABUF,
            }),
        );
        if create_result.is_err() {
            if let Some(refs) = pool_refs.as_ref() {
                mem.pool_unref_iovecs(refs);
            }
        }
        create_result?;

        if native_control_blob && std::env::var_os("CROSVM_DRM2KGSL_BAR_PREBACKED").is_some() {
            base::info!(
                "GPU-CREATE-BLOB: res={} native control size={:#x} prebacked BAR offset={:?}",
                resource_id,
                resource_create_blob.size,
                self.rutabaga.resource_pool_offset(resource_id),
            );
        }

        let mut resource = VirtioGpuResource::new(resource_id, 0, 0, resource_create_blob.size);
        resource.pool_scanout_iovecs = pool_iovecs;
        resource.pool_refs = pool_refs;
        resource.pool_scanout_dmabuf = pool_scanout_dmabuf;
        resource.native_control_blob = native_control_blob;

        // Rely on rutabaga to check for duplicate resource ids.
        self.resources.insert(resource_id, resource);
        Ok(self.result_from_query(resource_id))
    }

    /// Creates the host-owned primary backing before any guest mapping or
    /// renderer import. Native mode is explicit and fail-closed: none of the
    /// guest/pool fallback routes below may substitute another allocation.
    fn resource_create_native_ahb_v1(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        create: ResourceCreateBlob,
        vecs: Vec<(GuestAddress, usize)>,
    ) -> VirtioGpuResult {
        if create.blob_mem != VIRTIO_GPU_BLOB_MEM_HOST3D
            || !vecs.is_empty()
            || create.blob_flags & VIRTIO_GPU_BLOB_FLAG_CREATE_GUEST_HANDLE != 0
            || self.resources.contains_key(&resource_id)
            || self.deferred_shared_ahb.contains_key(&resource_id)
            || self.deferred_native_ahb_ids.contains(&resource_id)
        {
            return Err(ErrInvalidParameter);
        }
        // The initial contract is a full-size primary on scanout zero. The
        // authoritative gralloc stride and allocation extent are checked
        // against the guest request before exposing the buffer.
        let scanout = self.scanouts.get(&0).ok_or(ErrInvalidScanoutId)?;
        let (width, height) = scanout
            .display_params
            .as_ref()
            .map(|params| params.get_virtual_display_size())
            .unwrap_or((scanout.width, scanout.height));
        self.allocate_native_ahb(
            ctx_id,
            resource_id,
            create,
            width,
            height,
            DRM_FORMAT_ABGR8888,
            false,
        )
    }

    /// Handles the feature-gated v2 private command. Unlike the legacy path,
    /// its allocation geometry and byte order come entirely from the request.
    pub fn resource_create_native_ahb_v2(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        width: u32,
        height: u32,
        fourcc: u32,
    ) -> VirtioGpuResult {
        // The display allocator selects a real RGBA/AB24 or BGRA/AR24 gralloc
        // format. Every other byte order is rejected without conversion.
        if !native_ahb_v2_layout_is_supported(width, height, fourcc) {
            return Err(ErrInvalidParameter);
        }
        let create = ResourceCreateBlob {
            blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
            blob_flags: VIRTIO_GPU_BLOB_FLAG_USE_NATIVE_AHB,
            blob_id: 0,
            size: 0,
        };
        self.allocate_native_ahb(ctx_id, resource_id, create, width, height, fourcc, true)
    }

    fn allocate_native_ahb(
        &mut self,
        ctx_id: u32,
        resource_id: u32,
        create: ResourceCreateBlob,
        width: u32,
        height: u32,
        fourcc: u32,
        response_v2: bool,
    ) -> VirtioGpuResult {
        if self.resources.contains_key(&resource_id)
            || self.deferred_shared_ahb.contains_key(&resource_id)
            || self.deferred_native_ahb_ids.contains(&resource_id)
        {
            return Err(ErrInvalidParameter);
        }
        // Reject an impossible request before gralloc allocates memory. Its
        // actual padded extent is checked again before renderer admission.
        let minimum_size = u64::from(width).checked_mul(u64::from(height))
            .and_then(|pixels| pixels.checked_mul(4)).ok_or(ErrInvalidParameter)?;
        if self.native_ahb_allocated_bytes().saturating_add(minimum_size)
            > super::protocol::VIRTIO_GPU_NATIVE_AHB_BUDGET
        {
            self.log_native_ahb_budget_rejection(resource_id, minimum_size, "preallocation");
            return Err(ErrOutOfMemory);
        }
        let allocation = self
            .display
            .borrow_mut()
            .allocate_host_shared_allocation(width, height, fourcc)
            .map_err(|error| {
                base::error!("NATIVE-AHB: allocation rejected: {error:#}");
                ErrUnspec
            })?;
        let description = allocation.description();
        let normalized = normalize_native_ahb_create(create, description.allocation_size);
        if description.fourcc != fourcc || !description.valid(width, height) || normalized.is_none()
        {
            base::error!(
                "NATIVE-AHB: size/layout mismatch res={} requested={} actual={} stride={} {}x{}",
                resource_id,
                create.size,
                description.allocation_size,
                description.plane_stride,
                width,
                height,
            );
            return Err(ErrInvalidParameter);
        }
        let (renderer_create, negotiated_layout) = normalized.unwrap();
        if self.native_ahb_allocated_bytes().saturating_add(description.allocation_size)
            > super::protocol::VIRTIO_GPU_NATIVE_AHB_BUDGET
        {
            self.log_native_ahb_budget_rejection(resource_id, description.allocation_size, "actual");
            return Err(ErrOutOfMemory);
        }
        let descriptor = allocation.duplicate_descriptor().map_err(|_| ErrUnspec)?;
        self.rutabaga.resource_create_blob(
            ctx_id,
            resource_id,
            renderer_create,
            None,
            Some(RutabagaHandle {
                os_handle: to_rutabaga_descriptor(descriptor),
                handle_type: RUTABAGA_HANDLE_TYPE_MEM_DMABUF,
            }),
        )?;
        let mut resource =
            VirtioGpuResource::new(resource_id, width, height, description.allocation_size);
        resource.shared_ahb = Some(allocation);
        self.resources.insert(resource_id, resource);
        base::info!(
            "NATIVE-AHB: shared backing created res={} buffer_id={} size={} stride={} {}x{}",
            resource_id,
            description.buffer_id,
            description.allocation_size,
            description.plane_stride,
            width,
            height
        );
        if negotiated_layout || response_v2 {
            let mut wire = super::protocol::VirtioGpuNativeAhbDescription::from(description);
            if response_v2 {
                wire.version = 2.into();
            }
            Ok(OkNativeAhbDescription(wire))
        } else {
            // Preserve the pre-negotiation response for an older guest that
            // already knows the exact allocator extent.
            Ok(self.result_from_query(resource_id))
        }
    }

    /// Uses the hypervisor to map the rutabaga blob resource.
    ///
    /// When sandboxing is disabled, external_blob is unset and opaque fds are mapped by
    /// rutabaga as ExternalMapping.
    /// When sandboxing is enabled, external_blob is set and opaque fds must be mapped in the
    /// hypervisor process by Vulkano using metadata provided by Rutabaga::vulkan_info().
    pub fn resource_map_blob(&mut self, resource_id: u32, offset: u64) -> VirtioGpuResult {
        // A second MAP_BLOB without an intervening UNMAP would overwrite the
        // old hypervisor mapping and leak either the mapping slot or a renderer
        // CPU map.  Keep the operation fail-closed so the guest must reconcile
        // the first mapping before asking for another one.
        {
            let resource = self
                .resources
                .get(&resource_id)
                .ok_or(ErrInvalidResourceId)?;
            if resource.shmem_offset.is_some()
                || resource.pool_offset.is_some()
                || resource.prebacked_bar
            {
                base::error!(
                    "GPU-MAPBLOB: res={} already has an active mapping",
                    resource_id
                );
                return Err(ErrInvalidParameter);
            }
        }

        // PRE-ALLOC, either renderer: a pool-resident blob is already in the guest's stage-2
        // (its pool was SHARE-blessed at boot). Don't runtime-SHARE anything and don't touch the
        // BAR -- just tell the guest its pool byte offset. It maps pool_gpa + offset directly
        // (VIRTIO_GPU_MAP_INFO_POOL flag set; the offset rides the spec's padding field, and no
        // runtime SHARE happens at all). gfxstream records the offset when it sub-allocates from
        // the HostVisiblePool; virglrenderer's drm2kgsl backend when it sub-allocates from the
        // Drm2KgslPool. Both arrive here as RutabagaResource::pool_offset.
        let native_control_blob = self
            .resources
            .get(&resource_id)
            .ok_or(ErrInvalidResourceId)?
            .native_control_blob;
        let pool_offset = self.rutabaga.resource_pool_offset(resource_id);
        if native_control_blob && std::env::var_os("CROSVM_DRM2KGSL_BAR_PREBACKED").is_some() {
            let pool_offset = pool_offset.ok_or_else(|| {
                base::error!(
                    "GPU-MAPBLOB: native control blob {} has no prebacked BAR offset",
                    resource_id
                );
                ErrUnspec
            })?;
            let resource = self
                .resources
                .get_mut(&resource_id)
                .ok_or(ErrInvalidResourceId)?;
            let bar_size = std::env::var("CROSVM_DRM2KGSL_ARENA_SIZE")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or(ErrUnspec)?;
            if !drm2kgsl_bar_range_is_valid(offset, pool_offset, resource.size, bar_size) {
                base::error!(
                    "GPU-MAPBLOB: native control blob {} requested BAR offset={:#x}, backing offset={:#x}, size={:#x} (guard={:#x})",
                    resource_id,
                    offset,
                    pool_offset,
                    resource.size,
                    DRM2KGSL_BAR_BASE_GUARD,
                );
                return Err(ErrUnspec);
            }
            let map_info = self.rutabaga.map_info(resource_id).map_err(|_| ErrUnspec)?;
            resource.prebacked_bar = true;
            base::info!(
                "GPU-MAPBLOB: res={} native control BAR offset={:#x} prebacked before VM start",
                resource_id,
                offset,
            );
            return Ok(OkMapInfo {
                map_info: map_info & RUTABAGA_MAP_CACHE_MASK,
                pool_offset: None,
            });
        }
        if !native_control_blob {
            if let Some(pool_offset) = pool_offset {
                let wire_pool_offset = pool_offset_to_wire(pool_offset).ok_or_else(|| {
                    base::error!(
                        "GPU-MAPBLOB: res={} pool offset {:#x} exceeds the u32 wire field",
                        resource_id,
                        pool_offset,
                    );
                    ErrUnspec
                })?;
                let map_info = self.rutabaga.map_info(resource_id).map_err(|_| ErrUnspec)?;
                let resource = self
                    .resources
                    .get_mut(&resource_id)
                    .ok_or(ErrInvalidResourceId)?;
                resource.pool_offset = Some(pool_offset);
                resource.transition_display_import(
                    &mut self.display.borrow_mut(),
                    DisplayImportState::Unknown,
                );
                base::debug!(
                    "GPU-MAPBLOB: res={} POOL-resident offset={:#x} (no SHARE)",
                    resource_id,
                    pool_offset,
                );
                return Ok(OkMapInfo {
                    map_info: (map_info & RUTABAGA_MAP_CACHE_MASK) | VIRTIO_GPU_MAP_INFO_POOL,
                    pool_offset: Some(wire_pool_offset),
                });
            }
        }

        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(ErrInvalidResourceId)?;

        let map_info = self.rutabaga.map_info(resource_id).map_err(|_| ErrUnspec)?;

        // A remap re-backs the resource, so any display import cached against the old backing is
        // stale. Drop it here rather than letting the next flush post the previous frame's pages.
        resource
            .transition_display_import(&mut self.display.borrow_mut(), DisplayImportState::Unknown);

        let mut source: Option<VmMemorySource> = None;
        match self.rutabaga.export_blob(resource_id) {
            Ok(export) => {
                let has_vk = self.rutabaga.vulkan_info(resource_id).is_ok();
                base::debug!(
                    "GPU-MAPBLOB: res={} export OK handle_type=0x{:x} vulkan_info={} offset={}",
                    resource_id,
                    export.handle_type,
                    has_vk,
                    offset,
                );
                if let Ok(vulkan_info) = self.rutabaga.vulkan_info(resource_id) {
                    source = Some(VmMemorySource::Vulkan {
                        descriptor: to_safe_descriptor(export.os_handle),
                        handle_type: export.handle_type,
                        memory_idx: vulkan_info.memory_idx,
                        device_uuid: vulkan_info.device_id.device_uuid,
                        driver_uuid: vulkan_info.device_id.driver_uuid,
                        size: resource.size,
                    });
                } else if export.handle_type != RUTABAGA_HANDLE_TYPE_MEM_OPAQUE_FD {
                    let descriptor_offset = if native_control_blob {
                        let arena_fd_offset = std::env::var("CROSVM_DRM2KGSL_ARENA_FD_OFFSET")
                            .ok()
                            .and_then(|value| value.parse::<u64>().ok())
                            .ok_or_else(|| {
                                base::error!(
                                    "GPU-MAPBLOB: native control blob has no drm2kgsl arena fd offset"
                                );
                                ErrUnspec
                            })?;
                        let pool_offset = pool_offset.ok_or_else(|| {
                            base::error!(
                                "GPU-MAPBLOB: native control blob is not resident in drm2kgsl arena"
                            );
                            ErrUnspec
                        })?;
                        let arena_size = std::env::var("CROSVM_DRM2KGSL_ARENA_SIZE")
                            .ok()
                            .and_then(|value| value.parse::<u64>().ok())
                            .ok_or_else(|| {
                                base::error!(
                                    "GPU-MAPBLOB: native control blob has no drm2kgsl arena size"
                                );
                                ErrUnspec
                            })?;
                        if pool_offset > arena_size || resource.size > arena_size - pool_offset {
                            base::error!(
                                "GPU-MAPBLOB: native control range offset={:#x} size={:#x} exceeds arena={:#x}",
                                pool_offset,
                                resource.size,
                                arena_size,
                            );
                            return Err(ErrUnspec);
                        }
                        arena_fd_offset.checked_add(pool_offset).ok_or_else(|| {
                            base::error!("GPU-MAPBLOB: native control arena offset overflow");
                            ErrUnspec
                        })?
                    } else {
                        0
                    };
                    if native_control_blob {
                        base::debug!(
                            "GPU-MAPBLOB: res={} native control BAR offset={:#x} source offset={:#x}",
                            resource_id,
                            offset,
                            descriptor_offset,
                        );
                    }
                    source = Some(VmMemorySource::Descriptor {
                        descriptor: to_safe_descriptor(export.os_handle),
                        offset: descriptor_offset,
                        size: resource.size,
                    });
                }
            }
            Err(e) => {
                // Not an error: expected for ColorBuffers whose Vulkan memory this Adreno can't
                // export as AHB/dmabuf; falls through to the rutabaga host-ptr map below.
                base::debug!(
                    "GPU-MAPBLOB: res={} export_blob ERR {:?} offset={}",
                    resource_id,
                    e,
                    offset,
                );
            }
        }

        // qemu-android-gunyah parity: when export_blob yields no usable OS handle (e.g. a
        // ColorBuffer whose Vulkan memory this Adreno can't export as AHB/dmabuf), fall back to
        // rutabaga's host-pointer mapping — exactly what qemu does for every blob
        // (rutabaga_resource_map -> memory_region_init_ram_ptr(mapping.ptr)). This avoids the
        // InvalidRutabagaHandle dead-end. ExternalMapping (a raw host VA) is only unsafe when the
        // GPU device is sandboxed; this VM runs --disable-sandbox, so the pointer is valid in-proc.
        // NOTE: the original gate returned ErrUnspec here when external_blob/fixed_blob_mapping
        // were set; we deliberately relax it for the Gunyah + disable-sandbox configuration.
        if source.is_none() {
            if self.fixed_blob_mapping && !native_control_blob {
                return Err(ErrUnspec);
            }

            match self.rutabaga.map(resource_id) {
                Ok(mapping) => {
                    base::debug!(
                        "GPU-MAPBLOB: res={} export failed, fallback rutabaga.map() OK ptr=0x{:x} size={} (qemu host-ptr path)",
                        resource_id,
                        mapping.ptr,
                        mapping.size,
                    );
                    // resources mapped via rutabaga must also be marked for unmap via rutabaga.
                    resource.rutabaga_external_mapping = true;
                    source = Some(VmMemorySource::ExternalMapping {
                        ptr: mapping.ptr,
                        size: mapping.size,
                    });
                }
                Err(e) => {
                    base::warn!(
                        "GPU-MAPBLOB: res={} export failed AND rutabaga.map() ERR {:?} (not host-mappable)",
                        resource_id,
                        e,
                    );
                    return Err(ErrUnspec);
                }
            }
        };

        if native_control_blob {
            diag_log_native_control_source(source.as_ref(), offset);
        }

        let prot = match map_info & RUTABAGA_MAP_ACCESS_MASK {
            RUTABAGA_MAP_ACCESS_READ => Protection::read(),
            RUTABAGA_MAP_ACCESS_WRITE => Protection::write(),
            RUTABAGA_MAP_ACCESS_RW => Protection::read_write(),
            _ => {
                if resource.rutabaga_external_mapping {
                    let _ = self.rutabaga.unmap(resource_id);
                    resource.rutabaga_external_mapping = false;
                }
                return Err(ErrUnspec);
            }
        };

        let cache = if cfg!(feature = "noncoherent-dma")
            && map_info & RUTABAGA_MAP_CACHE_MASK != RUTABAGA_MAP_CACHE_CACHED
        {
            MemCacheType::CacheNonCoherent
        } else {
            MemCacheType::CacheCoherent
        };

        let res_size = resource.size;
        // The guest-side memparcel accept is always driven host-side over the
        // virtio-gunyah-accept transport (VmAccept::Sync), so nothing about it reaches the
        // virtio-gpu protocol: no handle in the response, no accept in the guest driver.
        match self
            .mapper
            .lock()
            .as_mut()
            .expect("No backend request connection found")
            .add_mapping_blob(source.unwrap(), offset, prot, cache, VmAccept::Sync)
        {
            Ok(_) => (),
            Err(e) => {
                // Surface the real backend error (a runtime-share ENOMEM at the RM memparcel limit,
                // a source.map mmap failure, a BAR-offset overflow, ...) instead of collapsing every
                // cause into a bare ErrUnspec -- the guest only sees VK_ERROR_OUT_OF_DEVICE_MEMORY.
                base::error!(
                    "GPU-MAPBLOB: res={} add_mapping_blob failed offset={:#x} res_size={:#x} prot={:?}: {:#}",
                    resource_id,
                    offset,
                    res_size,
                    prot,
                    e
                );
                if resource.rutabaga_external_mapping {
                    let _ = self.rutabaga.unmap(resource_id);
                    resource.rutabaga_external_mapping = false;
                }
                return Err(ErrUnspec);
            }
        };

        resource.shmem_offset = Some(offset);
        resource
            .transition_display_import(&mut self.display.borrow_mut(), DisplayImportState::Unknown);
        // Access flags not a part of the virtio-gpu spec.
        Ok(OkMapInfo {
            map_info: map_info & RUTABAGA_MAP_CACHE_MASK,
            pool_offset: None,
        })
    }

    /// Uses the hypervisor to unmap the blob resource.
    pub fn resource_unmap_blob(&mut self, resource_id: u32) -> VirtioGpuResult {
        // Gunyah: actually reclaim the SHARE'd blob now (instead of the old PIN no-op that left it
        // shared forever). remove_mapping -> UnregisterMemory -> Vm::unshare_blob does the
        // gh_rm_mem_reclaim. The guest's virtio-gpu driver releases its own stage-2 acceptance
        // (gunyah_guest_mem_release) BEFORE sending this UNMAP, so the host-side reclaim here is
        // safe and keeps the BAR offset free for clean reuse -- fixing the offset-0 mem_share
        // EINVAL that the lazy overlap-reclaim caused by orphaning still-live parcels.
        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(ErrInvalidResourceId)?;

        // The backing is going away, so a cached display import of it must go first.
        resource
            .transition_display_import(&mut self.display.borrow_mut(), DisplayImportState::Unknown);

        // PRE-ALLOC: pool-resident blobs were never runtime-SHARE'd (the guest maps the pool GPA
        // out of its own blessed RAM), so there is no host mapping to remove. The pool
        // sub-allocation is returned to the pool on the host side by gfxstream at vkFreeMemory.
        if resource.pool_offset.take().is_some() {
            return Ok(OkNoData);
        }
        if resource.prebacked_bar {
            resource.prebacked_bar = false;
            return Ok(OkNoData);
        }

        if resource.rutabaga_external_mapping {
            self.rutabaga.unmap(resource_id)?;
            resource.rutabaga_external_mapping = false;
        }

        let shmem_offset = resource.shmem_offset.ok_or(ErrUnspec)?;
        self.mapper
            .lock()
            .as_mut()
            .expect("No backend request connection found")
            .remove_mapping(shmem_offset)
            .map_err(|_| ErrUnspec)?;
        resource.shmem_offset = None;

        Ok(OkNoData)
    }

    /// Gets the EDID for the specified scanout ID. If that scanout is not enabled, it would return
    /// the EDID of a default display.
    pub fn get_edid(&self, scanout_id: u32) -> VirtioGpuResult {
        let display_info = match self.scanouts.get(&scanout_id) {
            Some(scanout) => {
                // Primary scanouts should always have display params.
                let params = scanout.display_params.as_ref().unwrap();
                DisplayInfo::new(params)
            }
            None => DisplayInfo::new(&Default::default()),
        };
        EdidBytes::new(&display_info)
    }

    /// Creates a rutabaga context.
    pub fn create_context(
        &mut self,
        ctx_id: u32,
        context_init: u32,
        context_name: Option<&str>,
    ) -> VirtioGpuResult {
        self.rutabaga
            .create_context(ctx_id, context_init, context_name)?;
        Ok(OkNoData)
    }

    /// Destroys a rutabaga context.
    pub fn destroy_context(&mut self, ctx_id: u32) -> VirtioGpuResult {
        self.rutabaga.destroy_context(ctx_id)?;
        Ok(OkNoData)
    }

    /// Attaches a resource to a rutabaga context.
    pub fn context_attach_resource(&mut self, ctx_id: u32, resource_id: u32) -> VirtioGpuResult {
        // Opaque renderer commands can make the texture newer than its SG.
        // Never restore SG authority on detach or a later backing attachment.
        if let Some(resource) = self.resources.get_mut(&resource_id) {
            resource.native_blt_ordinary = false;
        }
        self.rutabaga.context_attach_resource(ctx_id, resource_id)?;
        Ok(OkNoData)
    }

    /// Detaches a resource from a rutabaga context.
    pub fn context_detach_resource(&mut self, ctx_id: u32, resource_id: u32) -> VirtioGpuResult {
        self.rutabaga.context_detach_resource(ctx_id, resource_id)?;
        Ok(OkNoData)
    }

    /// Submits a command buffer to a rutabaga context.
    pub fn submit_command(
        &mut self,
        ctx_id: u32,
        commands: &mut [u8],
        fence_ids: &[u64],
    ) -> VirtioGpuResult {
        #[cfg(test)] { self.native_blt_test_submits += 1; }
        self.rutabaga.submit_command(ctx_id, commands, fence_ids)?;
        Ok(OkNoData)
    }

    // Non-public function -- no doc comment needed!
    fn result_from_query(&mut self, resource_id: u32) -> GpuResponse {
        match self.rutabaga.query(resource_id) {
            Ok(query) => {
                let mut plane_info = Vec::with_capacity(4);
                for plane_index in 0..4 {
                    plane_info.push(GpuResponsePlaneInfo {
                        stride: query.strides[plane_index],
                        offset: query.offsets[plane_index],
                    });
                }
                let format_modifier = query.modifier;
                OkResourcePlaneInfo {
                    format_modifier,
                    plane_info,
                }
            }
            Err(_) => OkNoData,
        }
    }

    fn update_scanout_resource(
        &mut self,
        scanout_type: SurfaceType,
        scanout_rect: Option<virtio_gpu_rect>,
        scanout_id: u32,
        scanout_data: Option<VirtioScanoutBlobData>,
        resource_id: u32,
    ) -> VirtioGpuResult {
        let scanout: &mut VirtioGpuScanout;
        let mut scanout_parent_surface_id = None;

        match scanout_type {
            SurfaceType::Cursor => {
                let parent_scanout_id = scanout_id;

                scanout_parent_surface_id = self
                    .scanouts
                    .get(&parent_scanout_id)
                    .ok_or(ErrInvalidScanoutId)
                    .map(|parent_scanout| parent_scanout.surface_id)?;

                scanout = &mut self.cursor_scanout;
            }
            SurfaceType::Scanout => {
                scanout = self
                    .scanouts
                    .get_mut(&scanout_id)
                    .ok_or(ErrInvalidScanoutId)?;
            }
        };

        // Virtio spec: "The driver can use resource_id = 0 to disable a scanout."
        if resource_id == 0 {
            // Ignore any initial set_scanout(..., resource_id: 0) calls.
            if scanout.resource_id.is_some() {
                scanout.release_surface(&self.display);
                if self.native_profile_prepared && matches!(scanout_type, SurfaceType::Scanout) {
                    // Disable pixels while retaining independent profile discovery.
                    // Preparation never binds or submits a resource.
                    scanout.create_surface(&self.display, None, None)?;
                }
            }

            scanout.resource_id = None;
            // A cursor with no surface is overlayed onto nothing, and saying so keeps
            // `parent_scanout_id` an answer to "where is the cursor now" rather than "where was it
            // last" -- which is what both `move_cursor` and the scanout-disable edge ask it.
            if matches!(scanout_type, SurfaceType::Cursor) {
                scanout.parent_scanout_id = None;
            }
            return Ok(OkNoData);
        }

        let resource = self
            .resources
            .get_mut(&resource_id)
            .ok_or(ErrInvalidResourceId)?;

        // Ensure scanout has a display surface.
        let previous_surface_id = scanout.surface_id;
        match scanout_type {
            SurfaceType::Cursor => {
                if let Some(scanout_parent_surface_id) = scanout_parent_surface_id {
                    scanout.create_surface(
                        &self.display,
                        Some(scanout_parent_surface_id),
                        scanout_rect,
                    )?;
                    // The parenting just happened (or was already in force -- create_surface is a
                    // no-op when the parent is unchanged); record which scanout it was against.
                    // Not recorded when the parent scanout has no surface of its own, because then
                    // the cursor was not re-parented and still hangs off whatever it hung off.
                    scanout.parent_scanout_id = Some(scanout_id);
                }
            }
            SurfaceType::Scanout => {
                scanout.create_surface(&self.display, None, scanout_rect)?;
            }
        }

        if resource.scanout_data != scanout_data || scanout.surface_id != previous_surface_id {
            resource.transition_display_import(
                &mut self.display.borrow_mut(),
                DisplayImportState::Unknown,
            );
        }
        resource.scanout_data = scanout_data;

        let queried_fourcc = resource.format_fourcc.is_none().then(|| {
            self.rutabaga
                .query(resource_id)
                .ok()
                .map(|query| query.drm_fourcc)
        }).flatten();
        let buffer_fourcc = surface_fourcc(
            scanout_type,
            scanout_data.map(|data| data.drm_format.into()),
            resource.format_fourcc,
            queried_fourcc,
        );
        if let Some(surface_id) = scanout.surface_id {
            self.display
                .borrow_mut()
                .set_buffer_fourcc(surface_id, buffer_fourcc)?;
        }

        // `resource_id` has already been verified to be non-zero
        let resource_id = match NonZeroU32::new(resource_id) {
            Some(id) => id,
            None => return Ok(OkNoData),
        };
        scanout.resource_id = Some(resource_id);

        Ok(OkNoData)
    }

    pub fn suspend(&self) -> anyhow::Result<()> {
        self.rutabaga
            .suspend()
            .context("failed to suspend rutabaga")
    }

    /// Stop direct scanout consumption before reset while retaining every
    /// surface, import, resource and context until genuine readers drain.
    pub fn request_display_detach_for_reset(&mut self) -> bool {
        self.display.borrow_mut().request_reset_detach()
    }

    /// Reset the device to a clean state on a guest-initiated device reset: forget each scanout's
    /// resource association and drop every resource/context (ours and rutabaga's), while keeping
    /// the rutabaga render server alive so re-init is instant. Lets a guest that takes the device
    /// over from another one (UEFI firmware -> OS) recreate resource ids from scratch -- rutabaga
    /// rejects a duplicate resource id otherwise.
    pub fn reset(&mut self) -> anyhow::Result<()> {
        let reset_native_geometry = self.native_geometry_native_only;
        let next_geometry_reset = self.native_geometry_reset_generation.checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("native geometry reset generation exhausted"))?;
        if self.has_deferred_native_ahb() || !self.pending_flip_fences.is_empty()
            || self.poll_native_blt_outputs()? {
            return Err(anyhow::anyhow!(
                "cannot reset GPU while display readers or native AHB holders remain"
            ));
        }
        // Worker has drained genuine renderer fences and display readers.
        // Retire confirmed AND partial native imports through checked backend
        // detach before releasing any scanout, import or resource owner. A
        // failed detach leaves unresolved owners available for VM teardown.
        self.rutabaga.retire_native_imports_for_reset()
            .context("checked native renderer retirement failed")?;
        self.rutabaga.check_reset().context("renderer reset preflight failed")?;
        self.native_blt_outputs.clear_released(&mut self.display.borrow_mut())
            .map_err(|e| anyhow::anyhow!("cannot retire owned Blt outputs: {e:?}"))?;
        // A device reset is the guest handing the display back -- the firmware finishing, or an
        // OS taking over from it. Whether the new guest wants to display through this device is
        // its own decision, made by binding a scanout; until it does, another source may have the
        // display immediately rather than after the idle grace period. This is the moment a
        // Windows guest (no virtio-gpu driver, so it never binds one) hands over to the simplefb
        // bridge for good.
        self.guest_scanout_bound = false;
        self.last_guest_present = None;
        for scanout in self.scanouts.values_mut() {
            scanout.resource_id = None;
            // Drop the previous guest's surface: update_scanout_resource() only recreates a
            // surface when the modeset size differs from scanout.width/height, so after the
            // restore below, an OS modeset to the configured size would otherwise keep using a
            // stale firmware-geometry surface (its content posted top-left into a larger frame).
            scanout.release_surface(&self.display);
            // Also restore the configured boot resolution. set_scanout() tracks the guest's
            // modesets in scanout.width/height, which GET_DISPLAY_INFO then reports; a device
            // reset means a NEW guest is taking over, and the previous guest's last modeset
            // (e.g. the UEFI firmware console at 800x600) must not leak into it. The guest
            // virtio-gpu driver prunes any EDID *preferred* mode that mismatches display info
            // by >16px, so a leaked firmware resolution permanently locks the OS out of the
            // configured mode and it falls back to an arbitrary (wrong-aspect) one.
            if let Some(params) = &scanout.display_params {
                let (width, height) = params.get_virtual_display_size();
                info!(
                    "gpu reset: scanout {:?} restored {}x{} -> {}x{}, surface dropped",
                    scanout.scanout_id, scanout.width, scanout.height, width, height
                );
                scanout.width = width;
                scanout.height = height;
            }
        }
        // Hide before releasing, and not instead of it: `release_surface` drops crosvm's handle to
        // the surface, which at neither sink is what removes the pointer from the screen. The
        // Android surface is never destroy_android_surface'd (the app keeps the cursor Surface and
        // the last buffer posted to it), and `VncCursorSurface` has no Drop, so the composited
        // pointer and the RFB cursor both outlive it. Both sinks do act on the hide -- the Android
        // one parks the layer at CURSOR_HIDDEN_POS, VNC clears fb.cursor.visible and sends
        // rfbSetCursor(NULL) -- but only while the surface is still here to be told.
        self.cursor_scanout
            .set_cursor_visible(&self.display, false)
            .map_err(|e| anyhow::anyhow!("gpu reset: failed to hide the cursor: {}", e))?;
        self.cursor_scanout.resource_id = None;
        self.cursor_scanout.parent_scanout_id = None;
        self.cursor_scanout.release_surface(&self.display);
        {
            let mut display = self.display.borrow_mut();
            for resource in self.resources.values_mut() {
                resource.transition_display_import(&mut display, DisplayImportState::Unknown);
            }
        }
        self.rutabaga.reset().context("failed to reset rutabaga")?;
        if reset_native_geometry {
            // Worker reset has already drained genuine consumers. The bridge
            // outlives Rust wrappers, so explicitly retire its committed mode
            // after renderer reset, before publishing the new reset domain.
            // A refusal is a half-reset teardown, never a successful reset.
            self.display.borrow().reset_native_scanout(
                self.native_geometry_reset_generation, next_geometry_reset)
                .context("failed to retire native bridge geometry after renderer reset")?;
        }
        // The renderer has now released every backend resource, so it is safe
        // to drop the VMM's references on growable-pool ranges.  Keep the
        // GuestMemory clone across reset for the next activation; it is the
        // same VM RAM and is replaced on resume if the transport supplies a
        // new handle.
        if let Some(mem) = self.guest_memory.clone() {
            for resource in self.resources.values_mut() {
                if let Some(refs) = resource.pool_refs.take() {
                    mem.pool_unref_iovecs(&refs[..]);
                }
            }
        }
        self.resources.clear();
        for scanout in self.scanouts.values_mut() { scanout.native_geometry = None; scanout.native_profile = None; }
        self.native_geometry_reset_generation = next_geometry_reset;
        self.native_profile_prepared = false;
        Ok(())
    }

    pub fn snapshot(&self) -> anyhow::Result<VirtioGpuSnapshot> {
        if self.native_geometry_native_only {
            return Err(anyhow::anyhow!("native geometry snapshot is unsupported"));
        }
        let snapshot_directory_tempdir = if let Some(dir) = &self.snapshot_scratch_directory {
            tempfile::tempdir_in(dir).with_context(|| {
                format!(
                    "failed to create tempdir in {} for gpu rutabaga snapshot",
                    dir.display()
                )
            })?
        } else {
            tempfile::tempdir().context("failed to create tempdir for gpu rutabaga snapshot")?
        };
        let snapshot_directory = snapshot_directory_tempdir.path();

        Ok(VirtioGpuSnapshot {
            scanouts: self
                .scanouts
                .iter()
                .map(|(i, s)| (*i, s.snapshot()))
                .collect(),
            scanouts_updated: self.scanouts_updated.load(Ordering::SeqCst),
            cursor_scanout: self.cursor_scanout.snapshot(),
            rutabaga: {
                self.rutabaga
                    .snapshot(snapshot_directory)
                    .context("failed to snapshot rutabaga")?;

                pack_directory_to_snapshot(snapshot_directory).with_context(|| {
                    format!(
                        "failed to pack rutabaga snapshot from {}",
                        snapshot_directory.display()
                    )
                })?
            },
            resources: self
                .resources
                .iter()
                .map(|(i, r)| (*i, r.snapshot()))
                .collect(),
        })
    }

    pub fn restore(&mut self, snapshot: VirtioGpuSnapshot) -> anyhow::Result<()> {
        if self.has_native_blt_output_state() {
            return Err(anyhow::anyhow!("reset owned Blt outputs before restoring GPU state"));
        }
        self.deferred_snapshot_load = Some(snapshot);
        Ok(())
    }

    pub fn resume(&mut self, mem: &GuestMemory) -> anyhow::Result<()> {
        self.guest_memory = Some(mem.clone());
        if let Some(snapshot) = self.deferred_snapshot_load.take() {
            assert!(self.scanouts.keys().eq(snapshot.scanouts.keys()));
            for (i, s) in snapshot.scanouts.into_iter() {
                self.scanouts
                    .get_mut(&i)
                    .unwrap()
                    .restore(
                        s,
                        // Only the cursor scanout can have a parent.
                        None,
                        &self.display,
                    )
                    .context("failed to restore scanouts")?;
            }
            self.scanouts_updated
                .store(snapshot.scanouts_updated, Ordering::SeqCst);

            let cursor_parent_surface_id = snapshot
                .cursor_scanout
                .parent_scanout_id
                .and_then(|i| self.scanouts.get(&i).unwrap().surface_id);
            self.cursor_scanout
                .restore(
                    snapshot.cursor_scanout,
                    cursor_parent_surface_id,
                    &self.display,
                )
                .context("failed to restore cursor scanout")?;

            let snapshot_directory_tempdir = if let Some(dir) = &self.snapshot_scratch_directory {
                tempfile::tempdir_in(dir).with_context(|| {
                    format!(
                        "failed to create tempdir in {} for gpu rutabaga snapshot",
                        dir.display()
                    )
                })?
            } else {
                tempfile::tempdir().context("failed to create tempdir for gpu rutabaga snapshot")?
            };
            let snapshot_directory = snapshot_directory_tempdir.path();

            unpack_snapshot_to_directory(snapshot_directory, snapshot.rutabaga).with_context(
                || {
                    format!(
                        "failed to unpack rutabaga snapshot to {}",
                        snapshot_directory.display()
                    )
                },
            )?;
            self.rutabaga
                .restore(snapshot_directory)
                .context("failed to restore rutabaga")?;

            for (id, s) in snapshot.resources.into_iter() {
                let backing_iovecs = s.backing_iovecs.clone();
                let shmem_offset = s.shmem_offset;
                self.resources.insert(id, VirtioGpuResource::restore(s));
                if let Some(backing_iovecs) = backing_iovecs {
                    self.attach_backing(id, mem, backing_iovecs)
                        .context("failed to restore resource backing")?;
                }
                if let Some(shmem_offset) = shmem_offset {
                    self.resource_map_blob(id, shmem_offset)
                        .context("failed to restore resource mapping")?;
                }
            }
        }

        self.rutabaga.resume().context("failed to resume rutabaga")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARENA_SIZE: u64 = 8 << 20;

    fn native_description() -> SharedAllocationDescription {
        SharedAllocationDescription {
            version: 1,
            size: 64,
            buffer_id: 1,
            allocation_size: 8192,
            modifier: DRM_FORMAT_MOD_LINEAR,
            plane_offset: 0,
            plane_stride: 256,
            width: 64,
            height: 32,
            fourcc: DRM_FORMAT_ABGR8888,
            plane_count: 1,
            layout_flags: 1,
        }
    }

    fn native_scanout_data() -> VirtioScanoutBlobData {
        VirtioScanoutBlobData {
            width: 64,
            height: 32,
            drm_format: rutabaga_gfx::DrmFormat::new(b'A', b'B', b'2', b'4'),
            strides: [256, 0, 0, 0],
            offsets: [0, 0, 0, 0],
        }
    }

    fn native_create(size: u64, flags: u32) -> ResourceCreateBlob {
        ResourceCreateBlob {
            blob_mem: VIRTIO_GPU_BLOB_MEM_HOST3D,
            blob_flags: flags,
            blob_id: 0,
            size,
        }
    }

    #[test]
    fn native_ahb_zero_size_negotiates_authoritative_extent() {
        let (create, negotiated) = normalize_native_ahb_create(
            native_create(0, VIRTIO_GPU_BLOB_FLAG_USE_NATIVE_AHB),
            0x12_3000,
        )
        .unwrap();
        assert!(negotiated);
        assert_eq!(create.size, 0x12_3000);
    }

    #[test]
    fn native_ahb_known_size_preserves_legacy_create_contract() {
        let (create, negotiated) = normalize_native_ahb_create(
            native_create(0x12_3000, VIRTIO_GPU_BLOB_FLAG_USE_NATIVE_AHB),
            0x12_3000,
        )
        .unwrap();
        assert!(!negotiated);
        assert_eq!(create.size, 0x12_3000);
    }

    #[test]
    fn native_ahb_negotiation_rejects_wrong_size_or_missing_private_flag() {
        assert!(normalize_native_ahb_create(
            native_create(0x10_0000, VIRTIO_GPU_BLOB_FLAG_USE_NATIVE_AHB),
            0x12_3000,
        )
        .is_none());
        assert!(normalize_native_ahb_create(native_create(0, 0), 0x12_3000).is_none());
        assert!(normalize_native_ahb_create(
            native_create(0, VIRTIO_GPU_BLOB_FLAG_USE_NATIVE_AHB),
            0,
        )
        .is_none());
    }

    #[test]
    fn native_ahb_v2_accepts_only_real_allocator_byte_order_and_bounded_extent() {
        assert!(native_ahb_v2_layout_is_supported(
            3040,
            1904,
            DRM_FORMAT_ABGR8888
        ));
        assert!(native_ahb_v2_layout_is_supported(
            3040,
            1904,
            DRM_FORMAT_ARGB8888
        ));
        assert!(!native_ahb_v2_layout_is_supported(
            0,
            1904,
            DRM_FORMAT_ABGR8888
        ));
        assert!(!native_ahb_v2_layout_is_supported(
            8193,
            1904,
            DRM_FORMAT_ABGR8888
        ));
    }

    #[test]
    fn native_ahb_scanout_accepts_authenticated_layout() {
        let description = native_description();
        assert!(native_ahb_scanout_layout_is_valid(
            description,
            native_scanout_data(),
            description.allocation_size,
        ));
    }

    #[test]
    fn native_ahb_scanout_rejects_layout_mismatches() {
        let description = native_description();

        let mut data = native_scanout_data();
        data.width += 1;
        assert!(!native_ahb_scanout_layout_is_valid(
            description,
            data,
            description.allocation_size,
        ));

        let mut data = native_scanout_data();
        data.drm_format = rutabaga_gfx::DrmFormat::new(b'X', b'R', b'2', b'4');
        assert!(!native_ahb_scanout_layout_is_valid(
            description,
            data,
            description.allocation_size,
        ));

        let mut data = native_scanout_data();
        data.strides[0] += 4;
        assert!(!native_ahb_scanout_layout_is_valid(
            description,
            data,
            description.allocation_size,
        ));

        let mut data = native_scanout_data();
        data.offsets[0] = 256;
        assert!(!native_ahb_scanout_layout_is_valid(
            description,
            data,
            description.allocation_size,
        ));

        let mut data = native_scanout_data();
        data.strides[1] = 256;
        assert!(!native_ahb_scanout_layout_is_valid(
            description,
            data,
            description.allocation_size,
        ));

        let mut data = native_scanout_data();
        data.offsets[2] = 256;
        assert!(!native_ahb_scanout_layout_is_valid(
            description,
            data,
            description.allocation_size,
        ));
    }

    #[test]
    fn native_ahb_scanout_rejects_unauthenticated_resource_extent() {
        let description = native_description();
        assert!(!native_ahb_scanout_layout_is_valid(
            description,
            native_scanout_data(),
            description.allocation_size - 1,
        ));
    }

    #[test]
    fn native_ahb_scanout_rejects_unauthenticated_description() {
        let mutations: &[fn(&mut SharedAllocationDescription)] = &[
            |description: &mut SharedAllocationDescription| description.modifier = 1,
            |description| description.plane_count = 2,
            |description| description.layout_flags = 0,
            |description| description.fourcc = DRM_FORMAT_XRGB8888,
        ];
        for mutate in mutations {
            let mut description = native_description();
            mutate(&mut description);
            assert!(!native_ahb_scanout_layout_is_valid(
                description,
                native_scanout_data(),
                description.allocation_size,
            ));
        }
    }

    #[test]
    fn display_import_fallback_stays_cached_for_same_consumer() {
        let mut state = DisplayImportState::CpuFallback {
            consumer_generation: 7,
        };

        assert!(!display_import_allowed_for_generation(&mut state, 7));
        assert_eq!(
            state,
            DisplayImportState::CpuFallback {
                consumer_generation: 7
            }
        );
    }

    #[test]
    fn display_import_fallback_retries_after_surface_replacement() {
        let mut state = DisplayImportState::CpuFallback {
            consumer_generation: 7,
        };

        assert!(display_import_allowed_for_generation(&mut state, 8));
        assert_eq!(state, DisplayImportState::Unknown);
    }

    #[test]
    fn display_import_unknown_is_allowed() {
        let mut state = DisplayImportState::Unknown;
        assert!(display_import_allowed_for_generation(&mut state, 1));
        assert_eq!(state, DisplayImportState::Unknown);
    }

    #[test]
    fn drm2kgsl_bar_range_requires_guarded_offset() {
        assert!(!drm2kgsl_bar_range_is_valid(
            DRM2KGSL_BAR_BASE_GUARD - 4096,
            DRM2KGSL_BAR_BASE_GUARD - 4096,
            4096,
            ARENA_SIZE,
        ));
        assert!(drm2kgsl_bar_range_is_valid(
            DRM2KGSL_BAR_BASE_GUARD,
            DRM2KGSL_BAR_BASE_GUARD,
            4096,
            ARENA_SIZE,
        ));
    }

    #[test]
    fn drm2kgsl_bar_range_requires_guest_offset_match() {
        assert!(!drm2kgsl_bar_range_is_valid(
            DRM2KGSL_BAR_BASE_GUARD + 4096,
            DRM2KGSL_BAR_BASE_GUARD,
            4096,
            ARENA_SIZE,
        ));
    }

    #[test]
    fn drm2kgsl_bar_range_rejects_extent_outside_arena() {
        let offset = ARENA_SIZE - 4096;
        assert!(drm2kgsl_bar_range_is_valid(
            offset, offset, 4096, ARENA_SIZE
        ));
        assert!(!drm2kgsl_bar_range_is_valid(
            offset, offset, 8192, ARENA_SIZE
        ));
        assert!(!drm2kgsl_bar_range_is_valid(
            DRM2KGSL_BAR_BASE_GUARD,
            DRM2KGSL_BAR_BASE_GUARD,
            4096,
            DRM2KGSL_BAR_BASE_GUARD,
        ));
    }

    #[test]
    fn pool_offset_wire_conversion_rejects_truncation() {
        assert_eq!(pool_offset_to_wire(u32::MAX as u64), Some(u32::MAX));
        assert_eq!(pool_offset_to_wire(u32::MAX as u64 + 1), None);
    }
}
