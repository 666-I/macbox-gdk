//! Host ray queries in place of inlined RDNA2 BVH traversal walks using
//! `sites/table.rs` (gated behind `MACBOX_METAL_HW_RT_SHADERS=1`).

#![allow(dead_code)]

use std::sync::OnceLock;

use crate::gfx10::{Encoding, Fields, Instruction};
use crate::ir::{EXEC, Exit, Inst, Program, Reg};
use crate::ShaderError;

/// Whether `RayQuery` site substitution is enabled (`MACBOX_METAL_HW_RT_SHADERS=1`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("MACBOX_METAL_HW_RT_SHADERS")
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
    Query,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Synthetic {
    pub(crate) kind: Kind,
    pub(crate) site: u32,
}

impl Synthetic {
    pub(crate) fn of(inst: &Instruction) -> Option<Self> {
        if inst.encoding == Encoding::Sopp
            && inst.words.len() == 2
            && (inst.words[0] & 0xFFFF_0000) == SYNTH_MAGIC
        {
            let kind = match inst.words[0] & 0xFFFF {
                0 => Kind::Query,
                _ => return None,
            };
            Some(Self {
                kind,
                site: inst.words[1],
            })
        } else {
            None
        }
    }

    pub(crate) fn operand_reads(self, lanes: u8) -> Vec<Reg> {
        let mut regs: Vec<Reg> = (0..lanes).map(|k| Reg::S(EXEC + k)).collect();
        if let Some(s) = site(self.site) {
            for &r in &s.ray {
                if !regs.contains(&Reg::V(r)) {
                    regs.push(Reg::V(r));
                }
            }
            if let Tmin::Reg { reg, .. } = s.tmin
                && !regs.contains(&Reg::V(reg))
            {
                regs.push(Reg::V(reg));
            }
            for &(r, m) in s.outputs {
                if m.reads_entry() && !regs.contains(&Reg::V(r)) {
                    regs.push(Reg::V(r));
                }
            }
        }
        regs
    }

    fn make_inst(self, offset: usize, wave64: bool) -> Inst {
        let lanes = 1 + u8::from(wave64);
        let mut reads = self.operand_reads(lanes);
        let mut writes = Vec::new();
        if let Some(s) = site(self.site) {
            for &(r, _) in s.outputs {
                let vr = Reg::V(r);
                if !writes.contains(&vr) {
                    writes.push(vr);
                }
                if !reads.contains(&vr) {
                    reads.push(vr);
                }
            }
        }
        Inst {
            machine: Instruction::synthetic(
                offset,
                Encoding::Sopp,
                0,
                vec![SYNTH_MAGIC, self.site],
            ),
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

/// Substitutes listed opaque ray-query sites (`body.is_none() && loads.is_empty()`)
/// in `p` when `MACBOX_METAL_HW_RT_SHADERS=1`.
pub fn substituted(container_raw: &[u8], p: &Program) -> Option<Program> {
    if !enabled() {
        return None;
    }
    let hash = hash_container(container_raw);
    let entry = TABLE.iter().find(|e| e.hash == hash)?;
    let base_ord = first_ordinal(hash);

    // Match opaque sites (body: None, loads: empty) whose entry/exit blocks exist in `p`.
    let mut matched: Vec<(u32, &Site, usize, usize)> = Vec::new();
    for (idx, s) in entry.sites.iter().enumerate() {
        if s.body.is_some() || !s.loads.is_empty() {
            continue;
        }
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
        if has_bvh && has_view {
            matched.push((base_ord + idx as u32, s, eb, xb));
        }
    }
    if matched.is_empty() {
        return None;
    }

    let rebuilt = crate::ir::rebuilt(p, |blocks| {
        for &(ord, s, eb, xb) in &matched {
            // Replace root-pointer header loads with constant 1 (`s_mov_b32 dst, 1`).
            for &root_off in s.roots {
                for block in blocks.iter_mut() {
                    for inst in &mut block.insts {
                        if inst.machine.offset == root_off
                            && let Some(&(Reg::S(dst), _)) = inst.writes.first()
                        {
                            // `s_mov_b32 s<dst>, 1` (SOP1 opcode 3, src0 = 0x81 = inline int 1)
                            let word = 0xBE80_0381 | (u32::from(dst) << 16);
                            if let Ok(decoded) = crate::gfx10::decode(&word.to_le_bytes())
                                && let Some(mut m) = decoded.into_iter().next()
                            {
                                m.offset = root_off;
                                if let Ok(Some(new_inst)) =
                                    crate::ir::inst_of(m, p.wave64, 256)
                                {
                                    *inst = new_inst;
                                }
                            }
                        }
                    }
                }
            }
            // Replace entry block `eb` with the single synthetic hardware RayQuery jumping to `xb`.
            let synth = Synthetic {
                kind: Kind::Query,
                site: ord,
            };
            blocks[eb].insts = vec![synth.make_inst(s.entry, p.wave64)];
            blocks[eb].exit = Exit::Jump(xb);
        }
        // Clear any blocks made unreachable by replacing the BVH walk loops so
        // `resource::track` does not see dead `image_bvh*_intersect_ray` ops.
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

/// Ensures `ShaderError` import stays referenced.
fn _check(_: ShaderError) {}
