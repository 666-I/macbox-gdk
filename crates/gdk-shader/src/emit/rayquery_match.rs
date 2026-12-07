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

/// Finds structurally valid, side-effect-free BVH traversal loops in `program`
/// (including multi-block natural loops with a unique header and unique exit).
pub(crate) fn find_bvh_walks(program: &Program) -> Vec<BvhWalkSite> {
    let nb = program.blocks.len();
    if nb == 0 {
        return Vec::new();
    }
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); nb];
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
    for (b, block) in program.blocks.iter().enumerate() {
        match block.exit {
            Exit::Jump(t) if t < nb => {
                succs[b].push(t);
                preds[t].push(b);
            }
            Exit::Branch { taken, not_taken, .. } => {
                if taken < nb {
                    succs[b].push(taken);
                    preds[taken].push(b);
                }
                if not_taken < nb && not_taken != taken {
                    succs[b].push(not_taken);
                    preds[not_taken].push(b);
                }
            }
            _ => {}
        }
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
            // Find the enclosing natural loop header `h` (nearest block `h <= b`
            // with a back-edge `u -> h` whose loop body contains `b`).
            let mut found_loop: Option<(usize, usize, Vec<bool>)> = None;
            for h in (0..=b).rev() {
                let back: Vec<usize> = preds[h].iter().copied().filter(|&u| u >= h).collect();
                if back.is_empty() {
                    continue;
                }
                let mut in_loop = vec![false; nb];
                in_loop[h] = true;
                let mut stack = back;
                while let Some(u) = stack.pop() {
                    if !in_loop[u] {
                        in_loop[u] = true;
                        for &p in &preds[u] {
                            if !in_loop[p] {
                                stack.push(p);
                            }
                        }
                    }
                }
                if !in_loop[b] {
                    continue;
                }
                // Single-exit check: all edges leaving `in_loop` target one exit block.
                let mut exit: Option<usize> = None;
                let mut single_exit = true;
                for u in 0..nb {
                    if !in_loop[u] {
                        continue;
                    }
                    for &s in &succs[u] {
                        if !in_loop[s] {
                            match exit {
                                None => exit = Some(s),
                                Some(prev) if prev == s => {}
                                Some(_) => {
                                    single_exit = false;
                                    break;
                                }
                            }
                        }
                    }
                    if !single_exit {
                        break;
                    }
                }
                if let Some(ex) = exit.filter(|_| single_exit) {
                    found_loop = Some((h, ex, in_loop));
                    break;
                }
            }
            let Some((entry, exit, in_loop)) = found_loop else {
                continue;
            };
            // Reject loops with global/UAV stores or barriers anywhere in the loop body.
            let pure_walk = (0..nb).filter(|&u| in_loop[u]).all(|u| {
                program.blocks[u].insts.iter().all(|ins| {
                    let n = ins.name();
                    !n.starts_with("buffer_store")
                        && !n.starts_with("global_store")
                        && !n.starts_with("image_store")
                        && !n.starts_with("buffer_atomic")
                        && !n.starts_with("global_atomic")
                        && n != "s_barrier"
                })
            });
            if !pure_walk {
                continue;
            }
            sites.push(BvhWalkSite {
                entry,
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
