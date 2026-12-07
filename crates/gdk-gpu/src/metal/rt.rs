//! Hardware ray tracing on Apple Silicon Metal (`MTLAccelerationStructure` +
//! `IRRaytracingAccelerationStructureGPUHeader` for `metal-shaderconverter`
//! DXIL `RayQuery`).

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use super::bridge::{Call, RtBuildArgs, RtGeomDesc, RtPrebuildArgs};
use super::{Handle, Metal};

/// `MTLAccelerationStructureInstanceDescriptor` (64 bytes, Metal default layout).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct MetalInstanceDesc {
    /// 4 columns × 3 rows (column-major 3×4 affine transform).
    pub(crate) transform: [[f32; 3]; 4],
    pub(crate) options: u32,
    pub(crate) mask: u32,
    pub(crate) intersection_function_table_offset: u32,
    pub(crate) acceleration_structure_index: u32,
}

impl MetalInstanceDesc {
    /// Converts a row-major D3D12 3×4 transform (`[[f32; 4]; 3]`) into Metal's
    /// column-major `MTLPackedFloat4x3` layout.
    pub(crate) fn from_d3d12_row_major(
        m: [[f32; 4]; 3],
        mask: u8,
        blas_index: u32,
        opaque: bool,
    ) -> Self {
        Self {
            transform: [
                [m[0][0], m[1][0], m[2][0]],
                [m[0][1], m[1][1], m[2][1]],
                [m[0][2], m[1][2], m[2][2]],
                [m[0][3], m[1][3], m[2][3]],
            ],
            // MTLAccelerationStructureInstanceOptionOpaque = 4
            options: if opaque { 4 } else { 0 },
            mask: u32::from(mask),
            intersection_function_table_offset: 0,
            acceleration_structure_index: blas_index,
        }
    }
}

/// Prebuild size query result from `[MTLDevice accelerationStructureSizesWithDescriptor:]`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RtPrebuild {
    pub(crate) as_size: u64,
    pub(crate) build_scratch: u64,
    pub(crate) update_scratch: u64,
}

/// A built Metal bottom-level acceleration structure (BLAS).
#[derive(Debug)]
pub(crate) struct Blas {
    pub(crate) handle: Handle,
    pub(crate) gpu_resource_id: u64,
    pub(crate) size: u64,
}

/// A built Metal top-level acceleration structure (TLAS) plus its 64-byte
/// `IRRaytracingAccelerationStructureGPUHeader` buffer for DXIL `RayQuery`.
#[derive(Debug)]
pub(crate) struct Tlas {
    pub(crate) handle: Handle,
    pub(crate) header_handle: Handle,
    pub(crate) header_gpu_va: u64,
    pub(crate) gpu_resource_id: u64,
    pub(crate) size: u64,
}

/// Registry mapping title virtual addresses of built TLAS/BLAS structures to
/// their Metal `IRRaytracingAccelerationStructureGPUHeader` GPU VA so
/// `D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE` descriptor slots
/// bind directly to hardware acceleration structures.
static RTAS_HEADERS: OnceLock<Mutex<HashMap<u64, u64>>> = OnceLock::new();

fn rtas_map() -> &'static Mutex<HashMap<u64, u64>> {
    RTAS_HEADERS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn register_tlas_header(title_va: u64, header_gpu_va: u64) {
    if title_va != 0 && header_gpu_va != 0 {
        rtas_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(title_va, header_gpu_va);
    }
}

pub(crate) fn lookup_tlas_header(title_va: u64) -> Option<u64> {
    if title_va == 0 {
        return None;
    }
    rtas_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&title_va)
        .copied()
}

pub(crate) fn unregister_tlas_header(title_va: u64) {
    if title_va != 0 {
        rtas_map()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&title_va);
    }
}

impl Metal {
    /// Returns true if the host Metal device supports hardware ray tracing.
    pub(crate) fn supports_raytracing(&self) -> bool {
        let mut a = RtPrebuildArgs {
            kind: 1,
            count: 1,
            ..Default::default()
        };
        let _ = unsafe { self.bridge.call(Call::RtPrebuild, &mut a) };
        a.supported != 0
    }

    pub(crate) fn rt_prebuild_blas(&self, geoms: &[RtGeomDesc], allow_refit: bool) -> Option<RtPrebuild> {
        let mut a = RtPrebuildArgs {
            kind: 0,
            count: geoms.len() as u64,
            geoms_ptr: geoms.as_ptr() as u64,
            flags: if allow_refit { 2 } else { 0 },
            ..Default::default()
        };
        if unsafe { self.bridge.call(Call::RtPrebuild, &mut a) } != 0 || a.ok == 0 {
            return None;
        }
        Some(RtPrebuild {
            as_size: a.as_size,
            build_scratch: a.build_scratch,
            update_scratch: a.update_scratch,
        })
    }

    pub(crate) fn rt_prebuild_tlas(&self, instance_count: u64, allow_refit: bool) -> Option<RtPrebuild> {
        let mut a = RtPrebuildArgs {
            kind: 1,
            count: instance_count,
            flags: if allow_refit { 2 } else { 0 },
            ..Default::default()
        };
        if unsafe { self.bridge.call(Call::RtPrebuild, &mut a) } != 0 || a.ok == 0 {
            return None;
        }
        Some(RtPrebuild {
            as_size: a.as_size,
            build_scratch: a.build_scratch,
            update_scratch: a.update_scratch,
        })
    }

    pub(crate) fn rt_build_blas(
        &self,
        geoms: &[RtGeomDesc],
        sync: bool,
        allow_refit: bool,
    ) -> Option<Blas> {
        let mut a = RtBuildArgs {
            kind: 0,
            count: geoms.len() as u64,
            geoms_ptr: geoms.as_ptr() as u64,
            flags: u64::from(sync) | (u64::from(allow_refit) << 1),
            ..Default::default()
        };
        if unsafe { self.bridge.call(Call::RtBuild, &mut a) } != 0 || a.ok == 0 || a.handle == 0 {
            return None;
        }
        Some(Blas {
            handle: a.handle,
            gpu_resource_id: a.gpu_resource_id,
            size: a.as_size,
        })
    }

    pub(crate) fn rt_build_tlas(
        &self,
        instance_buf: Handle,
        instance_offset: u64,
        instance_count: u64,
        blas_handles: &[u64],
        sync: bool,
        allow_refit: bool,
    ) -> Option<Tlas> {
        let mut a = RtBuildArgs {
            kind: 1,
            count: instance_count,
            instance_buf,
            instance_offset,
            blas_handles_ptr: blas_handles.as_ptr() as u64,
            blas_count: blas_handles.len() as u64,
            flags: u64::from(sync) | (u64::from(allow_refit) << 1),
            ..Default::default()
        };
        if unsafe { self.bridge.call(Call::RtBuild, &mut a) } != 0
            || a.ok == 0
            || a.handle == 0
            || a.header_handle == 0
            || a.header_gpu_va == 0
        {
            return None;
        }
        Some(Tlas {
            handle: a.handle,
            header_handle: a.header_handle,
            header_gpu_va: a.header_gpu_va,
            gpu_resource_id: a.gpu_resource_id,
            size: a.as_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metal_hardware_blas_tlas_build_and_gpu_header() {
        let m = crate::metal::metal().expect("Metal backend must be initialized");
        assert!(
            m.supports_raytracing(),
            "Apple Silicon GPU must report supportsRaytracing"
        );

        // Single triangle in XY plane at z = 2.0.
        let verts: [[f32; 3]; 3] = [[-1.0, -1.0, 2.0], [3.0, -1.0, 2.0], [-1.0, 3.0, 2.0]];
        let vbuf = m.new_buffer(64).expect("vertex buffer");
        unsafe {
            std::ptr::copy_nonoverlapping(
                verts.as_ptr().cast::<u8>(),
                vbuf.cpu as *mut u8,
                std::mem::size_of_val(&verts),
            );
        }

        let geom = RtGeomDesc {
            vertex_buf: vbuf.handle,
            vertex_offset: 0,
            vertex_stride: 12,
            vertex_count: 3,
            opaque: 1,
            ..Default::default()
        };

        let pb_blas = m
            .rt_prebuild_blas(&[geom], false)
            .expect("rt_prebuild_blas");
        assert!(pb_blas.as_size > 0);
        let blas = m
            .rt_build_blas(&[geom], true, false)
            .expect("rt_build_blas");
        assert!(blas.gpu_resource_id != 0);
        assert!(blas.size > 0);

        let identity = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ];
        let inst = MetalInstanceDesc::from_d3d12_row_major(identity, 0xFF, 0, true);
        let ibuf = m.new_buffer(64).expect("instance buffer");
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw const inst).cast::<u8>(),
                ibuf.cpu as *mut u8,
                std::mem::size_of::<MetalInstanceDesc>(),
            );
        }

        let pb_tlas = m.rt_prebuild_tlas(1, false).expect("rt_prebuild_tlas");
        assert!(pb_tlas.as_size > 0);
        let tlas = m
            .rt_build_tlas(ibuf.handle, 0, 1, &[blas.handle], true, false)
            .expect("rt_build_tlas");
        assert!(tlas.gpu_resource_id != 0);
        assert!(tlas.header_gpu_va != 0);

        register_tlas_header(0x1234_0000, tlas.header_gpu_va);
        assert_eq!(lookup_tlas_header(0x1234_0000), Some(tlas.header_gpu_va));
        unregister_tlas_header(0x1234_0000);
        assert_eq!(lookup_tlas_header(0x1234_0000), None);

        m.release(tlas.header_handle);
        m.release(tlas.handle);
        m.release(blas.handle);
        m.release(ibuf.handle);
        m.release(vbuf.handle);
    }
}
