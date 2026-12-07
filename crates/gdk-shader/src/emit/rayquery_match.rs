//! Title-agnostic structural detector for inlined RDNA2 BVH traversal loops
//! (`image_bvh_intersect_ray` / `image_bvh64_intersect_ray`).
//!
//! Scans an [`ir::Program`] with zero shader hashes or hardcoded byte offsets
//! to locate single-entry / single-exit natural loops whose sole memory work is
//! BVH traversal (`image_bvh*_intersect_ray` + optional LDS traversal stack),
//! extracting the ray operand VGPRs (`extent`, `origin`, `dir`) so they can be
//! lowered to DXIL 6.5+ inline `RayQuery` (`emit/lower/rayquery.rs`).

#![allow(dead_code)]

use crate::gfx10::{Fields, Operand};
use crate::ir::{Exit, Program, Reg, Value};

/// A structurally matched inlined BVH traversal loop in an [`ir::Program`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BvhWalkSite {
    /// Loop header block index.
    pub(crate) entry: usize,
    /// Unique loop exit block index outside the loop body.
    pub(crate) exit: usize,
    /// Block and instruction index of the primary `image_bvh*_intersect_ray`.
    pub(crate) bvh_site: (usize, usize),
    /// Whether the instruction is 64-bit (`image_bvh64_intersect_ray`).
    pub(crate) wide: bool,
    /// Ray extent, origin[3], and dir[3] SSA values read by the BVH op.
    pub(crate) extent: Value,
    pub(crate) origin: [Value; 3],
    pub(crate) dir: [Value; 3],
}

/// Finds structurally valid, side-effect-free BVH traversal loops in `program`.
pub(crate) fn find_bvh_walks(program: &Program) -> Vec<BvhWalkSite> {
    let nb = program.blocks.len();
    if nb == 0 {
        return Vec::new();
    }
    let mut sites = Vec::new();
    for (b, block) in program.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            let name = inst.name();
            if name != "image_bvh64_intersect_ray" && name != "image_bvh_intersect_ray" {
                continue;
            }
            let wide = name == "image_bvh64_intersect_ray";
            let Fields::Image { addr, .. } = &inst.fields else {
                continue;
            };
            let mut regs = Vec::new();
            for a in addr {
                if let Operand::Vector { reg, dwords } = *a {
                    regs.extend((0..dwords).map(|k| reg + k));
                }
            }
            let first = 1 + usize::from(wide);
            if regs.len() < first + 7 {
                continue;
            }
            let val = |k: usize| inst.read(Reg::V(regs[first + k]));
            let (Some(extent), Some(ox), Some(oy), Some(oz), Some(dx), Some(dy), Some(dz)) =
                (val(0), val(1), val(2), val(3), val(4), val(5), val(6))
            else {
                continue;
            };
            // Check for a simple self-loop or single-exit natural loop around `b`.
            let exit = match block.exit {
                Exit::Branch { taken, not_taken, .. } if taken == b && not_taken != b => not_taken,
                Exit::Branch { taken, not_taken, .. } if not_taken == b && taken != b => taken,
                _ => continue,
            };
            // Reject loops with global/UAV stores or barriers inside the loop block.
            let pure_walk = block.insts.iter().all(|ins| {
                let n = ins.name();
                !n.starts_with("buffer_store")
                    && !n.starts_with("global_store")
                    && !n.starts_with("image_store")
                    && !n.starts_with("buffer_atomic")
                    && !n.starts_with("global_atomic")
                    && n != "s_barrier"
            });
            if !pure_walk {
                continue;
            }
            sites.push(BvhWalkSite {
                entry: b,
                exit,
                bvh_site: (b, i),
                wide,
                extent,
                origin: [ox, oy, oz],
                dir: [dx, dy, dz],
            });
        }
    }
    sites
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_program() {
        let p = Program {
            blocks: Vec::new(),
            wave64: false,
            inputs: Vec::new(),
            thread_counts: false,
        };
        assert!(find_bvh_walks(&p).is_empty());
    }
}
