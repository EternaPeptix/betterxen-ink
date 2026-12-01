//! Whole-wave emission against synthetic console sequences.
//!
//! The sequences are the same shape as `tests/wave.rs`: encodings produced by the public LLVM
//! assembler for gfx1030 (`llvm-mc -arch=amdgcn -mcpu=gfx1030 -show-encoding`), quoted above each
//! case, so recognition comes from the instruction definitions rather than from this crate's own
//! output. The expected HLSL is written out in full: an emission change has to be deliberate.
//!
//! Nothing here compiles the HLSL or runs it on a device — no DXC run and no GPU run was made.

use gfx10_translate::decode::decode;
use gfx10_translate::wave::{Kind, Op, WholeWave, analyse};
use gfx10_translate::wave_emit::{SCRATCH_SLOTS, emit_hlsl, try_emit_hlsl};

fn words(hex: &str) -> Vec<u32> {
    hex.split_whitespace()
        .map(|w| u32::from_str_radix(w, 16).unwrap())
        .collect()
}

/// Recognises the single whole-wave section in a program (the trailing `s_endpgm` is added here).
fn whole(hex: &str) -> WholeWave {
    let insts =
        decode(&words(&format!("{hex} bf810000"))).unwrap_or_else(|e| panic!("decode: {e}"));
    let found = analyse(&insts);
    assert_eq!(found.len(), 1, "{found:?}");
    match found[0].result.as_ref() {
        Ok(whole) => *whole,
        Err(refusal) => panic!("refused: {refusal}"),
    }
}

/// A 64-lane inclusive sum: four DPP row scans, four `v_readlane` row totals, then the total
/// broadcast back to every lane. Same encoding as `tests/wave.rs::SUM_REDUCTION`.
const SUM_REDUCTION: &str = "\
        be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
        ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
        ff011801 4a020501 d7600002 00011f01 d7600003 00013f01 \
        d7600004 00015f01 d7600005 00017f01 d5250003 00000602 \
        d5250003 00000903 d5250003 00000b03 7e020303 befe0400";

/// The same shape with `v_max_i32` instead of `v_add_nc_u32`, and `row_shl` accumulating upward
/// (its out-of-row reads are zero, the neutral element of a max). Assembled here with
/// `llvm-mc ... -show-encoding`; the four row maxima are read from lane 0 of each row.
const MAX_I_REDUCTION: &str = "\
        be8025c1 7e020300 7e0402fa ff010101 24020501 7e0402fa \
        ff010201 24020501 7e0402fa ff010401 24020501 7e0402fa \
        ff010801 24020501 d7600002 00010101 d7600003 00012101 \
        d7600004 00014101 d7600005 00016101 d5120003 00000602 \
        d5120003 00000903 d5120003 00000b03 7e020303 befe0400";

/// The 64-lane inclusive **prefix** sum, same encoding as `tests/wave.rs::a_dpp_prefix_sum...`:
/// four row scans, the other row's last lane through `v_permlanex16`, and the low half's total
/// carried into lanes 32..63 by `v_readlane` + `v_cndmask`.
const PREFIX_SUM: &str = "\
        be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
        ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
        ff011801 4a020501 d7650004 000100c1 d7660004 000208c1 \
        be8203c1 d7780003 00080501 360a0890 d4c4006a 00010105 \
        02060680 4a020701 d7600003 00013f01 d4c6006a 00014104 \
        d5010006 01a80680 4a020d01 befe0400";

/// The `v_max_u32` case from `tests/wave.rs`, with `v_or_b32` instead: `Or`'s identity is also 0,
/// so `row_shl`'s out-of-row reads are neutral and the shape is recognised unchanged.
const OR_REDUCTION: &str = "\
        be8025c1 7e020300 7e0402fa ff010101 38020501 7e0402fa \
        ff010201 38020501 7e0402fa ff010401 38020501 7e0402fa \
        ff010801 38020501 d7600002 00010101 d7600003 00012101 \
        d7600004 00014101 d7600005 00016101 d51c0003 00000602 \
        d51c0003 00000903 d51c0003 00000b03 7e020303 befe0400";

const ADD_U_REDUCTION_HLSL: &str = r#"// bx_wave64 section 0: Reduction(AddU) v0 -> v1, 64 console lanes as two host waves of 32.
// call from the section: bx_wave64_s0_reduction_add_u(SV_GroupIndex, v0, v1);
groupshared uint bx_wave64_s0[32];

void bx_wave64_s0_reduction_add_u(uint bx_group_index, uint bx_in_v0, out uint bx_out_v1) {
    uint bx_wave = bx_group_index >> 5;
    uint bx_partial = WaveActiveSum(bx_in_v0);
    if (WaveGetLaneIndex() == 0) { bx_wave64_s0[bx_wave] = bx_partial; }
    GroupMemoryBarrierWithGroupSync();
    bx_out_v1 = bx_partial + bx_wave64_s0[bx_wave ^ 1];
}
"#;

const MAX_I_REDUCTION_HLSL: &str = r#"// bx_wave64 section 0: Reduction(MaxI) v0 -> v1, 64 console lanes as two host waves of 32.
// call from the section: bx_wave64_s0_reduction_max_i(SV_GroupIndex, v0, v1);
groupshared int bx_wave64_s0[32];

void bx_wave64_s0_reduction_max_i(uint bx_group_index, uint bx_in_v0, out uint bx_out_v1) {
    uint bx_wave = bx_group_index >> 5;
    int bx_partial = WaveActiveMax(asint(bx_in_v0));
    if (WaveGetLaneIndex() == 0) { bx_wave64_s0[bx_wave] = bx_partial; }
    GroupMemoryBarrierWithGroupSync();
    bx_out_v1 = asuint(max(bx_partial, bx_wave64_s0[bx_wave ^ 1]));
}
"#;

const PREFIX_SUM_HLSL: &str = r#"// bx_wave64 section 0: Prefix(AddU) v0 -> v1, 64 console lanes as two host waves of 32.
// call from the section: bx_wave64_s0_prefix_add_u(SV_GroupIndex, v0, v1);
groupshared uint bx_wave64_s0[32];

void bx_wave64_s0_prefix_add_u(uint bx_group_index, uint bx_in_v0, out uint bx_out_v1) {
    uint bx_wave = bx_group_index >> 5;
    uint bx_total = WaveActiveSum(bx_in_v0);
    uint bx_prefix = WavePrefixSum(bx_in_v0) + bx_in_v0;
    if (WaveGetLaneIndex() == 0) { bx_wave64_s0[bx_wave] = bx_total; }
    GroupMemoryBarrierWithGroupSync();
    bx_out_v1 = bx_prefix + (((bx_wave & 1) != 0) ? bx_wave64_s0[bx_wave ^ 1] : 0u);
}
"#;

const OR_REDUCTION_HLSL: &str = r#"// bx_wave64 section 0: Reduction(Or) v0 -> v1, 64 console lanes as two host waves of 32.
// call from the section: bx_wave64_s0_reduction_or(SV_GroupIndex, v0, v1);
groupshared uint bx_wave64_s0[32];

void bx_wave64_s0_reduction_or(uint bx_group_index, uint bx_in_v0, out uint bx_out_v1) {
    uint bx_wave = bx_group_index >> 5;
    uint bx_partial = WaveActiveBitOr(bx_in_v0);
    if (WaveGetLaneIndex() == 0) { bx_wave64_s0[bx_wave] = bx_partial; }
    GroupMemoryBarrierWithGroupSync();
    bx_out_v1 = bx_partial | bx_wave64_s0[bx_wave ^ 1];
}
"#;

#[test]
fn add_u_reduction_emits_the_sum_and_the_cross_half_combine() {
    let whole = whole(SUM_REDUCTION);
    assert_eq!((whole.kind, whole.op), (Kind::Reduction, Op::AddU));
    assert_eq!((whole.input_vgpr, whole.result_vgpr), (0, 1));
    let text = emit_hlsl(&whole, &whole.io(0), true).expect("emitted");
    assert_eq!(text, ADD_U_REDUCTION_HLSL);
    // The three pieces the lowering is: the wave intrinsic, the exchange, the barrier.
    assert!(text.contains("WaveActiveSum"));
    assert!(text.contains("groupshared uint bx_wave64_s0[32];"));
    assert!(text.contains("GroupMemoryBarrierWithGroupSync();"));
    assert!(text.contains("bx_wave64_s0[bx_wave ^ 1]"));
}

#[test]
fn max_i_reduction_emits_the_signed_max_not_the_unsigned_one() {
    let whole = whole(MAX_I_REDUCTION);
    assert_eq!((whole.kind, whole.op), (Kind::Reduction, Op::MaxI));
    let text = emit_hlsl(&whole, &whole.io(0), true).expect("emitted");
    assert_eq!(text, MAX_I_REDUCTION_HLSL);
    // The signedness is the whole point of this case: the input is reinterpreted as `int`, the
    // intrinsic is the signed overload, and the result goes back to the translator's `uint`.
    assert!(text.contains("int bx_partial = WaveActiveMax(asint(bx_in_v0));"));
    assert!(!text.contains("asuint(bx_in_v0)"));
    assert!(!text.contains("WaveActiveMax(bx_in_v0)"));
}

#[test]
fn add_u_prefix_emits_the_prefix_intrinsic_and_the_same_cross_half_combine() {
    let whole = whole(PREFIX_SUM);
    assert_eq!((whole.kind, whole.op), (Kind::Prefix, Op::AddU));
    let text = emit_hlsl(&whole, &whole.io(0), true).expect("emitted");
    assert_eq!(text, PREFIX_SUM_HLSL);
    // `WavePrefixSum` is exclusive; the console's prefix is inclusive, so the lane's own value is
    // added. The high half adds the low half's total from the same exchange a reduction uses.
    assert!(text.contains("WavePrefixSum(bx_in_v0) + bx_in_v0"));
    assert!(text.contains("GroupMemoryBarrierWithGroupSync();"));
    assert!(text.contains("((bx_wave & 1) != 0) ? bx_wave64_s0[bx_wave ^ 1] : 0u"));
}

#[test]
fn or_reduction_emits_the_bitwise_or_intrinsic() {
    let whole = whole(OR_REDUCTION);
    assert_eq!((whole.kind, whole.op), (Kind::Reduction, Op::Or));
    let text = emit_hlsl(&whole, &whole.io(0), true).expect("emitted");
    assert_eq!(text, OR_REDUCTION_HLSL);
    assert!(text.contains("WaveActiveBitOr(bx_in_v0)"));
    assert!(text.contains("bx_partial | bx_wave64_s0[bx_wave ^ 1]"));
}

#[test]
fn every_reduction_operation_maps_to_its_own_intrinsic_and_scratch_type() {
    // No recognition needed: the mapping is the property under test. A constructed value with the
    // same shape as a recognised one is enough.
    let cases: &[(Op, &str, &str)] = &[
        (Op::AddU, "WaveActiveSum(bx_in_v2)", "uint"),
        (Op::AddF, "WaveActiveSum(asfloat(bx_in_v2))", "float"),
        (Op::MinU, "WaveActiveMin(bx_in_v2)", "uint"),
        (Op::MaxU, "WaveActiveMax(bx_in_v2)", "uint"),
        (Op::MinI, "WaveActiveMin(asint(bx_in_v2))", "int"),
        (Op::MaxI, "WaveActiveMax(asint(bx_in_v2))", "int"),
        (Op::MinF, "WaveActiveMin(asfloat(bx_in_v2))", "float"),
        (Op::MaxF, "WaveActiveMax(asfloat(bx_in_v2))", "float"),
        (Op::Or, "WaveActiveBitOr(bx_in_v2)", "uint"),
        (Op::And, "WaveActiveBitAnd(bx_in_v2)", "uint"),
        (Op::Xor, "WaveActiveBitXor(bx_in_v2)", "uint"),
    ];
    for &(op, intrinsic, ty) in cases {
        let whole = WholeWave {
            op,
            kind: Kind::Reduction,
            lanes: 64,
            input_vgpr: 2,
            result_vgpr: 3,
        };
        let text =
            emit_hlsl(&whole, &whole.io(0), true).unwrap_or_else(|| panic!("{op:?} refused"));
        assert!(text.contains(intrinsic), "{op:?}: {text}");
        assert!(
            text.contains(&format!("groupshared {ty} bx_wave64_s0[32];")),
            "{op:?}: {text}"
        );
    }
}

#[test]
fn add_f16_lo_is_refused_with_its_reason() {
    let whole = WholeWave {
        op: Op::AddF16Lo,
        kind: Kind::Reduction,
        lanes: 64,
        input_vgpr: 2,
        result_vgpr: 3,
    };
    assert_eq!(emit_hlsl(&whole, &whole.io(0), true), None);
    let refusal = try_emit_hlsl(&whole, &whole.io(0), true).expect_err("refused");
    assert_eq!(
        refusal.0,
        "AddF16Lo: no HLSL wave intrinsic reproduces v_add_f16 on the low 16 bits of each lane — \
         the console rounds every half-precision step in its own order, so a float wave sum would \
         round differently; refused rather than emitted approximately"
    );

    // The same refusal for a prefix, rather than a different path that might look supported.
    let prefix = WholeWave {
        kind: Kind::Prefix,
        ..whole
    };
    assert_eq!(emit_hlsl(&prefix, &prefix.io(0), true), None);
}

#[test]
fn a_non_sum_prefix_and_a_64_lane_host_are_refused_with_reasons() {
    for op in [
        Op::MinU,
        Op::MaxU,
        Op::MinI,
        Op::MaxI,
        Op::MinF,
        Op::MaxF,
        Op::Or,
        Op::And,
        Op::Xor,
    ] {
        let whole = WholeWave {
            op,
            kind: Kind::Prefix,
            lanes: 64,
            input_vgpr: 2,
            result_vgpr: 3,
        };
        assert_eq!(emit_hlsl(&whole, &whole.io(0), true), None, "{op:?}");
        let refusal = try_emit_hlsl(&whole, &whole.io(0), true).expect_err("refused");
        assert!(
            refusal.0.contains("WavePrefixSum is the only prefix"),
            "{op:?}: {refusal}"
        );
    }

    let sum = whole(SUM_REDUCTION);
    assert_eq!(emit_hlsl(&sum, &sum.io(0), false), None);
    let refusal = try_emit_hlsl(&sum, &sum.io(0), false).expect_err("refused");
    assert_eq!(
        refusal.0,
        "the host wave is 64 lanes, so the console's wave already is the host wave; this emitter \
         produces only the 32-lane cross-half lowering"
    );

    let not_64 = WholeWave { lanes: 32, ..sum };
    assert_eq!(emit_hlsl(&not_64, &not_64.io(0), true), None);
    let refusal = try_emit_hlsl(&not_64, &not_64.io(0), true).expect_err("refused");
    assert!(
        refusal.0.contains("not over the console's 64 lanes"),
        "{refusal}"
    );
}

/// Two consecutive sections of the **same** shape write the same registers, so a name derived from
/// the registers alone would declare `groupshared uint bx_wave64_s0[32];` twice and not compile.
/// The section ordinal in `WholeWaveIo` is what keeps them apart.
#[test]
fn consecutive_sections_declare_distinct_groupshared_names() {
    let insts = decode(&words(&format!("{SUM_REDUCTION} {SUM_REDUCTION} bf810000"))).unwrap();
    let found = analyse(&insts);
    assert_eq!(found.len(), 2, "{found:?}");
    let mut declarations = Vec::new();
    let mut functions = Vec::new();
    for (section, found) in found.iter().enumerate() {
        let whole = found.result.as_ref().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((whole.input_vgpr, whole.result_vgpr), (0, 1));
        let text = emit_hlsl(whole, &whole.io(section), true).expect("emitted");
        let declaration = text
            .lines()
            .find(|line| line.starts_with("groupshared"))
            .unwrap_or_else(|| panic!("no declaration: {text}"))
            .to_string();
        let function = text
            .lines()
            .find(|line| line.starts_with("void "))
            .unwrap_or_else(|| panic!("no function: {text}"))
            .to_string();
        declarations.push(declaration);
        functions.push(function);
    }
    assert_eq!(declarations[0], "groupshared uint bx_wave64_s0[32];");
    assert_eq!(declarations[1], "groupshared uint bx_wave64_s1[32];");
    assert_ne!(functions[0], functions[1]);
    assert_eq!(SCRATCH_SLOTS, 32);
}
