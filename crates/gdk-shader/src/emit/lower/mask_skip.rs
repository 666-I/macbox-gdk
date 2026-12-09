//! Lane-mask joins whose register holds data on one edge (the console
//! compiler reuses the register) and, on the others, masks written in code
//! the lanes of that edge skipped: their bit is 0 there. In a file of its
//! own so that `lower.rs` stays under the asset policy's file size limit.

use super::{Lower, Val};
use crate::ir::Value;
use crate::structure::{Atom, Bool};

impl Lower<'_> {
    /// As [`Self::no_mask_lane_on_edge`], where a mask edge's mask is not
    /// known to leave out the lanes of edge `n`: each mask coming in holds
    /// no bit of the lanes that skipped the code writing it
    /// ([`Self::unset_where_skipped`]).
    pub(super) fn no_mask_lane_skipped(&self, b: usize, args: &[Value], n: usize) -> bool {
        let st = self.x.st;
        let preds = &self.x.p.blocks[b].preds;
        let on_n = self.lane_edge(preds[n], b);
        let mut some = false;
        let mut skipped = None;
        let mut seen = Vec::new();
        for (k, arg) in args.iter().enumerate() {
            let Some(&m) = st.masks.get(arg).filter(|_| k != n) else {
                continue;
            };
            some = true;
            let mut lanes = on_n.clone();
            lanes.push((m, true));
            if !st.bools.meet(&lanes) {
                continue;
            }
            let skipped = skipped.get_or_insert_with(|| self.skipped_by(b, preds[n]));
            if !self.unset_where_skipped(*arg, m, skipped, &mut seen) {
                return false;
            }
        }
        some
    }

    /// The blocks the lanes that go from `q` straight into the join `b`
    /// did not pass since the wave last left `b`'s immediate dominator:
    /// those after it, before `b`, from which `q` cannot be reached
    /// without passing the dominator or `b` again.
    fn skipped_by(&self, b: usize, q: usize) -> Vec<bool> {
        let blocks = &self.x.p.blocks;
        let order = crate::ir::reverse_postorder(blocks);
        let mut index = vec![usize::MAX; blocks.len()];
        for (n, &x) in order.iter().enumerate() {
            index[x] = n;
        }
        let idom = crate::ir::idoms(blocks, &order, &index);
        let mut out = vec![false; blocks.len()];
        let a = idom[b];
        if a == usize::MAX || a == b {
            return out;
        }
        let mut inside = vec![false; blocks.len()];
        let mut stack = blocks[a].exit.successors();
        while let Some(x) = stack.pop() {
            if x == a || x == b || std::mem::replace(&mut inside[x], true) {
                continue;
            }
            stack.extend(blocks[x].exit.successors());
        }
        let mut reach = vec![false; blocks.len()];
        let mut stack = vec![q];
        while let Some(x) = stack.pop() {
            if !inside[x] || std::mem::replace(&mut reach[x], true) {
                continue;
            }
            stack.extend(blocks[x].preds.iter().copied());
        }
        for x in 0..blocks.len() {
            out[x] = inside[x] && !reach[x];
        }
        out
    }

    /// Whether the register holding mask `m` (value `v`) has the bit of
    /// no lane that skipped the blocks `skipped` (see
    /// [`Self::skipped_by`]). A mask written only in lanes whose EXEC bit
    /// is set (`Structured::active`) in a skipped block: those lanes were
    /// off there, their bit is 0. A join (the lane's own bit of its phi)
    /// in a skipped block: so is each mask coming in. An incoming value
    /// that is no mask is the register's data where the wave did not run
    /// the code that writes the mask: as on edge `n` of
    /// [`Self::no_mask_lane_on_edge`], the compiler merges no mask for
    /// those lanes there, so 0 is theirs.
    fn unset_where_skipped(
        &self,
        v: Value,
        m: Bool,
        skipped: &[bool],
        seen: &mut Vec<Value>,
    ) -> bool {
        const MAX_DEPTH: usize = 64;
        let st = self.x.st;
        let blocks = &self.x.p.blocks;
        if let Some((Atom::Phi(id), Bool::FALSE, Bool::TRUE)) = st.bools.node(m) {
            if seen.contains(&id) {
                // Around a loop: the join holds what its other edges bring.
                return true;
            }
            if seen.len() >= MAX_DEPTH {
                return false;
            }
            let Some(&(jb, ji)) = self.phi_at.get(&id) else {
                return false;
            };
            if !skipped[jb] {
                return false;
            }
            seen.push(id);
            return blocks[jb].phis[ji].args.iter().all(|&arg| {
                match st.masks.get(&arg).or_else(|| st.joined.get(&arg)) {
                    Some(&m) => self.unset_where_skipped(arg, m, skipped, seen),
                    None => matches!(self.vals.get(&arg), Some(Val::I32(_) | Val::Missing(_))),
                }
            });
        }
        if !st.active.contains(&v) {
            return false;
        }
        blocks.iter().enumerate().any(|(x, block)| {
            skipped[x]
                && block
                    .insts
                    .iter()
                    .any(|i| i.writes.iter().any(|w| w.1 == v))
        })
    }
}
