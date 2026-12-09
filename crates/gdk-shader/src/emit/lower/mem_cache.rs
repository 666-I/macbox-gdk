//! Dominating per-page cache for title-memory page-table lookups (`Lower::memory`).
//!
//! Many GPU shaders (especially SW BVH4 ray-tracing and instance-node traversal)
//! issue consecutive reads to adjacent fields of the same aligned struct or node
//! (`base | 48`, `base | 52`, `base | 56`, or `aligned_base + 64, +76, ..., +108`).
//! Without caching, each access repeats the full two-level page-table walk,
//! `createHandleFromHeap`, and miss-marking branch + `atomicBinOp`.
//!
//! Entries are only recorded when `guard_depth == 0` (on the unconditional spine
//! of an IR block) and reused only in blocks dominated by the recording IR block,
//! preserving exact SSA dominance, exact read-miss marking, and exact write marking.

use super::*;
use crate::emit::bitcode::PageKey;

/// One cached title-memory page lookup recorded on the unconditional spine of
/// `ir_block` (`guard_depth == 0`).
struct CachedPage {
    ir_block: usize,
    view: V,
    start: V,
    entry: V,
    block: V,
    l1: V,
    miss: V,
    /// Handles created at `guard_depth == 0`: `[srv, uav, uav_coherent]`, each
    /// paired with the IR block that created it so dominance is checked per kind.
    handles: [Option<(usize, V)>; 3],
    /// Lanes for which a miss mark was already emitted in `ir_block` at
    /// `guard_depth == 0`: `None` = none yet, `Some(None)` = all active lanes,
    /// `Some(Some(g))` = lanes where `g` held.
    miss_marked: Option<Option<V>>,
}

#[derive(Default)]
pub(super) struct MemCache {
    /// Immediate dominator per IR block (`usize::MAX` if unreachable).
    ir_idom: Vec<usize>,
    /// Nesting depth of `begin_guarded` branches around `self.cur`.
    pub(super) guard_depth: u32,
    entries: Map<PageKey, Vec<CachedPage>>,
}

impl MemCache {
    /// Computes the immediate-dominator tree of reachable IR blocks in `order`
    /// (Cooper-Harvey-Kennedy).
    pub(super) fn init_dominators(&mut self, blocks: &[Block], rpo: &[usize], order: &[usize]) {
        let n = blocks.len();
        self.ir_idom = vec![usize::MAX; n];
        if order.is_empty() {
            return;
        }
        let entry = order[0];
        self.ir_idom[entry] = entry;
        let mut changed = true;
        while changed {
            changed = false;
            for &b in &order[1..] {
                let mut new = usize::MAX;
                for &p in &blocks[b].preds {
                    if self.ir_idom[p] == usize::MAX {
                        continue;
                    }
                    if new == usize::MAX {
                        new = p;
                        continue;
                    }
                    let (mut x, mut y) = (p, new);
                    while x != y {
                        while rpo[x] > rpo[y] {
                            x = self.ir_idom[x];
                        }
                        while rpo[y] > rpo[x] {
                            y = self.ir_idom[y];
                        }
                    }
                    new = x;
                }
                if self.ir_idom[b] != new {
                    self.ir_idom[b] = new;
                    changed = true;
                }
            }
        }
    }

    /// Whether IR block `a` dominates IR block `b`.
    fn dominates(&self, a: usize, mut b: usize) -> bool {
        if a == b {
            return true;
        }
        let n = self.ir_idom.len();
        if a >= n || b >= n || self.ir_idom[b] == usize::MAX {
            return false;
        }
        loop {
            let parent = self.ir_idom[b];
            if parent == a {
                return true;
            }
            if parent == b || parent == usize::MAX {
                return false;
            }
            b = parent;
        }
    }
}

fn handle_slot(write: bool, coherent: bool) -> usize {
    if coherent {
        2
    } else if write {
        1
    } else {
        0
    }
}

impl Lower<'_> {
    /// Builds a resource-heap handle for page-table view index `view` with the
    /// SRV/UAV/coherent properties requested.
    pub(super) fn memory_view_handle(&mut self, view: V, write: bool, coherent: bool) -> V {
        let c = self.cur;
        let (view, props) = if write || coherent {
            let one = self.s.m.i32(1);
            let coh = if coherent { 0x4000 } else { 0 };
            (self.s.m.bin(c, Bin::Add, view, one), (11 | 0x1000 | coh, 0))
        } else {
            (view, (11, 0))
        };
        let handle = self.s.heap_handle(c, view, false, true, props);
        // Pages written here are marked in the page table's bitmap.
        self.s.view_index.remove(&handle);
        handle
    }

    /// Looks up `(hi:lo)` in the dominating page-table cache, returning the
    /// resolved [`MemoryEntry`] and whether a dominating read/write already
    /// marked misses for a superset of `active` lanes. On a miss, performs the
    /// page-table walk and records it when on an unconditional IR-block spine.
    pub(super) fn memory_lookup_cached(
        &mut self,
        lo: V,
        hi: V,
        bytes: u32,
        write: bool,
        coherent: bool,
        active: Option<V>,
    ) -> (MemoryEntry, bool) {
        let needs_fresh_handle =
            !write && bytes > 4 && self.x.mac.cross_page_reads && !self.pages.one_page;
        let slot = handle_slot(write, coherent);
        let cur_ir = self.cur_ir;
        let on_spine = self.mem_cache.guard_depth == 0 && !self.paired;

        if !self.paired {
            let key = self.s.m.memory_page_key(lo, hi);
            let hit_idx = self.mem_cache.entries.get(&key).and_then(|list| {
                list.iter()
                    .position(|e| self.mem_cache.dominates(e.ir_block, cur_ir))
            });
            if let Some(idx) = hit_idx {
                let (view, start, entry, block, l1, miss, cached_handle, miss_already_marked) = {
                    let e = &self.mem_cache.entries[&key][idx];
                    let h = if needs_fresh_handle {
                        None
                    } else {
                        e.handles[slot]
                            .filter(|&(hb, _)| self.mem_cache.dominates(hb, cur_ir))
                            .map(|(_, h)| h)
                    };
                    let marked = match e.miss_marked {
                        Some(None) => true,
                        Some(Some(g)) => active == Some(g),
                        None => false,
                    };
                    (e.view, e.start, e.entry, e.block, e.l1, e.miss, h, marked)
                };
                let handle = match cached_handle {
                    Some(h) => h,
                    None => {
                        let h = self.memory_view_handle(view, write, coherent);
                        if on_spine && !needs_fresh_handle {
                            let list = self.mem_cache.entries.get_mut(&key).unwrap();
                            if list[idx].handles[slot].is_none() {
                                list[idx].handles[slot] = Some((cur_ir, h));
                            }
                        }
                        h
                    }
                };
                let offset = self.s.m.bin(self.cur, Bin::Sub, lo, start);
                return (
                    MemoryEntry {
                        handle,
                        offset,
                        entry,
                        block,
                        l1,
                        miss,
                    },
                    miss_already_marked,
                );
            }

            let (me, view, start) = self.memory_entry_raw(lo, hi, write, coherent);
            if on_spine {
                let mut handles = [None; 3];
                if !needs_fresh_handle {
                    handles[slot] = Some((cur_ir, me.handle));
                }
                self.mem_cache
                    .entries
                    .entry(key)
                    .or_default()
                    .push(CachedPage {
                        ir_block: cur_ir,
                        view,
                        start,
                        entry: me.entry,
                        block: me.block,
                        l1: me.l1,
                        miss: me.miss,
                        handles,
                        miss_marked: Some(active),
                    });
            }
            return (me, false);
        }

        let (me, _, _) = self.memory_entry_raw(lo, hi, write, coherent);
        (me, false)
    }

    /// `(hi:lo) + x` with `x` zero-extended, or sign-extended when
    /// `negative` says its top bit means it. Splits aligned constant offsets
    /// `k = k_hi + k_lo` so sibling offsets on the same aligned base share
    /// one carry and one [`PageKey`].
    pub(super) fn add64(&mut self, lo: V, hi: V, x: V, negative: bool) -> (V, V) {
        if !negative && let Some(k) = self.s.m.int_value(x).map(|v| v as u32) {
            if k == 0 {
                return (lo, hi);
            }
            let tz = self.s.m.known_low_zeros(lo).min(16);
            let align_mask = (1u32 << tz) - 1;
            let k_hi = k & !align_mask;
            let k_lo = k & align_mask;
            if k_hi == 0 {
                let kv = self.s.m.i32(k_lo);
                return (self.s.m.bin(self.cur, Bin::Or, lo, kv), hi);
            }
            if k_lo != 0 {
                let kv_hi = self.s.m.i32(k_hi);
                let (mid_lo, mid_hi) = self.raw_add64(lo, hi, kv_hi, false);
                let kv_lo = self.s.m.i32(k_lo);
                return (self.s.m.bin(self.cur, Bin::Or, mid_lo, kv_lo), mid_hi);
            }
        }
        self.raw_add64(lo, hi, x, negative)
    }

    fn raw_add64(&mut self, lo: V, hi: V, x: V, negative: bool) -> (V, V) {
        let c = self.cur;
        let sum = self.s.m.bin(c, Bin::Add, lo, x);
        let carry = self.s.m.cmp(c, pred::IULT, sum, lo);
        let carry = self.s.m.cast(c, Cast::ZExt, carry, self.s.t.i32);
        let hi = self.s.m.bin(c, Bin::Add, hi, carry);
        let hi = if negative {
            let all = self.s.m.i32(u32::MAX);
            self.s.m.bin(c, Bin::Add, hi, all)
        } else {
            hi
        };
        (sum, hi)
    }

    /// Title memory at a raw GPU address (: the unified-memory
    /// item). Every access to an address the program computes goes through
    /// here: scalar and global loads, stores and atomics, the BVH node
    /// fetch, and in a program that uses title memory its root SRVs and UAVs
    /// ([`Self::raw_view`]). `(hi:lo)` is the 64-bit address of the access's
    /// first byte (`hi` holds bits 32-47), `bytes` its size, `write` whether
    /// it stores or does atomics, `active` the lanes that access (`None`:
    /// all; the others look up but mark nothing). Returns a raw buffer handle
    /// (read-write with `write`) and the address's byte offset in it; the
    /// access's dwords follow at `+ 4k`. Memory no host copy holds is the
    /// null view: reads give 0, writes are dropped. Contract (`emit` "Title
    /// memory"): a page table in the root SRV `t0` of
    /// [`super::shader::MEMORY_SPACE`]; the root UAV `u0` there takes a bit
    /// per page written and per page or 256 MiB region missed. May end in a
    /// new block: callers take [`Lower::cur`] afresh.
    // shortcut: one lookup per access, so its bytes are taken to lie in one
    // host copy of title memory (any access within a 64 KiB page does);
    // with `Mac::cross_page_reads` a read's next page is looked up (`pages`).
    pub(crate) fn memory(
        &mut self,
        lo: V,
        hi: V,
        bytes: u32,
        write: bool,
        coherent: bool,
        active: Option<V>,
    ) -> (V, V) {
        let (e, miss_already_marked) =
            self.memory_lookup_cached(lo, hi, bytes, write, coherent, active);
        if write || !miss_already_marked {
            let c = self.cur;
            // Writes always mark (written or missed pages), reads only misses.
            let marks = match (write, active) {
                (true, Some(a)) => Some(a),
                (true, None) => None,
                (false, Some(a)) => Some(self.s.m.bin(c, Bin::And, e.miss, a)),
                (false, None) => Some(e.miss),
            };
            // A miss marks its page's entry, or with no block its region's
            // level-1 index (bits 0-4095, block 0's entries, which no copy has).
            let missed = self.memory_mark_index(e.entry, e.block, e.l1);
            let first = self.s.m.select(c, e.miss, missed, e.entry);
            let bitmap = self.s.memory_dirty_handle();
            if write {
                self.mark_memory_bit_if_clear(bitmap, first, marks);
            } else {
                let at = self.begin_guarded(marks);
                self.mark_memory_bit(bitmap, first);
                self.end_guarded(at, &[]);
            }
        }
        if write && bytes > 1 {
            // A multi-byte write crossing a 64 KiB boundary can enter another
            // 256 MiB region or cross 4 GiB, so look up its last byte in the
            // page table rather than offsetting `e.entry`.
            let c = self.cur;
            let k = |l: &mut Self, x: u32| l.s.m.i32(x);
            let (last, k16, mask) = (k(self, bytes - 1), k(self, 16), k(self, 0xFFFF));
            let (end_lo, end_hi) = self.add64(lo, hi, last, false);
            let end_hi = self.s.m.bin(c, Bin::And, end_hi, mask);
            let a = self.s.m.bin(c, Bin::LShr, lo, k16);
            let b = self.s.m.bin(c, Bin::LShr, end_lo, k16);
            let crossed = self.s.m.cmp(c, pred::NE, a, b);
            let t = self.s.m.bool(true);
            let not_miss = self.s.m.bin(c, Bin::Xor, e.miss, t);
            let mut cross = self.s.m.bin(c, Bin::And, not_miss, crossed);
            if let Some(a) = active {
                cross = self.s.m.bin(c, Bin::And, cross, a);
            }
            let bitmap = self.s.memory_dirty_handle();
            let at = self.begin_guarded(Some(cross));
            let (entry2, block2, l1_2) = self.memory_page(end_lo, end_hi);
            let second = self.memory_mark_index(entry2, block2, l1_2);
            self.mark_memory_bit(bitmap, second);
            self.end_guarded(at, &[]);
        }
        if !write && bytes > 4 && self.x.mac.cross_page_reads && !self.pages.one_page {
            self.page_tail(lo, hi, bytes, e.handle, e.offset, active);
        }
        (e.handle, e.offset)
    }

    /// Bitmap bit for a page-table lookup: `l1` in block 0 when the 256 MiB
    /// region has no block, otherwise `entry`.
    pub(super) fn memory_mark_index(&mut self, entry: V, block: V, l1: V) -> V {
        let c = self.cur;
        let zero = self.s.m.i32(0);
        let empty = self.s.m.cmp(c, pred::EQ, block, zero);
        self.s.m.select(c, empty, l1, entry)
    }

    /// Sets bit `n` in the title-memory dirty bitmap `bitmap`.
    pub(super) fn mark_memory_bit(&mut self, bitmap: V, n: V) {
        let c = self.cur;
        let k2 = self.s.m.i32(2);
        let iu = self.s.m.undef(self.s.t.i32);
        let (word, bit) = self.memory_bit(n);
        // Operation 2 is OR.
        self.atomic_bin_op(c, &[bitmap, k2, word, iu, iu, bit]);
    }

    /// Sets bit `n` in `bitmap` in the lanes `guard` lets through (`None`:
    /// all), with an atomic only where a load finds it clear: most stores
    /// find their page marked. A lane that reads a stale 0 only ORs again.
    fn mark_memory_bit_if_clear(&mut self, bitmap: V, n: V, guard: Option<V>) {
        let c = self.cur;
        let (k2, zero) = (self.s.m.i32(2), self.s.m.i32(0));
        let (word, bit) = self.memory_bit(n);
        // Read in every lane: out of the bitmap reads 0, an index the
        // atomic then drops.
        let old = self.raw_dword(bitmap, word);
        let set = self.s.m.bin(c, Bin::And, old, bit);
        let mut clear = self.s.m.cmp(c, pred::EQ, set, zero);
        if let Some(g) = guard {
            clear = self.s.m.bin(c, Bin::And, clear, g);
        }
        let at = self.begin_guarded(Some(clear));
        let iu = self.s.m.undef(self.s.t.i32);
        self.atomic_bin_op(self.cur, &[bitmap, k2, word, iu, iu, bit]);
        self.end_guarded(at, &[]);
    }

    /// The byte offset of the bitmap dword holding bit `n`, and the bit's
    /// mask in it.
    fn memory_bit(&mut self, n: V) -> (V, V) {
        let c = self.cur;
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let (k5, k31, k2, one) = (k(self, 5), k(self, 31), k(self, 2), k(self, 1));
        let word = self.s.m.bin(c, Bin::LShr, n, k5);
        let word = self.s.m.bin(c, Bin::Shl, word, k2);
        let bit = self.s.m.bin(c, Bin::And, n, k31);
        (word, self.s.m.bin(c, Bin::Shl, one, bit))
    }

    /// The level-2 page-table index, block, and level-1 index of title
    /// address `(hi:lo)` (`block == 0` when the 256 MiB region has no block).
    pub(super) fn memory_page(&mut self, lo: V, hi: V) -> (V, V, V) {
        let c = self.cur;
        let map = self.s.memory_handle();
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        // Level 1: (hi:lo) >> 28, 4096 entries for 40-bit addresses.
        let (k4, k28, k256) = (k(self, 4), k(self, 28), k(self, 256));
        let top = self.s.m.bin(c, Bin::Shl, hi, k4);
        let low = self.s.m.bin(c, Bin::LShr, lo, k28);
        let l1 = self.s.m.bin(c, Bin::Or, top, low);
        let inside = self.s.m.cmp(c, pred::IULT, hi, k256);
        let zero = k(self, 0);
        let l1 = self.s.m.select(c, inside, l1, zero);
        let two = k(self, 2);
        let at = self.s.m.bin(c, Bin::Shl, l1, two);
        let block = self.raw_dword(map, at);
        let block = self.s.m.select(c, inside, block, zero);
        // Level 2: block b holds 4096 entries of two dwords after level 1.
        let (k16, k12, mask) = (k(self, 16), k(self, 12), k(self, 0xFFF));
        let page = self.s.m.bin(c, Bin::LShr, lo, k16);
        let page = self.s.m.bin(c, Bin::And, page, mask);
        let entry = self.s.m.bin(c, Bin::Shl, block, k12);
        let entry = self.s.m.bin(c, Bin::Or, entry, page);
        (entry, block, l1)
    }

    /// [`Self::memory`]'s raw page-table lookup, returning the entry along with
    /// `(view, start)` so [`mem_cache`] can reuse them across dominating hits.
    fn memory_entry_raw(
        &mut self,
        lo: V,
        hi: V,
        write: bool,
        coherent: bool,
    ) -> (MemoryEntry, V, V) {
        let (entry, block, l1) = self.memory_page(lo, hi);
        let c = self.cur;
        let map = self.s.memory_handle();
        let k = |l: &mut Self, x: u32| l.s.m.i32(x);
        let (k3, first) = (k(self, 3), k(self, 4096 * 4));
        let at = self.s.m.bin(c, Bin::Shl, entry, k3);
        let at = self.s.m.bin(c, Bin::Add, at, first);
        // The entry's two dwords in one load: view, then start.
        let (u, mask, al) = (self.s.m.undef(self.s.t.i32), self.s.m.i8(3), k(self, 4));
        let r = self.raw_buffer_load(c, &[map, at, u, mask, al]);
        let [view, start] = [0, 1].map(|j| {
            let x = self.s.m.extract(c, r, j);
            self.as_int(x)
        });
        let null = self.memory_null();
        let miss = self.s.m.cmp(c, pred::EQ, view, null);
        let handle = self.memory_view_handle(view, write, coherent);
        (
            MemoryEntry {
                handle,
                offset: self.s.m.bin(c, Bin::Sub, lo, start),
                entry,
                block,
                l1,
                miss,
            },
            view,
            start,
        )
    }

    /// Block 0's first entry in the page table, the null pair's view: no
    /// copy holds a page whose entry names it. The same for every access,
    /// so read once, in the entry block.
    pub(super) fn memory_null(&mut self) -> V {
        if let Some(null) = self.memory_null {
            return null;
        }
        let map = self.s.memory_handle();
        let b = self.s.entry;
        let u = self.s.m.undef(self.s.t.i32);
        let (mask, al, first) = (self.s.m.i8(1), self.s.m.i32(4), self.s.m.i32(4096 * 4));
        let r = self.raw_buffer_load(b, &[map, first, u, mask, al]);
        let x = self.s.m.extract(b, r, 0);
        let null = self.s.m.cast(b, Cast::Bitcast, x, self.s.t.i32);
        self.memory_null = Some(null);
        null
    }
}
