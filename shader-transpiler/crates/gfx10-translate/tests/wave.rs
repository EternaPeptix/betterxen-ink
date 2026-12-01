//! Whole-wave recognition against synthetic console sequences.
//!
//! Every encoding here was produced by the public LLVM assembler for gfx1030 —
//! `llvm-mc -arch=amdgcn -mcpu=gfx1030 -show-encoding` — and the assembly is quoted above each
//! case, so the expected result comes from the instruction definitions rather than from this
//! crate's own output. The sequences are synthetic: they are hand-written reductions and prefix
//! scans of the shape the console compiler emits, not disassembly of any title.

use gfx10_translate::decode::decode;
use gfx10_translate::wave::{Kind, Op, Reason, Section, analyse};

fn words(hex: &str) -> Vec<u32> {
    hex.split_whitespace()
        .map(|w| u32::from_str_radix(w, 16).unwrap())
        .collect()
}

fn sections(hex: &str) -> Vec<Section> {
    let insts = decode(&words(hex)).unwrap_or_else(|e| panic!("decode: {e}"));
    analyse(&insts)
}

/// A 64-lane inclusive sum: four DPP row scans, four `v_readlane` row totals added as scalars, then
/// the total broadcast back to every lane.
///
/// ```text
/// s_or_saveexec_b64 s[0:1], -1
/// v_mov_b32_e32 v1, v0
/// v_mov_b32_dpp v2, v1 row_shr:1          ; v2[lane] = v1[lane - 1] in the 16-lane row, else 0
/// v_add_nc_u32_e32 v1, v1, v2             ; window 2
/// v_mov_b32_dpp v2, v1 row_shr:2          ; ... window 4, 8, then 16: the row's inclusive scan
/// v_add_nc_u32_e32 v1, v1, v2
/// v_mov_b32_dpp v2, v1 row_shr:4
/// v_add_nc_u32_e32 v1, v1, v2
/// v_mov_b32_dpp v2, v1 row_shr:8
/// v_add_nc_u32_e32 v1, v1, v2
/// v_readlane_b32 s2, v1, 15               ; the four row totals
/// v_readlane_b32 s3, v1, 31
/// v_readlane_b32 s4, v1, 47
/// v_readlane_b32 s5, v1, 63
/// v_add_nc_u32_e64 v3, s2, s3
/// v_add_nc_u32_e64 v3, v3, s4
/// v_add_nc_u32_e64 v3, v3, s5             ; s2 + s3 + s4 + s5 = the whole wave's sum
/// v_mov_b32_e32 v1, v3
/// s_mov_b64 exec, s[0:1]
/// s_endpgm
/// ```
const SUM_REDUCTION: &str = "\
        be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
        ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
        ff011801 4a020501 d7600002 00011f01 d7600003 00013f01 \
        d7600004 00015f01 d7600005 00017f01 d5250003 00000602 \
        d5250003 00000903 d5250003 00000b03 7e020303 befe0400";

#[test]
fn a_dpp_sum_reduction_is_recognised() {
    let found = sections(&format!("{SUM_REDUCTION} bf810000"));
    assert_eq!(found.len(), 1, "{found:?}");
    let section = &found[0];
    assert_eq!(section.open, 0);
    assert_eq!(section.close, Some(18));
    let whole = section
        .result
        .as_ref()
        .unwrap_or_else(|e| panic!("refused: {e}"));
    assert_eq!(whole.kind, Kind::Reduction);
    assert_eq!(whole.op, Op::AddU);
    assert_eq!(whole.lanes, 64);
    assert_eq!(whole.to_string(), "Reduction(AddU) over 64 lanes");
}

/// The same four DPP row scans, then the cross-row carries that make it a 64-lane **prefix**: the
/// other row's last lane comes in through `v_permlanex16` (an all-ones selector broadcasts lane 15
/// of the other 16-lane row) with a lane-bit-4 predicate, and lanes 32..63 then take the low half's
/// total through `v_readlane`.
///
/// ```text
/// s_or_saveexec_b64 s[0:1], -1
/// v_mov_b32_e32 v1, v0
/// v_mov_b32_dpp v2, v1 row_shr:1
/// v_add_nc_u32_e32 v1, v1, v2             ; ... four steps: the row's inclusive scan
/// v_mbcnt_lo_u32_b32 v4, -1, 0
/// v_mbcnt_hi_u32_b32 v4, -1, v4           ; v4 = the lane's own index
/// s_mov_b32 s2, -1
/// v_permlanex16_b32 v3, v1, s2, s2        ; v3[lane] = v1[lane ^ 16] -> the other row's lane 15
/// v_and_b32_e32 v5, 16, v4                ; bit 4 of the lane index
/// v_cmp_gt_u32_e64 vcc_lo, v5, 0
/// v_cndmask_b32_e32 v3, 0, v3, vcc_lo     ; only lanes 16..31 and 48..63 take the carry
/// v_add_nc_u32_e32 v1, v1, v3
/// v_readlane_b32 s3, v1, 31               ; the low half's total
/// v_cmp_ge_u32_e64 vcc_lo, v4, 32
/// v_cndmask_b32_e64 v6, 0, s3, vcc_lo     ; only lanes 32..63 take it
/// v_add_nc_u32_e32 v1, v1, v6
/// s_mov_b64 exec, s[0:1]
/// s_endpgm
/// ```
#[test]
fn a_dpp_prefix_sum_is_recognised() {
    let hex = "\
        be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
        ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
        ff011801 4a020501 d7650004 000100c1 d7660004 000208c1 \
        be8203c1 d7780003 00080501 360a0890 d4c4006a 00010105 \
        02060680 4a020701 d7600003 00013f01 d4c6006a 00014104 \
        d5010006 01a80680 4a020d01 befe0400 bf810000";
    let found = sections(hex);
    assert_eq!(found.len(), 1, "{found:?}");
    let section = &found[0];
    let whole = section
        .result
        .as_ref()
        .unwrap_or_else(|e| panic!("refused: {e}"));
    assert_eq!(whole.kind, Kind::Prefix);
    assert_eq!(whole.op, Op::AddU);
    assert_eq!(whole.lanes, 64);
    assert_eq!(whole.to_string(), "Prefix(AddU) over 64 lanes");
}

/// A whole-wave region that contains an instruction the simulation does not model is refused **by
/// name**, so the refusal says what to implement next rather than only that it failed.
///
/// ```text
/// s_or_saveexec_b64 s[0:1], -1
/// v_mov_b32_dpp v2, v1 row_shr:1
/// v_sin_f32_e32 v3, v2                    ; not modelled
/// s_mov_b64 exec, s[0:1]
/// s_endpgm
/// ```
#[test]
fn an_unmodelled_step_is_reported_by_name() {
    // be8025c1 = s_or_saveexec_b64 s[0:1], -1
    // 7e0402fa ff011101 = v_mov_b32_dpp v2, v1 row_shr:1
    // 7e066b02 = v_sin_f32_e32 v3, v2
    // befe0400 = s_mov_b64 exec, s[0:1]
    let found = sections("be8025c1 7e0402fa ff011101 7e066b02 befe0400 bf810000");
    assert_eq!(found.len(), 1, "{found:?}");
    let refusal = found[0]
        .result
        .as_ref()
        .err()
        .unwrap_or_else(|| panic!("recognised as a whole-wave section: {:?}", found[0]));
    assert_eq!(refusal.kind, Reason::Unknown);
    assert!(
        refusal.inst.contains("v_sin_f32"),
        "the refusal must name the instruction: {refusal}"
    );
    assert!(
        refusal.to_string().starts_with("Unknown(\"v_sin_f32"),
        "the refusal must read as Unknown(\"<name>\"): {refusal}"
    );
}

/// A section that narrows EXEC and then writes a VGPR is refused: the write happens only for the
/// selected lanes, so the value the simulation folds is not what every lane receives.
///
/// ```text
/// s_or_saveexec_b64 s[0:1], -1
/// v_mov_b32_dpp v2, v1 row_shr:1
/// s_mov_b32 s2, 1                          ; one lane
/// s_and_b32 exec_lo, exec_lo, s2           ; EXEC is now narrower than the wave
/// v_add_nc_u32_e32 v1, v1, v2              ; a VGPR write outside EXEC
/// s_mov_b64 exec, s[0:1]
/// s_endpgm
/// ```
#[test]
fn a_write_outside_exec_is_refused() {
    // be8025c1 = s_or_saveexec_b64 s[0:1], -1
    // 7e0402fa ff011101 = v_mov_b32_dpp v2, v1 row_shr:1
    // be820381 = s_mov_b32 s2, 1
    // 877e027e = s_and_b32 exec_lo, exec_lo, s2
    // 4a020501 = v_add_nc_u32_e32 v1, v1, v2
    // befe0400 = s_mov_b64 exec, s[0:1]
    let found = sections("be8025c1 7e0402fa ff011101 be820381 877e027e 4a020501 befe0400 bf810000");
    assert_eq!(found.len(), 1, "{found:?}");
    let refusal = found[0]
        .result
        .as_ref()
        .err()
        .unwrap_or_else(|| panic!("recognised: {:?}", found[0]));
    assert_eq!(refusal.kind, Reason::WriteOutsideExec);
    assert!(
        refusal.inst.contains("v_add_nc_u32"),
        "the refusal must name the writing instruction: {refusal}"
    );
    assert!(
        refusal.to_string().contains("write outside EXEC"),
        "{refusal}"
    );
}

/// A section whose mask is not statically the whole wave may select more than one console wave, so
/// it is refused rather than lowered.
///
/// ```text
/// s_or_saveexec_b64 s[0:1], s[2:3]         ; a runtime mask
/// v_mov_b32_dpp v2, v1 row_shr:1
/// s_mov_b64 exec, s[0:1]
/// s_endpgm
/// ```
#[test]
fn a_runtime_mask_selects_an_unknown_number_of_waves() {
    // be802502 = s_or_saveexec_b64 s[0:1], s[2:3]
    let found = sections("be802502 7e0402fa ff011101 befe0400 bf810000");
    assert_eq!(found.len(), 1, "{found:?}");
    let refusal = found[0].result.as_ref().err().unwrap();
    assert_eq!(refusal.kind, Reason::TwoWaves);
    assert!(
        refusal.to_string().contains("two console waves"),
        "{refusal}"
    );
}

/// A loop that jumps back over the section reaches it more than once per thread group, which the
/// whole-wave simulation does not model.
///
/// ```text
/// s_or_saveexec_b64 s[0:1], -1
/// v_mov_b32_dpp v2, v1 row_shr:1
/// s_mov_b64 exec, s[0:1]
/// s_branch -5                              ; back to the saveexec: the section runs again
/// s_endpgm
/// ```
#[test]
fn a_section_a_loop_reaches_twice_is_refused() {
    // `s_branch` takes a signed dword offset from the instruction after it, and it is the loop
    // *after* the section that makes it run more than once:
    //   word 0: s_or_saveexec_b64 s[0:1], -1
    //   word 1: v_mov_b32_dpp v2, v1 row_shr:1  (two words: 1 and 2)
    //   word 3: s_mov_b64 exec, s[0:1]
    //   word 4: s_branch -5  -> target word 0, the saveexec again
    //   word 5: s_endpgm
    let hex = "be8025c1 7e0402fa ff011101 befe0400 bf82fffb bf810000";
    let insts = decode(&words(hex)).expect("decode");
    let found = analyse(&insts);
    assert_eq!(found.len(), 1, "{found:?}");
    let refusal = found[0].result.as_ref().err().unwrap();
    assert_eq!(refusal.kind, Reason::ReachedTwice);
    assert!(refusal.to_string().contains("more than once"), "{refusal}");
}

/// A region that opens EXEC but has no wave step in it is not a whole-wave section, and is reported
/// rather than skipped.
#[test]
fn a_region_without_a_wave_step_is_not_a_section() {
    // s_or_saveexec_b64 s[0:1], -1; v_add_nc_u32_e32 v0, v1, v2; s_mov_b64 exec, s[0:1]
    let found = sections("be8025c1 4a020501 befe0400 bf810000");
    assert_eq!(found.len(), 1, "{found:?}");
    let refusal = found[0].result.as_ref().err().unwrap();
    assert_eq!(refusal.kind, Reason::NotWholeWave);
}

/// A section that never restores the saved mask is refused, and so is one whose save slot is
/// written inside it.
#[test]
fn unterminated_and_clobbered_sections_are_refused() {
    // be8025c1 = s_or_saveexec_b64 s[0:1], -1; 7e0402fa ff011101 = v_mov_b32_dpp v2, v1 row_shr:1
    let found = sections("be8025c1 7e0402fa ff011101 bf810000");
    assert_eq!(found[0].close, None);
    assert_eq!(
        found[0].result.as_ref().err().unwrap().kind,
        Reason::Unterminated
    );

    // be800381 = s_mov_b32 s0, 1: the save slot s[0:1] is overwritten before the restore.
    let found = sections("be8025c1 7e0402fa ff011101 be800381 befe0400 bf810000");
    assert_eq!(
        found[0].result.as_ref().err().unwrap().kind,
        Reason::MaskOverwritten
    );
}

/// The four DPP row scans on their own are a 16-lane-per-row scan, not a 64-lane result: the four
/// rows never see each other. That is exactly the shape a wave32 lowering would leave behind, so it
/// must be refused rather than reported as a prefix.
///
/// ```text
/// s_or_saveexec_b64 s[0:1], -1
/// v_mov_b32_e32 v1, v0
/// v_mov_b32_dpp v2, v1 row_shr:1
/// v_add_nc_u32_e32 v1, v1, v2
/// v_mov_b32_dpp v2, v1 row_shr:2
/// v_add_nc_u32_e32 v1, v1, v2
/// v_mov_b32_dpp v2, v1 row_shr:4
/// v_add_nc_u32_e32 v1, v1, v2
/// v_mov_b32_dpp v2, v1 row_shr:8
/// v_add_nc_u32_e32 v1, v1, v2             ; v1[lane] = the 16-lane row's inclusive scan
/// s_mov_b64 exec, s[0:1]
/// s_endpgm
/// ```
#[test]
fn a_row_scan_without_the_cross_row_carries_is_refused() {
    let hex = "\
        be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
        ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
        ff011801 4a020501 befe0400 bf810000";
    let found = sections(hex);
    assert_eq!(found.len(), 1, "{found:?}");
    let refusal = found[0]
        .result
        .as_ref()
        .err()
        .unwrap_or_else(|| panic!("recognised a 16-lane row scan as a whole-wave result"));
    assert_eq!(refusal.kind, Reason::NotReduction);
    assert!(
        refusal.to_string().contains("v0 lanes 48..=63"),
        "the refusal should show a row-local set: {refusal}"
    );
}

/// The SOPP branch word for a jump from instruction `from` to instruction `target`, in words.
fn s_branch(from: usize, target: usize) -> u32 {
    let simm16 = (target as i32 - (from as i32 + 1)) as i16 as u16;
    0xbf82_0000 | u32::from(simm16)
}

#[test]
fn a_branch_from_after_a_section_into_it_is_refused() {
    // Without this case the section is entered at a point where its EXEC mask is not established,
    // and the tail instructions would be translated as ordinary code around the emitted call.
    let mut program = words(SUM_REDUCTION);
    let from = program.len();
    program.push(s_branch(from, 5));
    program.push(0xbf81_0000); // s_endpgm
    let insts = decode(&program).unwrap();
    let found = analyse(&insts);
    assert_eq!(found.len(), 1, "{found:?}");
    match &found[0].result {
        Err(refusal) => {
            assert_eq!(refusal.kind, Reason::ReachedTwice, "{refusal:?}");
            assert!(
                refusal.why.contains("jumps into it"),
                "the reason names the branch-into-the-section case: {}",
                refusal.why
            );
        }
        Ok(whole) => panic!("a branch into the section must be refused, got {whole:?}"),
    }
}

/// `s_nand_saveexec_b64 s[0:1], 0` selects the whole wave just as `s_or_saveexec_b64 s[0:1], -1`
/// does (`exec = ~(saved & 0)`), so the same reduction is recognised through it.
#[test]
fn the_nand_form_of_the_open_is_accepted() {
    // be802980 = s_nand_saveexec_b64 s[0:1], 0
    let nand = format!("be802980 {}", &SUM_REDUCTION["be8025c1 ".len()..]);
    let found = sections(&format!("{nand} bf810000"));
    assert_eq!(found.len(), 1, "{found:?}");
    let whole = found[0]
        .result
        .as_ref()
        .unwrap_or_else(|e| panic!("refused: {e}"));
    assert_eq!(whole.kind, Kind::Reduction);
    assert_eq!(whole.op, Op::AddU);
}

/// Two whole-wave sections in one program are reported separately, each with its own result.
#[test]
fn every_section_in_a_program_is_reported() {
    let found = sections(&format!("{SUM_REDUCTION} {SUM_REDUCTION} bf810000"));
    assert_eq!(found.len(), 2, "{found:?}");
    for section in &found {
        let whole = section.result.as_ref().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((whole.kind, whole.op), (Kind::Reduction, Op::AddU));
    }
    assert!(found[0].close < Some(found[1].open), "{found:?}");
}

/// A second operation from the table, so the recognition is not tied to `AddU`: a 64-lane **max**
/// reduction. `row_shl` accumulates upward inside each 16-lane row and its out-of-row reads are
/// zero — the neutral element of `v_max_u32` — so lane 0 of each row ends up holding that row's
/// maximum, and the four row maxima are combined as scalars.
///
/// ```text
/// s_or_saveexec_b64 s[0:1], -1
/// v_mov_b32_e32 v1, v0
/// v_mov_b32_dpp v2, v1 row_shl:1
/// v_max_u32_e32 v1, v1, v2                ; ... row_shl 1, 2, 4, 8: the row's maximum at lane 0
/// v_readlane_b32 s2, v1, 0
/// v_readlane_b32 s3, v1, 16
/// v_readlane_b32 s4, v1, 32
/// v_readlane_b32 s5, v1, 48
/// v_max_u32_e64 v3, s2, s3
/// v_max_u32_e64 v3, v3, s4
/// v_max_u32_e64 v3, v3, s5
/// v_mov_b32_e32 v1, v3
/// s_mov_b64 exec, s[0:1]
/// s_endpgm
/// ```
#[test]
fn a_dpp_max_reduction_is_recognised() {
    let hex = "\
        be8025c1 7e020300 7e0402fa ff010101 28020501 7e0402fa \
        ff010201 28020501 7e0402fa ff010401 28020501 7e0402fa \
        ff010801 28020501 d7600002 00010101 d7600003 00012101 \
        d7600004 00014101 d7600005 00016101 d5140003 00000602 \
        d5140003 00000903 d5140003 00000b03 7e020303 befe0400 \
        bf810000";
    let found = sections(hex);
    assert_eq!(found.len(), 1, "{found:?}");
    let whole = found[0]
        .result
        .as_ref()
        .unwrap_or_else(|e| panic!("refused: {e}"));
    assert_eq!(whole.kind, Kind::Reduction);
    assert_eq!(whole.op, Op::MaxU);
    assert_eq!(whole.lanes, 64);
}
