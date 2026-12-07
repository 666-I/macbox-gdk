//! DXIL 6.5+ inline `RayQuery` intrinsic emitter for hardware ray tracing
//! (`AllocateRayQuery`, `TraceRayInline`, `Proceed`, `CommittedStatus`,
//! `CommittedRayT`, `CommittedTriangleBarycentrics`, `CommittedInstanceID`,
//! `CommittedGeometryIndex`, `CommittedPrimitiveIndex`).
//!
//! When converted by Apple's `metal-shaderconverter`, these DXIL intrinsics
//! compile directly onto Apple Silicon's hardware ray-tracing cores
//! (`metal::raytracing::intersection_query`).

#![allow(dead_code)]

use super::Lower;
use crate::emit::bitcode::{Attr, Bin, Term, V, pred};

/// `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`): enables the hardware
/// triangle-only traversal fast path on Apple Silicon RT cores.
pub(crate) const RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES: u32 = 0x200;

/// `COMMITTED_TRIANGLE_HIT` (`1`) returned by `dx.op.rayQuery_CommittedStatus`.
pub(crate) const COMMITTED_TRIANGLE_HIT: u32 = 1;

/// Ray inputs for an inline `TraceRayInline` call.
pub(crate) struct InlineRay {
    pub(crate) tlas: V,
    pub(crate) flags: V,
    pub(crate) mask: V,
    pub(crate) origin: [V; 3],
    pub(crate) tmin: V,
    pub(crate) dir: [V; 3],
    pub(crate) tmax: V,
}

/// Result of an opaque inline hardware ray query.
pub(crate) struct OpaqueHit {
    /// `i1`: true if a triangle hit was committed.
    pub(crate) hit: V,
    /// `f32`: committed ray distance `t` (valid when `hit` is true; `tmax` otherwise).
    pub(crate) t: V,
}

impl Lower<'_> {
    /// Emits an opaque hardware `RayQuery` (`AllocateRayQuery` → `TraceRayInline`
    /// → `while (Proceed)` → `CommittedStatus` / `CommittedRayT`) under `guard`.
    pub(crate) fn emit_opaque_ray_query(&mut self, ray: &InlineRay, const_flags: u32, guard: Option<V>) -> OpaqueHit {
        let i32t = self.s.t.i32;
        let f32t = self.s.t.f32;
        let i1t = self.s.t.i1;
        let voidt = self.s.t.void;

        // AllocateRayQuery(constFlags | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES)
        self.s.flags |= super::flags::RAY_QUERY;
        let cf = self.s.m.i32(const_flags | RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES);
        let q = self.s.op(self.cur, "allocateRayQuery", Attr::NoUnwind, i32t, 178, &[cf]);

        let at = self.begin_guarded(guard);
        let c = self.cur;
        self.s.op(
            c,
            "traceRayInline",
            Attr::NoUnwind,
            voidt,
            179,
            &[
                q,
                ray.tlas,
                ray.flags,
                ray.mask,
                ray.origin[0],
                ray.origin[1],
                ray.origin[2],
                ray.tmin,
                ray.dir[0],
                ray.dir[1],
                ray.dir[2],
                ray.tmax,
            ],
        );

        let loop_head = self.s.m.new_block();
        let loop_exit = self.s.m.new_block();
        self.s.m.terminate(c, Term::Br(loop_head));
        let proceed = self.s.op(loop_head, "rayQuery_Proceed", Attr::NoUnwind, i1t, 180, &[q]);
        self.s.m.terminate(loop_head, Term::CondBr(proceed, loop_head, loop_exit));
        self.cur = loop_exit;

        let status = self.s.op(loop_exit, "rayQuery_CommittedStatus", Attr::ReadOnly, i32t, 183, &[q]);
        let one = self.s.m.i32(COMMITTED_TRIANGLE_HIT);
        let hit_in = self.s.m.cmp(loop_exit, pred::EQ, status, one);
        let t_in = self.s.op(loop_exit, "rayQuery_CommittedRayT", Attr::ReadOnly, f32t, 189, &[q]);

        let zero_b = self.s.m.bool(false);
        let res = self.end_guarded(at, &[(hit_in, zero_b), (t_in, ray.tmax)]);
        let _ = Bin::Add; // keep import clean if extended
        OpaqueHit {
            hit: res[0],
            t: res[1],
        }
    }
}
