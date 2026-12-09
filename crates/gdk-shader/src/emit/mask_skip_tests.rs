//! A lane mask written inside code the wave skips with `s_cbranch_execz`,
//! in a register that holds data where it is skipped (the console compiler
//! reuses the register), joined after that code and read as a mask
//! (the lighting programs). The mask leaving the skipped code is itself a
//! join, of the data and a compare, so no lane test shows that the lanes
//! that skipped are out of it; they were off wherever it was written, so
//! their bit is 0 (`lower`, `unset_where_skipped`).

use super::halves_local_tests::{
    PROLOGUE, S_ENDPGM, V16_IS_32_TIMES_V0, k, native, sop1, store, v, vop1, vop2, vop3,
};
use super::mask_join_tests::{branch, listing, lowered, sop2};

const S_MOV_B32: u8 = 0x03;
const S_AND_SAVEEXEC_B32: u8 = 0x3C;
const S_OR_B32: u8 = 0x10;
const V_MOV_B32: u8 = 0x01;
const V_AND_B32: u8 = 0x1B;
const V_CMP_EQ_U32: u16 = 0xC2;
const V_CNDMASK_B32: u16 = 0x101;
const V_MBCNT_LO_U32_B32: u16 = 0x365;
/// The inline constant -1.
const MINUS_1: u16 = 193;
const S_CBRANCH_SCC1: u8 = 5;
const S_CBRANCH_EXECZ: u8 = 8;
const VCC_LO: u8 = 106;
const EXEC_LO: u8 = 126;
/// `v_cmp_eq_u32 vcc_lo, 0, v7`.
const VCC_IS_V7_EVEN: u32 = 0x7D84_0E80;
/// `s_cmp_eq_u32 s5, 1`.
const S5_IS_1: u32 = 0xBF06_8105;

/// Even lanes run the code; in it, unless `s5` is 1, `s9` becomes the
/// mask of lane 0. Before it, `s9` holds the number 7. After it, each
/// lane stores its bit of `s9`: 1 in lane 0, else 0. The lane count
/// (`v_mbcnt`) asks for the console's lanes, as the lighting programs do.
fn skipped() -> Vec<u32> {
    let mut w = PROLOGUE.to_vec();
    w.push(V16_IS_32_TIMES_V0);
    w.push(vop2(7, V_AND_B32, k(1), 0)); // v_and_b32 v7, 1, v0
    w.extend(vop3(4, V_MBCNT_LO_U32_B32, MINUS_1, k(0), 0)); // v_mbcnt_lo_u32_b32 v4, -1, 0
    w.push(sop1(9, S_MOV_B32, 128 + 7)); // s_mov_b32 s9, 7
    w.push(VCC_IS_V7_EVEN);
    w.push(sop1(6, S_AND_SAVEEXEC_B32, VCC_LO)); // s_and_saveexec_b32 s6, vcc_lo
    w.push(branch(S_CBRANCH_EXECZ, 5)); // over the code, to the join
    w.push(S5_IS_1);
    w.push(branch(S_CBRANCH_SCC1, 2)); // over the compare
    w.extend(vop3(9, V_CMP_EQ_U32, k(0), v(0), 0)); // v_cmp_eq_u32 s9, 0, v0
    w.push(vop1(3, V_MOV_B32, k(0))); // v_mov_b32 v3, 0
    w.push(sop2(S_OR_B32, EXEC_LO, EXEC_LO, 6)); // s_or_b32 exec_lo, exec_lo, s6
    w.extend(vop3(1, V_CNDMASK_B32, k(0), k(1), 9)); // v_cndmask_b32 v1, 0, 1, s9
    w.extend(store(1, 0));
    w.push(S_ENDPGM);
    w
}

fn wave32(words: &[u32]) -> crate::native::NativeProgram {
    let mut n = native(words, 32, 0);
    n.wave64 = false;
    n
}

#[test]
fn the_test_program_is_what_its_comments_say() {
    let all = listing(&skipped(), false);
    for want in [
        "v_and_b32 v7, 1, v0",
        "v_mbcnt_lo_u32_b32 v4, -1, 0",
        "s_mov_b32 s9, 7",
        "v_cmp_eq_u32 vcc_lo, 0, v7",
        "s_and_saveexec_b32 s6, vcc_lo",
        "s_cbranch_execz",
        "s_cmp_eq_u32 s5, 1",
        "s_cbranch_scc1",
        "v_cmp_eq_u32 s9, 0, v0",
        "v_mov_b32 v3, 0",
        "s_or_b32 exec_lo, exec_lo, s6",
        "v_cndmask_b32 v1, 0, 1, s9",
    ] {
        assert!(all.contains(want), "{want:?} not in:\n{all}");
    }
}

/// Refused before as "a lane-mask join of an untracked mask".
#[test]
fn a_mask_written_in_skipped_code_over_reused_data_is_joined() {
    for host_wave32 in [false, true] {
        lowered(&wave32(&skipped()), host_wave32, false)
            .unwrap_or_else(|e| panic!("host_wave32 {host_wave32}: {e}"));
    }
}
