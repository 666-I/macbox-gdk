//! Generic `XboxBvhBuilder.dll` import interception for Apple Silicon Metal
//! hardware ray tracing (`MACBOX_METAL_HW_RT=1`).
//!
//! Intercepts the four standard Xbox GDK `XboxBvhBuilder.dll` C++ exports
//! (`Prebuild`, `Build`, `Rehydrate`, `Copy`) without any title-specific RVAs:
//! - Maps built BLASes and TLASes by their destination virtual address
//!   (`DestAccelerationStructureData`) in title memory.
//! - Builds native `MTLAccelerationStructure`s via `crate::metal::rt` and
//!   registers each TLAS's 64-byte `IRRaytracingAccelerationStructureGPUHeader`
//!   so `D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE` descriptor slots
//!   bind directly to hardware RT structures.
//! - Shadows the original `XboxBvhBuilder.dll` calls while software `bvh.rs`
//!   fallback shaders remain active so no visual regressions occur.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use super::bridge::RtGeomDesc;
use super::rt::{self, Blas, MetalInstanceDesc, Tlas};

/// Whether hardware RT shadowing is enabled (`MACBOX_METAL_HW_RT=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("MACBOX_METAL_HW_RT")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

/// Whether hardware `RayQuery` shader substitution is active (`MACBOX_METAL_HW_RT_SHADERS=1`).
/// Only then should dim-11 RTAS SRV slots bind `IRRaytracingAccelerationStructureGPUHeader`
/// instead of the raw title-memory BVH buffer read by software `bvh.rs`.
pub(crate) fn hw_rt_shaders_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        enabled()
            && std::env::var("MACBOX_METAL_HW_RT_SHADERS")
                .ok()
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

pub(crate) fn hw_rt_all_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        hw_rt_shaders_enabled()
            && (std::env::var("MACBOX_METAL_HW_RT_ALL")
                .ok()
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                || std::env::var("MACBOX_METAL_HW_RT_CANDIDATES")
                    .ok()
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")))
    })
}
static ORIG_PREBUILD: AtomicUsize = AtomicUsize::new(0);
static ORIG_BUILD: AtomicUsize = AtomicUsize::new(0);
static ORIG_REHYDRATE: AtomicUsize = AtomicUsize::new(0);
static ORIG_COPY: AtomicUsize = AtomicUsize::new(0);

static BLAS_BUILT: AtomicU64 = AtomicU64::new(0);
static TLAS_BUILT: AtomicU64 = AtomicU64::new(0);
static BLAS_CPU_US: AtomicU64 = AtomicU64::new(0);
static TLAS_CPU_US: AtomicU64 = AtomicU64::new(0);
static TLAS_INSTS_TOTAL: AtomicU64 = AtomicU64::new(0);
static TLAS_MATCHED_TOTAL: AtomicU64 = AtomicU64::new(0);

struct BlasEntry {
    blas: Blas,
    refittable: bool,
    last_used_tlas: u64,
}

static BLAS_MAP: OnceLock<Mutex<HashMap<u64, BlasEntry>>> = OnceLock::new();
static BLAS_ALIAS: OnceLock<Mutex<HashMap<u64, u64>>> = OnceLock::new();
static TLAS_MAP: OnceLock<Mutex<HashMap<u64, Tlas>>> = OnceLock::new();
static RETIRED_BLAS_PREV: OnceLock<Mutex<Vec<u64>>> = OnceLock::new();
static RETIRED_BLAS_CURR: OnceLock<Mutex<Vec<u64>>> = OnceLock::new();

/// Single 32 MiB ring staging buffer for decoded format 53 indices, format 16
/// vertices, and TLAS instance descriptors — eliminates per-geometry buffer
/// allocations and residency-set churn during streaming/load.
const RT_STAGING_SIZE: usize = 32 << 20;

/// Returns true if `[va, va + len)` is committed readable memory in the title's
/// address space (`VirtualQuery`), preventing access violations on GPU-only or
/// unmapped addresses. Uses a per-TLAS-epoch 16-entry thread-local region cache
/// so repeated checks within the same committed heap avoid Wine `VirtualQuery`
/// (`virtual_mutex`) round-trips.
fn is_readable(va: u64, len: usize) -> bool {
    if va == 0 || len == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use std::cell::RefCell;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
        };
        struct VqCache {
            epoch: u64,
            next: usize,
            slots: [(usize, usize); 16],
        }
        thread_local! {
            static VQ_CACHE: RefCell<VqCache> = const {
                RefCell::new(VqCache { epoch: u64::MAX, next: 0, slots: [(0, 0); 16] })
            };
        }
        let va_u = va as usize;
        let req_end = va_u.saturating_add(len);
        let epoch = TLAS_BUILT.load(Ordering::Relaxed);
        let hit = VQ_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            if c.epoch != epoch {
                c.epoch = epoch;
                c.next = 0;
                c.slots = [(0, 0); 16];
                return false;
            }
            c.slots.iter().any(|&(b, e)| b != 0 && va_u >= b && req_end <= e)
        });
        if hit {
            return true;
        }
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let got = unsafe {
            VirtualQuery(
                va as *const std::ffi::c_void,
                &mut info,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if got == 0 || info.State != MEM_COMMIT {
            return false;
        }
        if (info.Protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
            return false;
        }
        let base = info.BaseAddress as usize;
        let end = base.saturating_add(info.RegionSize);
        if req_end <= end {
            VQ_CACHE.with(|c| {
                let mut c = c.borrow_mut();
                let idx = c.next & 15;
                c.slots[idx] = (base, end);
                c.next = c.next.wrapping_add(1);
            });
            true
        } else {
            false
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (va, len);
        true
    }
}
struct StagingRing {
    handle: u64,
    cpu: *mut u8,
    cap: usize,
    head: usize,
}
// SAFETY: `cpu` points into a shared Metal buffer valid for the process lifetime,
// and all accesses are serialized under `RT_STAGING`'s mutex.
unsafe impl Send for StagingRing {}

static RT_STAGING: OnceLock<Mutex<Option<StagingRing>>> = OnceLock::new();

fn alloc_staging(m: &super::Metal, bytes: usize) -> Option<(u64, u64, *mut u8)> {
    let need = (bytes.max(16) + 15) & !15;
    if need > RT_STAGING_SIZE {
        return None;
    }
    let cell = RT_STAGING.get_or_init(|| Mutex::new(None));
    let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
    let ring = match guard.as_mut() {
        Some(r) => r,
        None => {
            let buf = m.new_buffer(RT_STAGING_SIZE)?;
            guard.insert(StagingRing {
                handle: buf.handle,
                cpu: buf.cpu as *mut u8,
                cap: RT_STAGING_SIZE,
                head: 0,
            })
        }
    };
    if ring.head + need > ring.cap {
        ring.head = 0;
    }
    let off = ring.head;
    ring.head += need;
    // SAFETY: `off + need <= ring.cap`.
    let ptr = unsafe { ring.cpu.add(off) };
    Some((ring.handle, off as u64, ptr))
}

fn blas_map() -> &'static Mutex<HashMap<u64, BlasEntry>> {
    BLAS_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tlas_map() -> &'static Mutex<HashMap<u64, Tlas>> {
    TLAS_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// D3D12 `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS` (24 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct D3d12Inputs {
    /// `0` = TOP_LEVEL, `1` = BOTTOM_LEVEL.
    ty: u32,
    flags: u32,
    num_descs: u32,
    /// `0` = ARRAY, `1` = ARRAY_OF_POINTERS.
    descs_layout: u32,
    /// InstanceDescs VA (TLAS) or pointer to `D3D12_RAYTRACING_GEOMETRY_DESC` array (BLAS).
    data: u64,
}

/// D3D12 `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct D3d12BuildDesc {
    dest_va: u64,
    inputs: D3d12Inputs,
    src_va: u64,
    scratch_va: u64,
}

/// D3D12 `D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC` (48 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct D3d12TrianglesDesc {
    transform3x4_va: u64,
    index_format: u32,
    vertex_format: u32,
    index_count: u32,
    vertex_count: u32,
    index_buffer_va: u64,
    vertex_buffer_va: u64,
    vertex_stride: u64,
}

/// D3D12 `D3D12_RAYTRACING_GEOMETRY_DESC` (56 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct D3d12GeomDesc {
    /// `0` = TRIANGLES, `1` = PROCEDURAL_PRIMITIVE_AABBS.
    ty: u32,
    /// Bit 0 = OPAQUE.
    flags: u32,
    tris: D3d12TrianglesDesc,
}

/// D3D12 `D3D12_RAYTRACING_INSTANCE_DESC` (64 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct D3d12InstanceDesc {
    transform: [[f32; 4]; 3],
    id_and_mask: u32,
    contrib_and_flags: u32,
    blas_va: u64,
}

/// Records the original `XboxBvhBuilder.dll` export address and returns our
/// hook function pointer if `symbol` is one of the four RT builder exports.
pub fn hook_symbol(symbol: &str, original: usize) -> Option<usize> {
    if !enabled() || original == 0 {
        return None;
    }
    if symbol.starts_with("?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@") {
        ORIG_PREBUILD.store(original, Ordering::Release);
        return Some(prebuild as *const () as usize);
    }
    if symbol.starts_with("?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@") {
        ORIG_BUILD.store(original, Ordering::Release);
        return Some(build as *const () as usize);
    }
    if symbol.starts_with("?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@") {
        ORIG_REHYDRATE.store(original, Ordering::Release);
        return Some(rehydrate as *const () as usize);
    }
    if symbol.starts_with("?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@") {
        ORIG_COPY.store(original, Ordering::Release);
        return Some(copy as *const () as usize);
    }
    None
}

/// Returns `(blas_built, tlas_built, blas_cpu_ms, tlas_cpu_ms, avg_insts, avg_matched)` for telemetry.
pub fn stats() -> (u64, u64, u64, u64, u64, u64) {
    let b = BLAS_BUILT.load(Ordering::Relaxed);
    let t = TLAS_BUILT.load(Ordering::Relaxed);
    let bus = BLAS_CPU_US.swap(0, Ordering::Relaxed) / 1000;
    let tus = TLAS_CPU_US.swap(0, Ordering::Relaxed) / 1000;
    let insts = TLAS_INSTS_TOTAL.load(Ordering::Relaxed);
    let matched = TLAS_MATCHED_TOTAL.load(Ordering::Relaxed);
    let denom = t.max(1);
    (b, t, bus, tus, insts / denom, matched / denom)
}

pub extern "system" fn prebuild(this: usize, inputs: *const u8, stream: *const u8, info: *mut u8) {
    let orig = ORIG_PREBUILD.load(Ordering::Acquire);
    if orig != 0 {
        let f: extern "system" fn(usize, *const u8, *const u8, *mut u8) =
            unsafe { std::mem::transmute(orig) };
        f(this, inputs, stream, info);
    }
}

pub extern "system" fn build(this: usize, list: usize, count: u32, descs: *const u8) {
    shadow_build_batch(count, descs);
    if hw_rt_all_enabled() {
        return;
    }
    let orig = ORIG_BUILD.load(Ordering::Acquire);
    if orig != 0 {
        let f: extern "system" fn(usize, usize, u32, *const u8) =
            unsafe { std::mem::transmute(orig) };
        f(this, list, count, descs);
    }
}

pub extern "system" fn rehydrate(
    this: usize,
    list: usize,
    count: u32,
    descs: *const u8,
    cpu: *const u64,
) -> i32 {
    shadow_build_batch(count, descs);
    let orig = ORIG_REHYDRATE.load(Ordering::Acquire);
    if orig != 0 {
        let f: extern "system" fn(usize, usize, u32, *const u8, *const u64) -> i32 =
            unsafe { std::mem::transmute(orig) };
        return f(this, list, count, descs, cpu);
    }
    0
}

pub extern "system" fn copy(this: usize, list: usize, dest: u64, source: u64, mode: u32) {
    // Alias/register destination VA for both TLAS headers and compacted/copied BLASes.
    if let Some(hdr) = rt::lookup_tlas_header(source) {
        rt::register_tlas_header(dest, hdr);
    }
    if dest != 0 && source != 0 {
        BLAS_ALIAS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(dest, source);
    }
    let orig = ORIG_COPY.load(Ordering::Acquire);
    if orig != 0 {
        let f: extern "system" fn(usize, usize, u64, u64, u32) =
            unsafe { std::mem::transmute(orig) };
        f(this, list, dest, source, mode);
    }
}

fn shadow_build_batch(count: u32, descs: *const u8) {
    let Some(m) = super::metal() else { return };
    if descs.is_null() || count == 0 || !m.supports_raytracing() {
        return;
    }
    let total_bytes = (count as usize).saturating_mul(std::mem::size_of::<D3d12BuildDesc>());
    if !is_readable(descs as u64, total_bytes) {
        return;
    }
    let slice = unsafe { std::slice::from_raw_parts(descs.cast::<D3d12BuildDesc>(), count as usize) };
    for d in slice {
        if d.dest_va == 0 || d.inputs.num_descs == 0 {
            continue;
        }
        match d.inputs.ty {
            1 => shadow_build_blas(m, d),
            0 => shadow_build_tlas(m, d),
            _ => {}
        }
    }
}

/// Decodes Xbox GDK packed index format 53 into `R16_UINT` triangle indices
/// (`3 * triangles` entries). `swap` exchanges corners 0 and 2 (geometry stride bit 15).
pub(crate) fn decode_format53_indices(src: &[u8], triangles: usize, swap: bool) -> Option<Vec<u16>> {
    if src.len() < 12 {
        return None;
    }
    let u32_at = |off: usize| -> Option<u32> {
        let bytes: [u8; 4] = src.get(off..off + 4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes))
    };
    let u16_at = |off: usize| -> Option<u16> {
        let bytes: [u8; 2] = src.get(off..off + 2)?.try_into().ok()?;
        Some(u16::from_le_bytes(bytes))
    };
    let blocks = (u32_at(0)? & 0x1FFFF) as usize;
    let words = u32_at(4)? as usize;
    let first = 12usize.checked_add(blocks.checked_mul(16)?)?;
    let at = first.checked_add(words.checked_mul(4)?)?;
    let mut out = Vec::with_capacity(triangles * 3);
    for t in 0..triangles {
        if t >= words {
            out.extend_from_slice(&[0, 0, 0]);
            continue;
        }
        let tri = u32_at(first + 4 * t)?;
        let blk = (tri >> 21) as usize;
        let rec0 = u32_at(12 + 16 * blk)?;
        let rec1 = u32_at(16 + 16 * blk)?;
        let base = ((((rec0 >> 14) & 1) << 16) | (rec1 & 0xFFFF)) as usize;
        let mut c0 = (tri & 0x7F) as usize;
        let c1 = ((tri >> 7) & 0x7F) as usize;
        let mut c2 = ((tri >> 14) & 0x7F) as usize;
        if swap {
            std::mem::swap(&mut c0, &mut c2);
        }
        out.push(u16_at(at + 2 * (base + c0)).unwrap_or(0));
        out.push(u16_at(at + 2 * (base + c1)).unwrap_or(0));
        out.push(u16_at(at + 2 * (base + c2)).unwrap_or(0));
    }
    Some(out)
}

/// Decodes Xbox GDK quantized vertex format 16 (32-byte header immediately
/// preceding `verts` + 8-byte vertices at `stride`) into `R32G32B32_FLOAT`.
pub(crate) fn decode_format16_vertices(
    header: &[u32; 8],
    verts: &[u8],
    count: usize,
    stride: usize,
) -> Vec<[f32; 3]> {
    let offset = [
        f32::from_bits(header[0]),
        f32::from_bits(header[1]),
        f32::from_bits(header[2]),
    ];
    let mode = header[3];
    let scale = [
        f32::from_bits(header[4]),
        f32::from_bits(header[5]),
        f32::from_bits(header[6]),
    ];
    let step = stride.max(8);
    let mut out = Vec::with_capacity(count);
    for v in 0..count {
        let off = v * step;
        let Some(chunk) = verts.get(off..off + 8) else {
            out.push([0.0; 3]);
            continue;
        };
        let d0 = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let d1 = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        let q = [d0 >> 8, ((d1 & 0xFFFF) << 8) | (d0 & 0xFF), d1 >> 16];
        let p = [
            q[0] as f32 * scale[0] + offset[0],
            q[1] as f32 * scale[1] + offset[1],
            q[2] as f32 * scale[2] + offset[2],
        ];
        out.push(match mode {
            0 => [p[2], p[1], p[0]],
            1 => [p[1], p[2], p[0]],
            _ => p,
        });
    }
    out
}

#[inline]
fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = u32::from((bits >> 15) & 1) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let frac = u32::from(bits & 0x3FF);
    let out = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            let mut m = frac;
            let mut e = 127 - 14;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x3FF) << 13)
        }
    } else if exp == 31 {
        sign | (0xFF << 23) | (frac << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (frac << 13)
    };
    f32::from_bits(out)
}

fn shadow_build_blas(m: &super::Metal, d: &D3d12BuildDesc) {
    let t0 = std::time::Instant::now();
    if d.inputs.data == 0 {
        return;
    }
    let n = d.inputs.num_descs as usize;
    let table_bytes = if d.inputs.descs_layout == 1 {
        n.saturating_mul(8)
    } else {
        n.saturating_mul(std::mem::size_of::<D3d12GeomDesc>())
    };
    if !is_readable(d.inputs.data, table_bytes) {
        return;
    }
    let mut geoms = Vec::with_capacity(n);
    for i in 0..n {
        let g = unsafe {
            if d.inputs.descs_layout == 1 {
                let ptr = *(d.inputs.data as *const *const D3d12GeomDesc).add(i);
                if ptr.is_null() || !is_readable(ptr as u64, std::mem::size_of::<D3d12GeomDesc>()) {
                    continue;
                }
                *ptr
            } else {
                *(d.inputs.data as *const D3d12GeomDesc).add(i)
            }
        };
        if g.ty != 0 || g.tris.vertex_buffer_va == 0 || g.tris.vertex_count == 0 {
            continue;
        }
        let swap_corners = (g.tris.vertex_stride & 0x8000) != 0;
        let stride = (g.tris.vertex_stride & 0x7FFF).max(8);

        // Decode standard float3/float4 (6, 2), half4 (10), snorm16x4 (13), or quantized format 16.
        let (vhandle, voff, vstride) = if g.tris.vertex_format == 6 || g.tris.vertex_format == 2 {
            let min_stride = if g.tris.vertex_format == 2 { 16 } else { 12 };
            let eff_stride = stride.max(min_stride);
            let vbytes = u64::from(g.tris.vertex_count).saturating_mul(eff_stride).max(min_stride);
            if let Some(vplace) = super::memory::translate(g.tris.vertex_buffer_va, vbytes) {
                (vplace.handle, vplace.offset, eff_stride)
            } else if is_readable(g.tris.vertex_buffer_va, vbytes as usize)
                && let Some((sh, soff, sptr)) = alloc_staging(m, vbytes as usize)
            {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        g.tris.vertex_buffer_va as *const u8,
                        sptr,
                        vbytes as usize,
                    );
                }
                (sh, soff, eff_stride)
            } else {
                continue;
            }
        } else if g.tris.vertex_format == 10 || g.tris.vertex_format == 13 {
            let vc = g.tris.vertex_count as usize;
            let eff_stride = (stride as usize).max(8);
            let vlen = vc.saturating_mul(eff_stride);
            if !is_readable(g.tris.vertex_buffer_va, vlen) {
                continue;
            }
            let vsrc = unsafe {
                std::slice::from_raw_parts(g.tris.vertex_buffer_va as *const u8, vlen)
            };
            let is_f16 = g.tris.vertex_format == 10;
            let mut decoded = Vec::with_capacity(vc);
            for vi in 0..vc {
                let off = vi * eff_stride;
                let mut xyz = [0.0f32; 3];
                for k in 0..3 {
                    let bits = u16::from_le_bytes([vsrc[off + k * 2], vsrc[off + k * 2 + 1]]);
                    let f = if is_f16 {
                        f16_bits_to_f32(bits)
                    } else {
                        ((bits as i16) as f32 / 32767.0).clamp(-1.0, 1.0)
                    };
                    xyz[k] = if f.is_finite() { f } else { 0.0 };
                }
                decoded.push(xyz);
            }
            let bytes = (decoded.len() * 12).max(16);
            let Some((sh, soff, sptr)) = alloc_staging(m, bytes) else {
                continue;
            };
            unsafe {
                std::ptr::copy_nonoverlapping(
                    decoded.as_ptr().cast::<u8>(),
                    sptr,
                    decoded.len() * 12,
                );
            }
            (sh, soff, 12)
        } else if g.tris.vertex_format == 16 && g.tris.vertex_buffer_va >= 32 {
            let vc = g.tris.vertex_count as usize;
            let vlen = vc.saturating_mul(stride as usize);
            if !is_readable(g.tris.vertex_buffer_va - 32, 32 + vlen) {
                continue;
            }
            let hdr_ptr = (g.tris.vertex_buffer_va - 32) as *const [u32; 8];
            let hdr = unsafe { hdr_ptr.read_unaligned() };
            let vsrc = unsafe {
                std::slice::from_raw_parts(g.tris.vertex_buffer_va as *const u8, vlen)
            };
            let mut decoded = decode_format16_vertices(&hdr, vsrc, vc, stride as usize);
            for v in &mut decoded {
                if !v[0].is_finite() || !v[1].is_finite() || !v[2].is_finite() {
                    *v = [0.0; 3];
                }
            }
            let bytes = (decoded.len() * 12).max(16);
            let Some((sh, soff, sptr)) = alloc_staging(m, bytes) else {
                continue;
            };
            unsafe {
                std::ptr::copy_nonoverlapping(
                    decoded.as_ptr().cast::<u8>(),
                    sptr,
                    decoded.len() * 12,
                );
            }
            (sh, soff, 12)
        } else {
            continue;
        };

        let (ihandle, ioff, itype, icount) = if g.tris.index_buffer_va != 0 && g.tris.index_count > 0 {
            if g.tris.index_format == 53 {
                let tris = (g.tris.index_count as usize) / 3;
                if !is_readable(g.tris.index_buffer_va, 12) {
                    continue;
                }
                let hdr = unsafe {
                    std::slice::from_raw_parts(g.tris.index_buffer_va as *const u8, 12)
                };
                let blocks = (u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) & 0x1FFFF) as usize;
                let words = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                let est = 12 + blocks * 16 + words * 4 + (tris * 6).max(1024);
                if !is_readable(g.tris.index_buffer_va, est) {
                    continue;
                }
                let isrc = unsafe {
                    std::slice::from_raw_parts(g.tris.index_buffer_va as *const u8, est)
                };
                let Some(decoded) = decode_format53_indices(isrc, tris, swap_corners) else {
                    continue;
                };
                let bytes = (decoded.len() * 2).max(16);
                let Some((sh, soff, sptr)) = alloc_staging(m, bytes) else {
                    continue;
                };
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        decoded.as_ptr().cast::<u8>(),
                        sptr,
                        decoded.len() * 2,
                    );
                }
                (sh, soff, 1u64, decoded.len() as u64)
            } else {
                let (it, esz) = match g.tris.index_format {
                    57 => (1u64, 2u64), // R16_UINT
                    42 => (2u64, 4u64), // R32_UINT
                    _ => continue,
                };
                let ibytes = u64::from(g.tris.index_count).saturating_mul(esz).max(esz);
                if let Some(iplace) = super::memory::translate(g.tris.index_buffer_va, ibytes) {
                    (iplace.handle, iplace.offset, it, u64::from(g.tris.index_count))
                } else if is_readable(g.tris.index_buffer_va, ibytes as usize)
                    && let Some((sh, soff, sptr)) = alloc_staging(m, ibytes as usize)
                {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            g.tris.index_buffer_va as *const u8,
                            sptr,
                            ibytes as usize,
                        );
                    }
                    (sh, soff, it, u64::from(g.tris.index_count))
                } else {
                    continue;
                }
            }
        } else {
            (0, 0, 0, 0)
        };
        let (thandle, toff) = if g.tris.transform3x4_va != 0 {
            if let Some(tplace) = super::memory::translate(g.tris.transform3x4_va, 48) {
                (tplace.handle, tplace.offset)
            } else if is_readable(g.tris.transform3x4_va, 48)
                && let Some((sh, soff, sptr)) = alloc_staging(m, 48)
            {
                unsafe {
                    std::ptr::copy_nonoverlapping(g.tris.transform3x4_va as *const u8, sptr, 48);
                }
                (sh, soff)
            } else {
                (0, 0)
            }
        } else {
            (0, 0)
        };
        geoms.push(RtGeomDesc {
            vertex_buf: vhandle,
            vertex_offset: voff,
            vertex_stride: vstride,
            vertex_count: u64::from(g.tris.vertex_count),
            index_buf: ihandle,
            index_offset: ioff,
            index_count: icount,
            index_type: itype,
            transform_buf: thandle,
            transform_offset: toff,
            opaque: u64::from((g.flags & 1) != 0),
        });
    }
    if geoms.is_empty() {
        return;
    }
    let allow_refit = (d.inputs.flags & 1) != 0;
    let perform_update = (d.inputs.flags & 2) != 0;
    let tlas_gen = TLAS_BUILT.load(Ordering::Relaxed);
    if perform_update {
        let existing_handle = blas_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&d.dest_va)
            .and_then(|e| {
                e.last_used_tlas = tlas_gen;
                e.refittable.then_some(e.blas.handle)
            });
        if let Some(h) = existing_handle
            && m.rt_refit_blas(h, &geoms, false)
        {
            BLAS_BUILT.fetch_add(1, Ordering::Relaxed);
            BLAS_CPU_US.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
            return;
        }
    }
    if let Some(blas) = m.rt_build_blas(&geoms, false, allow_refit || perform_update) {
        BLAS_BUILT.fetch_add(1, Ordering::Relaxed);
        // Defer freeing replaced BLAS handles until after two TLAS rebuilds so
        // no active TLAS references a freed BLAS (`Invalid Resource`) while
        // preventing unbounded residency growth.
        if let Some(old) = blas_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                d.dest_va,
                BlasEntry {
                    blas,
                    refittable: allow_refit || perform_update,
                    last_used_tlas: tlas_gen,
                },
            )
        {
            RETIRED_BLAS_CURR
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(old.blas.handle);
        }
    }
    BLAS_CPU_US.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
}

fn shadow_build_tlas(m: &super::Metal, d: &D3d12BuildDesc) {
    let t0 = std::time::Instant::now();
    if d.inputs.data == 0 {
        return;
    }
    let n = d.inputs.num_descs as usize;
    if !is_readable(
        d.inputs.data,
        n.saturating_mul(std::mem::size_of::<D3d12InstanceDesc>()),
    ) {
        return;
    }
    let src = unsafe { std::slice::from_raw_parts(d.inputs.data as *const D3d12InstanceDesc, n) };
    let mut blas_handles: Vec<u64> = Vec::new();
    let mut blas_index: HashMap<u64, u32> = HashMap::new();
    let mut metal_insts: Vec<MetalInstanceDesc> = Vec::with_capacity(n);
    let mut matched_insts = 0u64;
    let tlas_gen = TLAS_BUILT.load(Ordering::Relaxed);
    {
        let mut map = blas_map().lock().unwrap_or_else(|e| e.into_inner());
        let aliases = BLAS_ALIAS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for inst in src {
            let mask = ((inst.id_and_mask >> 24) & 0xFF) as u8;
            if mask == 0 || inst.blas_va == 0 {
                metal_insts.push(MetalInstanceDesc::default());
                continue;
            }
            let resolved_va = aliases.get(&inst.blas_va).copied().unwrap_or(inst.blas_va);
            let Some(entry) = map.get_mut(&resolved_va) else {
                metal_insts.push(MetalInstanceDesc::default());
                continue;
            };
            entry.last_used_tlas = tlas_gen;
            let blas = &entry.blas;
            matched_insts += 1;
            let idx = *blas_index.entry(blas.handle).or_insert_with(|| {
                let id = blas_handles.len() as u32;
                blas_handles.push(blas.handle);
                id
            });
            let inst_flags = (inst.contrib_and_flags >> 24) & 0xF;
            let user_id = inst.id_and_mask & 0x00FF_FFFF;
            metal_insts.push(MetalInstanceDesc::from_d3d12_row_major(
                inst.transform,
                mask,
                idx,
                inst_flags,
                user_id,
            ));
        }
        // Evict stale BLASes unreferenced for >1,200 TLAS builds (~60s) when
        // the map grows past 1,536 entries so nearby buildings stay resident
        // on camera rotation while old streamed-out zones free VRAM promptly.
        if map.len() > 3072 && tlas_gen > 1200 {
            let cutoff = tlas_gen - 1200;
            let mut evicted = Vec::new();
            map.retain(|_, e| {
                if e.last_used_tlas < cutoff {
                    evicted.push(e.blas.handle);
                    false
                } else {
                    true
                }
            });
            if !evicted.is_empty() {
                RETIRED_BLAS_CURR
                    .get_or_init(|| Mutex::new(Vec::new()))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend(evicted);
            }
        }
    }
    if blas_handles.is_empty() {
        return;
    }
    let byte_len = (metal_insts.len() * std::mem::size_of::<MetalInstanceDesc>()).max(64);
    let Some((sh, soff, sptr)) = alloc_staging(m, byte_len) else {
        return;
    };
    unsafe {
        std::ptr::copy_nonoverlapping(
            metal_insts.as_ptr().cast::<u8>(),
            sptr,
            metal_insts.len() * std::mem::size_of::<MetalInstanceDesc>(),
        );
    }
    let allow_refit = (d.inputs.flags & 1) != 0;
    if let Some(tlas) = m.rt_build_tlas(sh, soff, metal_insts.len() as u64, &blas_handles, false, allow_refit) {
        TLAS_BUILT.fetch_add(1, Ordering::Relaxed);
        TLAS_INSTS_TOTAL.fetch_add(n as u64, Ordering::Relaxed);
        TLAS_MATCHED_TOTAL.fetch_add(matched_insts, Ordering::Relaxed);
        rt::register_tlas_header(d.dest_va, tlas.header_gpu_va);
        if let Some(old) = tlas_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(d.dest_va, tlas)
        {
            super::memory::bury_view(old.header_handle);
            super::memory::bury_view(old.handle);
        }
        // Advance the two-generation BLAS retirement ring now that a new TLAS
        // has been built against the current BLAS_MAP.
        let prev = RETIRED_BLAS_PREV.get_or_init(|| Mutex::new(Vec::new()));
        let curr = RETIRED_BLAS_CURR.get_or_init(|| Mutex::new(Vec::new()));
        let mut to_bury = Vec::new();
        {
            let mut p = prev.lock().unwrap_or_else(|e| e.into_inner());
            let mut c = curr.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::swap(&mut *p, &mut to_bury);
            std::mem::swap(&mut *p, &mut *c);
        }
        for h in to_bury {
            super::memory::bury_view(h);
        }
    }
    TLAS_CPU_US.fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_format16_quantized_vertices() {
        let header: [u32; 8] = [
            1.0f32.to_bits(),
            2.0f32.to_bits(),
            3.0f32.to_bits(),
            2, // identity swizzle (p0, p1, p2)
            0.5f32.to_bits(),
            0.25f32.to_bits(),
            1.0f32.to_bits(),
            0,
        ];
        // q = [10, 20, 30] -> d0 = (10 << 8) | (20 & 0xFF), d1 = (30 << 16) | (20 >> 8)
        let d0: u32 = (10 << 8) | 20;
        let d1: u32 = 30 << 16;
        let mut verts = Vec::new();
        verts.extend_from_slice(&d0.to_le_bytes());
        verts.extend_from_slice(&d1.to_le_bytes());
        let out = decode_format16_vertices(&header, &verts, 1, 8);
        assert_eq!(out, vec![[6.0, 7.0, 33.0]]);
    }

    #[test]
    fn decodes_format53_packed_indices() {
        let mut src = Vec::new();
        src.extend_from_slice(&1u32.to_le_bytes()); // 1 block
        src.extend_from_slice(&1u32.to_le_bytes()); // 1 triangle word
        src.extend_from_slice(&0u32.to_le_bytes()); // pad
        // Block record 0 (16 bytes): base = 0
        src.extend_from_slice(&[0u8; 16]);
        // Triangle 0: block 0, corners (0, 1, 2)
        let tri: u32 = 0 | (1 << 7) | (2 << 14);
        src.extend_from_slice(&tri.to_le_bytes());
        // 16-bit index table: [10, 20, 30]
        for idx in [10u16, 20, 30] {
            src.extend_from_slice(&idx.to_le_bytes());
        }
        assert_eq!(decode_format53_indices(&src, 1, false), Some(vec![10, 20, 30]));
        assert_eq!(decode_format53_indices(&src, 1, true), Some(vec![30, 20, 10]));
    }
}
