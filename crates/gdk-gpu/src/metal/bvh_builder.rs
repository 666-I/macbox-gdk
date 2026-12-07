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

/// Original `XboxBvhBuilder.dll` entry points saved when the IAT is bound.
static ORIG_PREBUILD: AtomicUsize = AtomicUsize::new(0);
static ORIG_BUILD: AtomicUsize = AtomicUsize::new(0);
static ORIG_REHYDRATE: AtomicUsize = AtomicUsize::new(0);
static ORIG_COPY: AtomicUsize = AtomicUsize::new(0);

static BLAS_BUILT: AtomicU64 = AtomicU64::new(0);
static TLAS_BUILT: AtomicU64 = AtomicU64::new(0);

static BLAS_MAP: OnceLock<Mutex<HashMap<u64, Blas>>> = OnceLock::new();
static TLAS_MAP: OnceLock<Mutex<HashMap<u64, Tlas>>> = OnceLock::new();

fn blas_map() -> &'static Mutex<HashMap<u64, Blas>> {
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

/// Returns `(blas_built, tlas_built)` counters for telemetry.
pub fn stats() -> (u64, u64) {
    (
        BLAS_BUILT.load(Ordering::Relaxed),
        TLAS_BUILT.load(Ordering::Relaxed),
    )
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
    // Alias/register destination VA if source has a built TLAS header.
    if let Some(hdr) = rt::lookup_tlas_header(source) {
        rt::register_tlas_header(dest, hdr);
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

fn shadow_build_blas(m: &super::Metal, d: &D3d12BuildDesc) {
    if d.inputs.data == 0 {
        return;
    }
    let n = d.inputs.num_descs as usize;
    let mut geoms = Vec::with_capacity(n);
    for i in 0..n {
        let g = unsafe {
            if d.inputs.descs_layout == 1 {
                let ptr = *(d.inputs.data as *const *const D3d12GeomDesc).add(i);
                if ptr.is_null() {
                    continue;
                }
                *ptr
            } else {
                *(d.inputs.data as *const D3d12GeomDesc).add(i)
            }
        };
        // Standard triangles with R32G32B32_FLOAT (DXGI_FORMAT 6) vertices and
        // optional R16_UINT (57) / R32_UINT (42) indices.
        if g.ty != 0 || g.tris.vertex_format != 6 || g.tris.vertex_buffer_va == 0 {
            return;
        }
        let vbytes = u64::from(g.tris.vertex_count).saturating_mul(g.tris.vertex_stride.max(12)).max(12);
        let Some(vplace) = super::memory::translate(g.tris.vertex_buffer_va, vbytes) else {
            return;
        };
        let (ihandle, ioff, itype) = if g.tris.index_buffer_va != 0 && g.tris.index_count > 0 {
            let (it, esz) = match g.tris.index_format {
                57 => (1u64, 2u64), // R16_UINT
                42 => (2u64, 4u64), // R32_UINT
                _ => return,
            };
            let ibytes = u64::from(g.tris.index_count).saturating_mul(esz).max(esz);
            let Some(iplace) = super::memory::translate(g.tris.index_buffer_va, ibytes) else {
                return;
            };
            (iplace.handle, iplace.offset, it)
        } else {
            (0, 0, 0)
        };
        geoms.push(RtGeomDesc {
            vertex_buf: vplace.handle,
            vertex_offset: vplace.offset,
            vertex_stride: g.tris.vertex_stride.max(12),
            vertex_count: u64::from(g.tris.vertex_count),
            index_buf: ihandle,
            index_offset: ioff,
            index_count: u64::from(g.tris.index_count),
            index_type: itype,
            transform_buf: 0,
            transform_offset: 0,
            opaque: u64::from((g.flags & 1) != 0),
        });
    }
    if geoms.is_empty() {
        return;
    }
    let allow_refit = (d.inputs.flags & 1) != 0;
    if let Some(blas) = m.rt_build_blas(&geoms, false, allow_refit) {
        BLAS_BUILT.fetch_add(1, Ordering::Relaxed);
        if let Some(old) = blas_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(d.dest_va, blas)
        {
            m.release(old.handle);
        }
    }
}

fn shadow_build_tlas(m: &super::Metal, d: &D3d12BuildDesc) {
    if d.inputs.data == 0 {
        return;
    }
    let n = d.inputs.num_descs as usize;
    let src = unsafe { std::slice::from_raw_parts(d.inputs.data as *const D3d12InstanceDesc, n) };
    let mut blas_handles: Vec<u64> = Vec::new();
    let mut blas_index: HashMap<u64, u32> = HashMap::new();
    let mut metal_insts: Vec<MetalInstanceDesc> = Vec::with_capacity(n);
    {
        let map = blas_map().lock().unwrap_or_else(|e| e.into_inner());
        for inst in src {
            let mask = ((inst.id_and_mask >> 24) & 0xFF) as u8;
            if mask == 0 || inst.blas_va == 0 {
                metal_insts.push(MetalInstanceDesc::default());
                continue;
            }
            let Some(blas) = map.get(&inst.blas_va) else {
                metal_insts.push(MetalInstanceDesc::default());
                continue;
            };
            let idx = *blas_index.entry(blas.handle).or_insert_with(|| {
                let id = blas_handles.len() as u32;
                blas_handles.push(blas.handle);
                id
            });
            let opaque = ((inst.contrib_and_flags >> 24) & 4) != 0;
            metal_insts.push(MetalInstanceDesc::from_d3d12_row_major(
                inst.transform,
                mask,
                idx,
                opaque,
            ));
        }
    }
    if blas_handles.is_empty() {
        return;
    }
    let byte_len = (metal_insts.len() * std::mem::size_of::<MetalInstanceDesc>()).max(64);
    let Some(ibuf) = m.new_buffer(byte_len) else {
        return;
    };
    unsafe {
        std::ptr::copy_nonoverlapping(
            metal_insts.as_ptr().cast::<u8>(),
            ibuf.cpu as *mut u8,
            metal_insts.len() * std::mem::size_of::<MetalInstanceDesc>(),
        );
    }
    let allow_refit = (d.inputs.flags & 1) != 0;
    if let Some(tlas) = m.rt_build_tlas(ibuf.handle, 0, metal_insts.len() as u64, &blas_handles, false, allow_refit) {
        TLAS_BUILT.fetch_add(1, Ordering::Relaxed);
        rt::register_tlas_header(d.dest_va, tlas.header_gpu_va);
        if let Some(old) = tlas_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(d.dest_va, tlas)
        {
            m.release(old.header_handle);
            m.release(old.handle);
        }
    }
    m.release(ibuf.handle);
}
