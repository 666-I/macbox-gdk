//! SSA consumer/producer analysis for integer-only `image_load` and `image_store` views.

use super::{Map, Site};
use crate::gfx10::{Fields, Operand};
use crate::ir::{Inst, Program, Reg, Value};

pub(super) struct ValueReaders {
    pub(super) phis: Map<Value, Vec<Value>>,
    pub(super) insts: Map<Value, Vec<Site>>,
    pub(super) defs: Map<Value, Site>,
    pub(super) phi_defs: Map<Value, (usize, usize)>,
}

impl ValueReaders {
    pub(super) fn build(p: &Program) -> Self {
        let mut phis: Map<Value, Vec<Value>> = Map::default();
        let mut insts: Map<Value, Vec<Site>> = Map::default();
        let mut defs: Map<Value, Site> = Map::default();
        let mut phi_defs: Map<Value, (usize, usize)> = Map::default();
        for (b, block) in p.blocks.iter().enumerate() {
            for (pi, phi) in block.phis.iter().enumerate() {
                phi_defs.insert(phi.value, (b, pi));
                for &arg in &phi.args {
                    phis.entry(arg).or_default().push(phi.value);
                }
            }
            for (i, inst) in block.insts.iter().enumerate() {
                for &(_, v) in &inst.reads {
                    insts.entry(v).or_default().push((b, i));
                }
                for &(_, v) in &inst.writes {
                    defs.insert(v, (b, i));
                }
            }
        }
        Self {
            phis,
            insts,
            defs,
            phi_defs,
        }
    }
}

pub(super) fn is_store_neutral_passthrough(u: &Inst) -> bool {
    let name = u.name();
    match &u.fields {
        Fields::Valu(v) => {
            v.abs == 0
                && v.neg == 0
                && v.neg_hi == 0
                && !v.clamp
                && v.omod == 0
                && matches!(
                    name,
                    "v_mov_b32"
                        | "v_cndmask_b32"
                        | "v_readfirstlane_b32"
                        | "v_readlane_b32"
                        | "v_permlane16_b32"
                        | "v_permlanex16_b32"
                )
        }
        Fields::Sop { .. } => matches!(name, "s_mov_b32" | "s_cselect_b32"),
        _ => false,
    }
}

pub(super) fn is_int_only_producer(u: &Inst) -> bool {
    let name = u.name();
    match &u.fields {
        Fields::Valu(v) => {
            if v.abs != 0 || v.neg != 0 || v.neg_hi != 0 || v.clamp || v.omod != 0 {
                return false;
            }
            // Exclude classic float abs/neg bit tricks (`x & 0x7fff_ffff`, `x ^ 0x8000_0000`, `x | 0x8000_0000`).
            if matches!(name, "v_and_b32" | "v_or_b32" | "v_xor_b32")
                && v.src.iter().any(|s| {
                    matches!(s, Operand::Literal(0x7FFF_FFFF | 0x8000_0000))
                })
            {
                return false;
            }
            matches!(
                name,
                "v_and_b32"
                    | "v_or_b32"
                    | "v_xor_b32"
                    | "v_not_b32"
                    | "v_lshlrev_b32"
                    | "v_lshrrev_b32"
                    | "v_ashrrev_i32"
                    | "v_lshl_or_b32"
                    | "v_and_or_b32"
                    | "v_or3_b32"
                    | "v_bfe_u32"
                    | "v_bfe_i32"
                    | "v_bfi_b32"
                    | "v_bfm_b32"
                    | "v_bfrev_b32"
                    | "v_perm_b32"
                    | "v_alignbit_b32"
                    | "v_alignbyte_b32"
                    | "v_pack_b32_f16"
                    | "v_cvt_pkrtz_f16_f32"
                    | "v_cvt_pknorm_u16_f32"
                    | "v_cvt_pknorm_i16_f32"
                    | "v_cvt_pk_u16_u32"
                    | "v_cvt_pk_i16_i32"
                    | "v_add_nc_u32"
                    | "v_sub_nc_u32"
                    | "v_subrev_nc_u32"
                    | "v_add_co_u32"
                    | "v_add_co_ci_u32"
                    | "v_sub_co_u32"
                    | "v_sub_co_ci_u32"
                    | "v_add3_u32"
                    | "v_mul_lo_u32"
                    | "v_mul_hi_u32"
                    | "v_mul_hi_i32"
                    | "v_mul_u32_u24"
                    | "v_mul_i32_i24"
                    | "v_mad_u32_u24"
                    | "v_mad_i32_i24"
                    | "v_min_u32"
                    | "v_max_u32"
                    | "v_min_i32"
                    | "v_max_i32"
                    | "v_cvt_u32_f32"
                    | "v_cvt_i32_f32"
                    | "v_mbcnt_lo_u32_b32"
                    | "v_mbcnt_hi_u32_b32"
                    | "v_bcnt_u32_b32"
                    | "v_ffbh_u32"
                    | "v_ffbl_b32"
            )
        }
        Fields::Sop { .. } => matches!(
            name,
            "s_and_b32"
                | "s_or_b32"
                | "s_xor_b32"
                | "s_lshl_b32"
                | "s_lshr_b32"
                | "s_ashr_i32"
                | "s_add_u32"
                | "s_add_i32"
                | "s_sub_u32"
                | "s_sub_i32"
                | "s_mul_i32"
                | "s_bfe_u32"
                | "s_bfe_i32"
                | "s_bcnt1_i32_b32"
                | "s_bcnt1_i32_b64"
                | "s_ff1_i32_b32"
                | "s_ff1_i32_b64"
                | "s_flbit_i32_b32"
                | "s_lshl1_add_u32"
                | "s_lshl2_add_u32"
                | "s_lshl3_add_u32"
                | "s_lshl4_add_u32"
        ),
        Fields::Image { .. } => name.starts_with("image_atomic_"),
        Fields::Buffer { .. } | Fields::Flat { .. } => {
            name.starts_with("buffer_atomic_") || name.starts_with("global_atomic_")
        }
        _ => false,
    }
}

fn operand_has_reg(op: Operand, r: Reg) -> bool {
    match (op, r) {
        (Operand::Vector { reg, dwords }, Reg::V(v)) => {
            v >= reg && v < reg.saturating_add(dwords)
        }
        (Operand::Scalar { code, dwords }, Reg::S(s)) => {
            s >= code && s < code.saturating_add(dwords)
        }
        _ => false,
    }
}

pub(super) fn is_type_neutral_passthrough(u: &Inst, regs: &[Reg]) -> bool {
    let name = u.name();
    match &u.fields {
        Fields::Valu(v) => {
            if v.abs != 0 || v.neg != 0 || v.neg_hi != 0 || v.clamp || v.omod != 0 {
                return false;
            }
            if name == "v_readlane_b32" {
                return v.src.first().is_some_and(|&s0| {
                    regs.iter().all(|&r| operand_has_reg(s0, r))
                }) && !v.src.get(1).is_some_and(|&s1| {
                    regs.iter().any(|&r| operand_has_reg(s1, r))
                });
            }
            matches!(
                name,
                "v_mov_b32"
                    | "v_cndmask_b32"
                    | "v_readfirstlane_b32"
                    | "v_and_b32"
                    | "v_or_b32"
                    | "v_xor_b32"
                    | "v_not_b32"
                    | "v_or3_b32"
            )
        }
        Fields::Sop { .. } => matches!(
            name,
            "s_mov_b32"
                | "s_cmov_b32"
                | "s_cselect_b32"
                | "s_and_b32"
                | "s_or_b32"
                | "s_xor_b32"
                | "s_not_b32"
        ),
        _ => false,
    }
}

pub(super) fn is_int_only_consumer(u: &Inst, regs: &[Reg]) -> bool {
    let name = u.name();
    match &u.fields {
        Fields::Valu(v) => {
            if v.abs != 0 || v.neg != 0 || v.neg_hi != 0 || v.clamp || v.omod != 0 {
                return false;
            }
            if name == "v_readlane_b32" {
                return v.src.get(1).is_some_and(|&s1| {
                    regs.iter().all(|&r| operand_has_reg(s1, r))
                }) && !v.src.first().is_some_and(|&s0| {
                    regs.iter().any(|&r| operand_has_reg(s0, r))
                });
            }
            const INT_SUFFIXES: &[&str] = &[
                "_u32", "_i32", "_u16", "_i16", "_u24", "_i24", "_u8", "_i8", "_u64", "_i64",
                "_ubyte0", "_ubyte1", "_ubyte2", "_ubyte3",
            ];
            if INT_SUFFIXES.iter().any(|s| name.ends_with(s)) {
                return true;
            }
            matches!(
                name,
                "v_lshlrev_b32"
                    | "v_lshlrev_b16"
                    | "v_lshlrev_b64"
                    | "v_lshrrev_b32"
                    | "v_lshrrev_b16"
                    | "v_lshrrev_b64"
                    | "v_lshl_or_b32"
                    | "v_and_or_b32"
                    | "v_bfi_b32"
                    | "v_bfm_b32"
                    | "v_bfrev_b32"
                    | "v_ffbl_b32"
                    | "v_bcnt_u32_b32"
                    | "v_alignbit_b32"
                    | "v_alignbyte_b32"
                    | "v_perm_b32"
            )
        }
        Fields::Sop { .. } => {
            const SOP_INT_SUFFIXES: &[&str] = &["_u32", "_i32", "_u64", "_i64"];
            if SOP_INT_SUFFIXES.iter().any(|s| name.ends_with(s)) {
                return true;
            }
            matches!(
                name,
                "s_lshl_b32"
                    | "s_lshr_b32"
                    | "s_lshl_b64"
                    | "s_lshr_b64"
                    | "s_bitcmp0_b32"
                    | "s_bitcmp1_b32"
                    | "s_bitset0_b32"
                    | "s_bitset1_b32"
                    | "s_ff0_i32_b32"
                    | "s_ff1_i32_b32"
                    | "s_bcnt0_i32_b32"
                    | "s_bcnt1_i32_b32"
                    | "s_flbit_i32_b32"
            )
        }
        Fields::Image {
            addr,
            data,
            rsrc,
            sampler,
            ..
        } => {
            (matches!(name, "image_load" | "image_load_mip" | "image_store")
                || name.starts_with("image_atomic_"))
                && regs.iter().all(|&r| {
                    addr.iter().any(|&a| operand_has_reg(a, r))
                        && !operand_has_reg(*data, r)
                        && !operand_has_reg(*rsrc, r)
                        && !sampler.is_some_and(|s| operand_has_reg(s, r))
                })
        }
        Fields::Buffer {
            addr,
            soffset,
            data,
            rsrc,
            ..
        } => regs.iter().all(|&r| {
            (operand_has_reg(*addr, r) || operand_has_reg(*soffset, r))
                && !data.is_some_and(|d| operand_has_reg(d, r))
                && !operand_has_reg(*rsrc, r)
        }),
        Fields::Ds { addr, data, .. } => regs.iter().all(|&r| {
            addr.is_some_and(|a| operand_has_reg(a, r))
                && !data.iter().any(|&d| operand_has_reg(d, r))
        }),
        Fields::Smem {
            soffset,
            base,
            data,
            ..
        } => regs.iter().all(|&r| {
            operand_has_reg(*soffset, r)
                && !operand_has_reg(*base, r)
                && !data.is_some_and(|d| operand_has_reg(d, r))
        }),
        Fields::Flat {
            addr,
            saddr,
            data,
            ..
        } => regs.iter().all(|&r| {
            (addr.is_some_and(|a| operand_has_reg(a, r))
                || saddr.is_some_and(|s| operand_has_reg(s, r)))
                && !data.is_some_and(|d| operand_has_reg(d, r))
        }),
        _ => false,
    }
}
