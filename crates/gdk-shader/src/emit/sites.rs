//! Host ray queries in place of inlined RDNA2 BVH traversal walks using
//! `sites/table.rs` (gated behind `MACBOX_METAL_HW_RT_SHADERS=1`).

#![allow(dead_code)]

use std::sync::OnceLock;

use crate::gfx10::{Encoding, Fields, Instruction};
use crate::ir::{Block, EXEC, Exit, Inst, Program, Reg};
use crate::ShaderError;

/// Whether `RayQuery` site substitution is enabled (`MACBOX_METAL_HW_RT=1` and
/// `MACBOX_METAL_HW_RT_SHADERS=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let env_on = |k: &str| {
            std::env::var(k)
                .ok()
                .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        };
        env_on("MACBOX_METAL_HW_RT") && env_on("MACBOX_METAL_HW_RT_SHADERS")
    })
}

/// Whether all 25 candidate-body sites are lowered as single-call opaque
/// hardware `RayQuery` (`MACBOX_METAL_HW_RT_ALL=1`).
pub fn all_sites_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("MACBOX_METAL_HW_RT_ALL")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

/// Whether candidate-body (`Proceed()` alpha-test) `RayQuery` substitution is
/// enabled (`MACBOX_METAL_HW_RT_CANDIDATES=1`). Disabled by default on Apple
/// Silicon where `metal-shaderconverter` `Proceed()` loops are slower than
/// software BVH traversal.
pub fn candidates_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("MACBOX_METAL_HW_RT_CANDIDATES")
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

/// D3D12 ray flags.
const FORCE_OPAQUE: u32 = 0x1;
const FORCE_NON_OPAQUE: u32 = 0x2;
const ACCEPT_FIRST_HIT_AND_END_SEARCH: u32 = 0x4;
const CULL_BACK_FACING_TRIANGLES: u32 = 0x10;
const CULL_FRONT_FACING_TRIANGLES: u32 = 0x20;

/// Spare VGPR layout per candidate-body site:
/// - `0`: `PROCEED` flag
/// - `1..=5`: `CANDIDATE_FIELDS` (5 dwords)
/// - `6..=10`: `COMMITTED_FIELDS` (5 dwords)
pub(crate) const PROCEED: u8 = 0;
pub(crate) const CANDIDATE_FIELDS: u8 = 1;
pub(crate) const COMMITTED_FIELDS: u8 = 6;
pub(crate) const FIELD_SLOTS: u8 = 5;
pub(crate) const SPARES: u8 = 11;

/// What a register holds after X (committed hit) or at C (candidate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Meaning {
    Hit,
    Instance,
    Zero,
    CommittedTOrEntry,
    T,
    HitKind,
    BaryI,
    BaryJ,
}

impl Meaning {
    fn reads_entry(self) -> bool {
        matches!(
            self,
            Meaning::CommittedTOrEntry | Meaning::HitKind | Meaning::BaryI | Meaning::BaryJ
        )
    }
}

/// A field loaded from a hit's instance or triangle node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Field {
    InstanceId,
    Contribution,
    Base,
    InstanceIndex,
    Geometry,
    Primitive,
}

impl Field {
    /// Slot index `0..5` in `CANDIDATE_FIELDS` / `COMMITTED_FIELDS`, or `None` for constant 0 (`Base`).
    pub(crate) fn slot(self) -> Option<u8> {
        match self {
            Field::InstanceId => Some(0),
            Field::Contribution => Some(1),
            Field::Base => None,
            Field::InstanceIndex => Some(2),
            Field::Geometry => Some(3),
            Field::Primitive => Some(4),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Tmin {
    Const(f32),
    Reg { reg: u8, test: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Commit {
    Eq(u32),
    Ne(u32),
}

pub(crate) struct Body {
    pub(crate) c: usize,
    pub(crate) j: usize,
    pub(crate) decision: u8,
    pub(crate) commit: Commit,
    pub(crate) candidates: &'static [(u8, Meaning)],
    pub(crate) loads: &'static [(usize, Field)],
}

pub(crate) struct Site {
    pub(crate) entry: usize,
    pub(crate) exit: usize,
    pub(crate) test: usize,
    pub(crate) bottom: Option<usize>,
    pub(crate) ray: [u8; 7],
    pub(crate) view: usize,
    pub(crate) roots: &'static [usize],
    pub(crate) flags: u32,
    pub(crate) mask: u32,
    pub(crate) tmin: Tmin,
    pub(crate) outputs: &'static [(u8, Meaning)],
    pub(crate) loads: &'static [(usize, Field)],
    pub(crate) body: Option<Body>,
    pub(crate) pair: Option<usize>,
}

impl Site {
    pub(crate) fn needs_t(&self) -> bool {
        self.outputs
            .iter()
            .any(|&(_, m)| m == Meaning::CommittedTOrEntry)
    }
}

struct Entry {
    hash: u64,
    sites: &'static [Site],
}

const TABLE: &[Entry] = include!("sites/table.rs");

pub(crate) fn site(ordinal: u32) -> Option<&'static Site> {
    let mut n = ordinal as usize;
    for e in TABLE {
        if n < e.sites.len() {
            return Some(&e.sites[n]);
        }
        n -= e.sites.len();
    }
    None
}

/// Synthetic marker magic stored in `Instruction::words[0]`.
const SYNTH_MAGIC: u32 = 0x5251_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Query = 0,
    Init = 1,
    Trace = 2,
    Proceed = 3,
    Candidate = 4,
    Commit = 5,
    Committed = 6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Synthetic {
    pub(crate) kind: Kind,
    pub(crate) site: u32,
    pub(crate) spare: u8,
}

impl Synthetic {
    pub(crate) fn of(inst: &Instruction) -> Option<Self> {
        if inst.encoding == Encoding::Sopp
            && inst.words.len() == 2
            && (inst.words[0] & 0xFFFF_0000) == SYNTH_MAGIC
        {
            let kind = match inst.words[0] & 0xFF {
                0 => Kind::Query,
                1 => Kind::Init,
                2 => Kind::Trace,
                3 => Kind::Proceed,
                4 => Kind::Candidate,
                5 => Kind::Commit,
                6 => Kind::Committed,
                _ => return None,
            };
            let spare = ((inst.words[0] >> 8) & 0xFF) as u8;
            Some(Self {
                kind,
                site: inst.words[1],
                spare,
            })
        } else {
            None
        }
    }

    pub(crate) fn proceed(self) -> Reg {
        Reg::V(self.spare + PROCEED)
    }

    pub(crate) fn candidate_fields(self) -> [Reg; 5] {
        std::array::from_fn(|k| Reg::V(self.spare + CANDIDATE_FIELDS + k as u8))
    }

    pub(crate) fn committed_fields(self) -> [Reg; 5] {
        std::array::from_fn(|k| Reg::V(self.spare + COMMITTED_FIELDS + k as u8))
    }

    pub(crate) fn operand_reads(self, lanes: u8) -> Vec<Reg> {
        let mut regs: Vec<Reg> = (0..lanes).map(|k| Reg::S(EXEC + k)).collect();
        let Some(s) = site(self.site) else {
            return regs;
        };
        let mut add = |r: Reg| {
            if !regs.contains(&r) {
                regs.push(r);
            }
        };
        match self.kind {
            Kind::Query => {
                for &r in &s.ray {
                    add(Reg::V(r));
                }
                if let Tmin::Reg { reg, .. } = s.tmin {
                    add(Reg::V(reg));
                }
                for &(r, m) in s.outputs {
                    if m.reads_entry() {
                        add(Reg::V(r));
                    }
                }
            }
            Kind::Init | Kind::Proceed | Kind::Candidate => {}
            Kind::Trace => {
                for &r in &s.ray {
                    add(Reg::V(r));
                }
                if let Tmin::Reg { reg, .. } = s.tmin {
                    add(Reg::V(reg));
                }
            }
            Kind::Commit => {
                if let Some(body) = &s.body {
                    add(Reg::V(body.decision));
                }
            }
            Kind::Committed => {
                for &(r, m) in s.outputs {
                    if m.reads_entry() {
                        add(Reg::V(r));
                    }
                }
            }
        }
        regs
    }

    fn make_inst(self, offset: usize, wave64: bool) -> Inst {
        let lanes = 1 + u8::from(wave64);
        let mut reads = self.operand_reads(lanes);
        if matches!(self.kind, Kind::Candidate | Kind::Commit) && !reads.contains(&self.proceed()) {
            reads.push(self.proceed());
        }
        let mut writes = Vec::new();
        let mut add_w = |r: Reg| {
            if !writes.contains(&r) {
                writes.push(r);
            }
            if !reads.contains(&r) {
                reads.push(r);
            }
        };
        match self.kind {
            Kind::Init => {
                for k in 0..SPARES {
                    add_w(Reg::V(self.spare + k));
                }
            }
            Kind::Query => {
                if let Some(s) = site(self.site) {
                    for &(r, _) in s.outputs {
                        add_w(Reg::V(r));
                    }
                    if !s.loads.is_empty() {
                        for r in self.committed_fields() {
                            add_w(r);
                        }
                    }
                }
            }
            Kind::Trace => {
                add_w(self.proceed());
            }
            Kind::Commit => {}
            Kind::Proceed => {
                add_w(self.proceed());
            }
            Kind::Candidate => {
                if let Some(s) = site(self.site)
                    && let Some(body) = &s.body
                {
                    for &(r, _) in body.candidates {
                        add_w(Reg::V(r));
                    }
                }
                for r in self.candidate_fields() {
                    add_w(r);
                }
            }
            Kind::Committed => {
                if let Some(s) = site(self.site) {
                    for &(r, _) in s.outputs {
                        add_w(Reg::V(r));
                    }
                }
                for r in self.committed_fields() {
                    add_w(r);
                }
            }
        }
        let tag = SYNTH_MAGIC | (u32::from(self.spare) << 8) | (self.kind as u32);
        Inst {
            machine: Instruction::synthetic(offset, Encoding::Sopp, 0, vec![tag, self.site]),
            fields: Fields::Sopp { imm: 0 },
            reads: reads.into_iter().map(|r| (r, crate::ir::NONE)).collect(),
            writes: writes.into_iter().map(|r| (r, crate::ir::NONE)).collect(),
        }
    }
}

fn hash_container(raw: &[u8]) -> u64 {
    let h = blake3::hash(raw);
    u64::from_be_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"))
}

fn first_ordinal(hash: u64) -> u32 {
    TABLE
        .iter()
        .take_while(|e| e.hash != hash)
        .map(|e| e.sites.len() as u32)
        .sum()
}

fn highest_vgpr(p: &Program) -> u16 {
    let mut hi = 0u16;
    for b in &p.blocks {
        for inst in &b.insts {
            for &(r, _) in inst.reads.iter().chain(&inst.writes) {
                if let Reg::V(v) = r {
                    hi = hi.max(u16::from(v) + 1);
                }
            }
        }
    }
    hi
}

#[derive(Clone, Copy)]
enum LoadSrc {
    Const(u8),
    Reg(u8),
}

fn replace_load(blocks: &mut [Block], offset: usize, from: LoadSrc, wave64: bool) -> bool {
    let mut found = false;
    let src = match from {
        LoadSrc::Const(k) if k <= 64 => 128 + u32::from(k),
        LoadSrc::Reg(v) => 256 + u32::from(v),
        LoadSrc::Const(_) => return false,
    };
    for block in blocks.iter_mut() {
        for inst in block.insts.iter_mut().filter(|i| i.machine.offset == offset) {
            let word = match (inst.writes.first().map(|w| w.0), from) {
                (Some(Reg::V(dst)), _) => 0x7E00_0000 | (u32::from(dst) << 17) | (1 << 9) | src,
                (Some(Reg::S(dst)), LoadSrc::Const(_)) if dst < 106 => {
                    0xBE80_0000 | (u32::from(dst) << 16) | (3 << 8) | src
                }
                _ => continue,
            };
            let mut bytes = [0u8; 8];
            bytes[..4].copy_from_slice(&word.to_le_bytes());
            bytes[4..].copy_from_slice(&0xBF81_0000u32.to_le_bytes());
            if let Ok(decoded) = crate::gfx10::decode(&bytes)
                && let Some(mut m) = decoded.into_iter().next()
            {
                m.offset = offset;
                if let Ok(Some(new_inst)) = crate::ir::inst_of(m, wave64, 256) {
                    *inst = new_inst;
                    found = true;
                }
            }
        }
    }
    found
}

fn decode_word(word: u32, offset: usize, wave64: bool) -> Result<Inst, &'static str> {
    let mut bytes = [0u8; 8];
    bytes[..4].copy_from_slice(&word.to_le_bytes());
    bytes[4..].copy_from_slice(&0xBF81_0000u32.to_le_bytes());
    let decoded = crate::gfx10::decode(&bytes).map_err(|_| "decode synthetic")?;
    let mut m = decoded.into_iter().next().ok_or("decode empty")?;
    m.offset = offset;
    crate::ir::inst_of(m, wave64, 256)
        .map_err(|_| "inst_of synthetic")?
        .ok_or("dropped synthetic")
}

/// Substitutes listed ray-query sites (both opaque and candidate-body sites)
/// in `p` when `MACBOX_METAL_HW_RT_SHADERS=1`.
pub fn substituted(container_raw: &[u8], p: &Program) -> Option<Program> {
    if !enabled() {
        return None;
    }
    let hash = hash_container(container_raw);
    let entry = TABLE.iter().find(|e| e.hash == hash)?;
    let base_ord = first_ordinal(hash);
    let shared_spare = highest_vgpr(p);

    struct MatchedSite {
        ord: u32,
        site: &'static Site,
        eb: usize,
        xb: usize,
        spare: u8,
        cj: Option<((usize, usize), (usize, usize))>,
    }

    let mut matched: Vec<MatchedSite> = Vec::new();
    for (idx, s) in entry.sites.iter().enumerate() {
        let Some(eb) = p.blocks.iter().position(|b| b.offset == s.entry) else {
            continue;
        };
        let Some(xb) = p.blocks.iter().position(|b| b.offset == s.exit) else {
            continue;
        };
        let has_bvh = p.blocks.iter().any(|b| {
            b.insts.iter().any(|i| {
                i.machine.offset == s.test
                    && matches!(
                        i.name(),
                        "image_bvh64_intersect_ray" | "image_bvh_intersect_ray"
                    )
            })
        });
        let has_view = p
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| i.machine.offset == s.view));
        if !has_bvh || !has_view {
            continue;
        }
        let (spare, cj) = if let Some(body) = &s.body {
            if !all_sites_enabled() && !candidates_enabled() {
                continue;
            }
            if shared_spare + u16::from(SPARES) > 256 {
                continue;
            }
            if !candidates_enabled() {
                // Single-call opaque hardware RayQuery: skips the Proceed()
                // alpha-test callback loop while preserving all committed hit
                // outputs and field loads.
                (shared_spare as u8, None)
            } else {
                let find_inst = |off: usize| -> Option<(usize, usize)> {
                    let bi = p
                        .blocks
                        .iter()
                        .enumerate()
                        .filter(|(_, blk)| blk.offset <= off)
                        .max_by_key(|(_, blk)| blk.offset)
                        .map(|(bi, _)| bi)?;
                    let ii = p.blocks[bi]
                        .insts
                        .iter()
                        .position(|ins| ins.machine.offset >= off)
                        .unwrap_or(p.blocks[bi].insts.len());
                    Some((bi, ii))
                };
                let (Some(c_pos), Some(j_pos)) = (find_inst(body.c), find_inst(body.j)) else {
                    continue;
                };
                (shared_spare as u8, Some((c_pos, j_pos)))
            }
        } else {
            if !s.loads.is_empty() {
                if shared_spare + u16::from(SPARES) > 256 {
                    continue;
                }
                (shared_spare as u8, None)
            } else {
                (0, None)
            }
        };
        matched.push(MatchedSite {
            ord: base_ord + idx as u32,
            site: s,
            eb,
            xb,
            spare,
            cj,
        });
    }
    if matched.is_empty() {
        return None;
    }

    let rebuilt = crate::ir::rebuilt(p, |blocks| {
        for ms in &matched {
            let s = ms.site;
            // Replace root-pointer header loads with constant 1.
            for &root_off in s.roots {
                let _ = replace_load(blocks, root_off, LoadSrc::Const(1), p.wave64);
            }
            if let (Some(body), Some((c_pos, j_pos))) = (&s.body, ms.cj) {
                // Insert Init at start of block 0.
                let init_s = Synthetic {
                    kind: Kind::Init,
                    site: ms.ord,
                    spare: ms.spare,
                };
                let b0_off = blocks[0].offset;
                blocks[0].insts.insert(0, init_s.make_inst(b0_off, p.wave64));

                // Rewrite committed and candidate field loads to read spare VGPRs.
                for &(o, field) in s.loads {
                    let from = field
                        .slot()
                        .map_or(LoadSrc::Const(0), |k| LoadSrc::Reg(ms.spare + COMMITTED_FIELDS + k));
                    let _ = replace_load(blocks, o, from, p.wave64);
                }
                for &(o, field) in body.loads {
                    let from = field
                        .slot()
                        .map_or(LoadSrc::Const(0), |k| LoadSrc::Reg(ms.spare + CANDIDATE_FIELDS + k));
                    let _ = replace_load(blocks, o, from, p.wave64);
                }

                let n = blocks.len();
                let (head, cand, commit, out) = (n, n + 1, n + 2, n + 3);
                let mk_blk = |offset: usize, insts: Vec<Inst>, exit: Exit| Block {
                    offset,
                    preds: Vec::new(),
                    phis: Vec::new(),
                    insts,
                    exit,
                };

                let into = if c_pos.1 == 0 {
                    c_pos.0
                } else {
                    let end = if c_pos.0 == j_pos.0 {
                        j_pos.1
                    } else {
                        blocks[c_pos.0].insts.len()
                    };
                    let tail = blocks[c_pos.0].insts[c_pos.1..end].to_vec();
                    let exit = if c_pos.0 == j_pos.0 {
                        Exit::Jump(commit)
                    } else {
                        blocks[c_pos.0].exit
                    };
                    blocks.push(mk_blk(body.c, tail, exit));
                    n + 4
                };
                if c_pos.1 == 0 || c_pos.0 != j_pos.0 {
                    blocks[j_pos.0].insts.truncate(j_pos.1);
                    blocks[j_pos.0].exit = Exit::Jump(commit);
                }

                let trace_s = Synthetic {
                    kind: Kind::Trace,
                    site: ms.ord,
                    spare: ms.spare,
                };
                blocks[ms.eb].insts = vec![trace_s.make_inst(s.entry, p.wave64)];
                blocks[ms.eb].exit = Exit::Jump(head);

                let proceed_s = Synthetic {
                    kind: Kind::Proceed,
                    site: ms.ord,
                    spare: ms.spare,
                };
                let flag = u32::from(ms.spare + PROCEED);
                // v_cmp_ne_u32_e32 vcc, 0, v<flag>; s_cbranch_vccz -1 (target 0 fits in 4-byte slice)
                let test = decode_word(0x7C00_0000 | (0xC5 << 17) | (flag << 9) | 128, s.entry, p.wave64)?;
                let branch = decode_word(0xBF80_0000 | (6 << 16) | 0xFFFF, s.entry, p.wave64)?;
                let cand_s = Synthetic {
                    kind: Kind::Candidate,
                    site: ms.ord,
                    spare: ms.spare,
                };
                let commit_s = Synthetic {
                    kind: Kind::Commit,
                    site: ms.ord,
                    spare: ms.spare,
                };
                let committed_s = Synthetic {
                    kind: Kind::Committed,
                    site: ms.ord,
                    spare: ms.spare,
                };
                let mut added = vec![
                    mk_blk(
                        s.entry,
                        vec![proceed_s.make_inst(s.entry, p.wave64), test, branch],
                        Exit::Branch {
                            taken: out,
                            not_taken: cand,
                        },
                    ),
                    mk_blk(body.c, vec![cand_s.make_inst(body.c, p.wave64)], Exit::Jump(into)),
                    mk_blk(body.j, vec![commit_s.make_inst(body.j, p.wave64)], Exit::Jump(head)),
                    mk_blk(
                        s.exit,
                        vec![committed_s.make_inst(s.exit, p.wave64)],
                        Exit::Jump(ms.xb),
                    ),
                ];
                let tail: Vec<Block> = blocks.drain(n..).collect();
                blocks.append(&mut added);
                blocks.extend(tail);
            } else {
                // Single-call opaque hardware RayQuery (also handles body: Some
                // sites when MACBOX_METAL_HW_RT_CANDIDATES is not enabled).
                if !s.loads.is_empty() {
                    let init_s = Synthetic {
                        kind: Kind::Init,
                        site: ms.ord,
                        spare: ms.spare,
                    };
                    let b0_off = blocks[0].offset;
                    blocks[0].insts.insert(0, init_s.make_inst(b0_off, p.wave64));
                    for &(o, field) in s.loads {
                        let from = field
                            .slot()
                            .map_or(LoadSrc::Const(0), |k| LoadSrc::Reg(ms.spare + COMMITTED_FIELDS + k));
                        let _ = replace_load(blocks, o, from, p.wave64);
                    }
                }
                let synth = Synthetic {
                    kind: Kind::Query,
                    site: ms.ord,
                    spare: ms.spare,
                };
                blocks[ms.eb].insts = vec![synth.make_inst(s.entry, p.wave64)];
                blocks[ms.eb].exit = Exit::Jump(ms.xb);
            }
        }
        // Clear blocks made unreachable so `resource::track` never sees dead BVH ops.
        let nb = blocks.len();
        let mut seen = vec![false; nb];
        let mut stack = vec![0usize];
        while let Some(u) = stack.pop() {
            if u < nb && !seen[u] {
                seen[u] = true;
                match blocks[u].exit {
                    Exit::Jump(t) => stack.push(t),
                    Exit::Branch { taken, not_taken, .. } => {
                        stack.push(taken);
                        stack.push(not_taken);
                    }
                    Exit::End | Exit::Indirect => {}
                }
            }
        }
        for (u, block) in blocks.iter_mut().enumerate() {
            if !seen[u] {
                block.insts.clear();
                block.exit = Exit::End;
            }
        }
        Ok(())
    });

    rebuilt.ok()
}

fn _check(_: ShaderError) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_synthetic_vcc_branch_words() {
        let test = decode_word(0x7C00_0000 | (0xC5 << 17) | (16 << 9) | 128, 0x100, false)
            .expect("v_cmp_ne_u32_e32 must decode");
        assert_eq!(test.name(), "v_cmp_ne_u32");
        let branch = decode_word(0xBF80_0000 | (6 << 16) | 0xFFFF, 0x100, false)
            .expect("s_cbranch_vccz must decode");
        assert_eq!(branch.name(), "s_cbranch_vccz");
    }
}
