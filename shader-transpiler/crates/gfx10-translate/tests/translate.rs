//! The translator against its reference. The golden files hold small VS/PS pairs written in
//! GFX10.3 assembly, assembled by the public LLVM assembler, with the HLSL and input layout the
//! Python prototype (scripts/console-shader/translate.py) produces for them; regenerate them
//! with scripts/console-shader/gen_translate_goldens.py. Between them the cases use every rule
//! the translator has. Refusals are checked separately.

use gfx10_translate::decode::decode;
use gfx10_translate::translate::{Stage, Translator, translate_pair};

fn words(hex: &str) -> Vec<u32> {
    hex.split_whitespace()
        .map(|w| u32::from_str_radix(w, 16).unwrap())
        .collect()
}

fn golden(case: &str, vs: &str, ps: &str, vs_hlsl: &str, ps_hlsl: &str, il: &str) {
    let vs = decode(&words(vs)).unwrap_or_else(|e| panic!("{case} VS: {e}"));
    let ps = decode(&words(ps)).unwrap_or_else(|e| panic!("{case} PS: {e}"));
    let t = translate_pair(&vs, &ps).unwrap_or_else(|e| panic!("{case}: {e}"));
    assert_eq!(t.vs_hlsl, vs_hlsl, "{case} VS HLSL");
    assert_eq!(t.ps_hlsl, ps_hlsl, "{case} PS HLSL");
    assert_eq!(t.layout, il, "{case} layout");
}

macro_rules! golden_case {
    ($test:ident, $name:literal) => {
        #[test]
        fn $test() {
            golden(
                $name,
                include_str!(concat!("goldens/", $name, ".vs.hex")),
                include_str!(concat!("goldens/", $name, ".ps.hex")),
                include_str!(concat!("goldens/", $name, ".vs.hlsl")),
                include_str!(concat!("goldens/", $name, ".ps.hlsl")),
                include_str!(concat!("goldens/", $name, ".il")),
            );
        }
    };
}

golden_case!(textured_pair_matches_the_prototype, "textured");
golden_case!(alu_families_match_the_prototype, "alu");
golden_case!(vertex_buffers_match_the_prototype, "buffers");

/// Translates one stage given as instruction words, returning the refusal if any.
fn refusal(stage: Stage, hex: &str) -> Option<String> {
    let insts = decode(&words(hex)).unwrap();
    Translator::new(stage).run(&insts).err().map(|e| e.0)
}

// Encodings from llvm-mc (gfx1030); each program ends in s_endpgm (bf810000).
#[test]
fn refuses_what_it_does_not_model() {
    // v_cmp_lt_f32_e32 vcc_lo, v1, v2: no rule for compares yet.
    assert!(
        refusal(Stage::Pixel, "7c020501 bf810000")
            .unwrap()
            .starts_with("instruction 'v_cmp_lt_f32_e32")
    );
    // v_add_f32_e64 v0, v1, v2 clamp: output modifiers are refused, not dropped.
    assert!(
        refusal(Stage::Pixel, "d5038000 02020501 bf810000")
            .unwrap()
            .starts_with("modifier in")
    );
    // v_mul_f32_e64 v0, v1, v2 mul:2
    assert!(
        refusal(Stage::Pixel, "d5080000 0a020501 bf810000")
            .unwrap()
            .starts_with("modifier in")
    );
    // s_load_dwordx8 s[8:15], s[4:5], 0x20: a texture from a descriptor table the model does not
    // know. (A 4-dword load from such a table is a sampler and is accepted.)
    assert!(
        refusal(Stage::Pixel, "f40c0202 fa000020 bf810000")
            .unwrap()
            .starts_with("descriptor load from")
    );
    assert_eq!(refusal(Stage::Pixel, "f4080002 fa000010 bf810000"), None);
    // s_swappc_b64 s[4:5], s[4:5] in a pixel shader.
    assert!(refusal(Stage::Pixel, "be842104 bf810000").is_some());
}

#[test]
fn a_pixel_shader_reading_an_attribute_the_vertex_shader_does_not_export_is_refused() {
    // VS: s_swappc_b64 s[4:5], s[4:5]; exp pos0, v4, v5, v6, v7 done; s_endpgm
    // PS: v_interp_mov_f32_e32 v2, p0, attr1.x; exp mrt0, v2, off, off, off done; s_endpgm
    let vs = decode(&words("be842104 f80008cf 07060504 bf810000")).unwrap();
    let ps = decode(&words("c80a0402 f8000801 00000002 bf810000")).unwrap();
    let err = translate_pair(&vs, &ps).unwrap_err();
    assert_eq!(err.0, "PS reads attr1 that the VS does not export");
}

#[test]
fn s_movk_sign_extends() {
    // s_movk_i32 s0, 0xffff; v_mov_b32_e32 v0, s0; exp mrt0, v0, off, off, off done; s_endpgm
    let insts = decode(&words("b000ffff 7e000200 f8000801 00000000 bf810000")).unwrap();
    let mut t = Translator::new(Stage::Pixel);
    t.run(&insts).unwrap();
    let (vs, params) = gfx10_translate::translate::build_vs(&{
        let mut v = Translator::new(Stage::Vertex);
        v.run(&decode(&words("be842104 f80008cf 07060504 bf810000")).unwrap())
            .unwrap();
        v
    })
    .unwrap();
    let ps = gfx10_translate::translate::build_ps(&t, &params).unwrap();
    assert!(vs.contains("o.pos"));
    assert!(ps.contains("s0 = 4294967295u;"), "{ps}");
}

/// The multiply-add family (not in the prototype). Encodings from llvm-mc (v_mac/v_mad/v_madak/
/// v_madmk for gfx1010, v_fmaak/v_fmamk for gfx1030); the expected HLSL follows the ISA's
/// definitions (D = S0*S1 + D; S0*S1 + S2; S0*S1 + K; S0*K + S1), written out here.
#[test]
fn multiply_add_family() {
    let cases = [
        (
            "3e000501",
            "v0 = asuint(mad(asfloat(v1), asfloat(v2), asfloat(v0)));",
        ),
        (
            "d51f0000 22020501",
            "v0 = asuint(mad(asfloat((asuint(-asfloat(v1)))), asfloat(v2), asfloat(v0)));",
        ),
        (
            "d5410000 040e0501",
            "v0 = asuint(mad(asfloat(v1), asfloat(v2), asfloat(v3)));",
        ),
        (
            "42000501 3f800000",
            "v0 = asuint(mad(asfloat(v1), asfloat(v2), asfloat(0x3f800000u)));",
        ),
        (
            "40000501 40000000",
            "v0 = asuint(mad(asfloat(v1), asfloat(0x40000000u), asfloat(v2)));",
        ),
        (
            "5a000501 3f800000",
            "v0 = asuint(mad(asfloat(v1), asfloat(v2), asfloat(0x3f800000u)));",
        ),
        (
            "58000501 40000000",
            "v0 = asuint(mad(asfloat(v1), asfloat(0x40000000u), asfloat(v2)));",
        ),
    ];
    // VS: s_swappc_b64 s[4:5], s[4:5]; exp pos0, v4, v5, v6, v7 done; s_endpgm
    let vs = decode(&words("be842104 f80008cf 07060504 bf810000")).unwrap();
    for (hex, line) in cases {
        // PS: <instruction>; exp mrt0, v0, off, off, off done; s_endpgm
        let ps = decode(&words(&format!("{hex} f8000801 00000000 bf810000"))).unwrap();
        let t = translate_pair(&vs, &ps).unwrap_or_else(|e| panic!("{hex}: {e}"));
        assert!(
            t.ps_hlsl.contains(&format!("    {line}\n")),
            "{hex}:\n{}",
            t.ps_hlsl
        );
    }
}

/// Extensions beyond the prototype: 32-lane execution-mask bookkeeping has no HLSL counterpart
/// (as the 64-lane form), and a compressed export with its second half disabled exports zeros
/// there. Encodings from llvm-mc (gfx1030, wave32).
#[test]
fn wave32_mask_bookkeeping_and_half_compressed_exports() {
    let vs = decode(&words("be842104 f80008cf 07060504 bf810000")).unwrap();
    // s_mov_b32 s94, exec_lo; s_wqm_b32 exec_lo, exec_lo; v_mov_b32_e32 v0, s2;
    // s_and_b32 exec_lo, exec_lo, s94; exp mrt0, v0, v0, off, off done compr vm; s_endpgm
    let ps = decode(&words(
        "bede037e befe097e 7e000202 877e5e7e f8001c03 00000000 bf810000",
    ))
    .unwrap();
    let t = translate_pair(&vs, &ps).unwrap_or_else(|e| panic!("{e}"));
    assert!(t.ps_hlsl.contains("    v0 = s2;\n"), "{}", t.ps_hlsl);
    assert!(
        t.ps_hlsl.contains(
            "float4 exp0_mrt0 = float4(f16tof32(v0 & 0xffffu), f16tof32(v0 >> 16), 0.0f, 0.0f);"
        ),
        "{}",
        t.ps_hlsl
    );
    assert!(
        !t.ps_hlsl.contains("s94 ="),
        "the mask copy must not be emitted:\n{}",
        t.ps_hlsl
    );
}

// ---------------------------------------------------------------------------
// Control flow (M3-D2). SOPP encoding: `(0x17F << 23) | (op << 16) | simm16`.
// `simm16` is a **signed dword offset from the instruction after the branch**,
// measured with `llvm-mc`: a branch at dword 2 targeting dword 0 encodes
// `simm16 = -3` (`BF82FFFD`).
// ---------------------------------------------------------------------------

fn sopp(op: u32, simm16: i32) -> u32 {
    (0x17F << 23) | (op << 16) | ((simm16 as u32) & 0xFFFF)
}

const S_BRANCH: u32 = 2;
const S_CBRANCH_SCC0: u32 = 4;
const S_CBRANCH_SCC1: u32 = 5;
const S_CBRANCH_VCCZ: u32 = 6;
const S_CBRANCH_VCCNZ: u32 = 7;
const S_CBRANCH_EXECZ: u32 = 8;
const S_CBRANCH_EXECNZ: u32 = 9;
const S_CBRANCH_CDBGSYS: u32 = 23;
const S_CBRANCH_CDBGUSER: u32 = 24;
const S_CBRANCH_CDBGSYS_OR_USER: u32 = 25;
const S_CBRANCH_CDBGSYS_AND_USER: u32 = 26;
const S_ENDPGM: u32 = 0xBF810000;
/// `s_bitcmp1_b32 s0, s1` (SOPC opcode 13).
const S_BITCMP1_B32: u32 = 0xBF0D0100;
/// `s_cmp_eq_u64 s0, s1` (SOPC opcode 18).
const S_CMP_EQ_U64: u32 = 0xBF120100;

/// `s_mov_b32 s0, 1` — encodings from `llvm-mc -arch=amdgcn -mcpu=gfx1030`.
const S_MOV_S0_1: u32 = 0xBE800381;
/// `s_mov_b32 s1, 2`.
const S_MOV_S1_2: u32 = 0xBE810382;
/// `s_cmp_lt_i32 s0, s1`.
const S_CMP_LT_S0_S1: u32 = 0xBF040100;
/// `exp mrt0, v0, off, off, off done` (PS export).
const EXP_MRT0_V0: [u32; 2] = [0xF8000801, 0x00000000];
/// `v_mov_b32_e32 v0, s0`.
const V_MOV_V0_S0: u32 = 0x7E000200;

fn ps_with(words: &[u32]) -> Result<String, String> {
    let insts = decode(words).map_err(|e| format!("decode: {e}"))?;
    let mut t = Translator::new(Stage::Pixel);
    t.run(&insts).map_err(|e| e.0)?;
    gfx10_translate::translate::build_ps(&t, &[]).map_err(|e| e.0)
}

/// Image instructions in the NSA (non-sequential address) encoding list the address VGPRs after
/// the first one byte each in an extra word, so the addresses need not be consecutive registers
/// (RDNA 2 ISA, MIMG NSA; fix adopted from upstream #778). A 2D sample's s,t come from v4, v7 —
/// not v[4:5], which is what a contiguous read would use. The texture provenance is inserted
/// directly, because the point of the test is the coordinates the translator reads.
#[test]
fn image_sample_reads_nsa_addresses() {
    // image_sample v3, [v4, v7], s[20:27], s[36:39] dmask:0x1 dim:SQ_RSRC_IMG_2D
    // exp mrt0, v3, off, off, off done; s_endpgm. Words from llvm-mc (gfx1030).
    let insts = decode(&words(
        "f080010a 01250304 00000007 f8000801 03000000 bf810000",
    ))
    .unwrap();
    assert_eq!(
        insts[0].to_string(),
        "image_sample v3, [v4, v7], s[20:27], s[36:39] dmask:0x1 dim:SQ_RSRC_IMG_2D"
    );
    let mut t = Translator::new(Stage::Pixel);
    t.sprov
        .insert(20, gfx10_translate::translate::Prov::Texture(0, 1));
    t.run(&insts).unwrap_or_else(|e| panic!("{e}"));
    let ps = gfx10_translate::translate::build_ps(&t, &[]).unwrap();
    assert!(
        ps.contains("tex1.Sample(smp0, float2(asfloat(v4), asfloat(v7)))"),
        "the coordinates are the registers the encoding lists:\n{ps}"
    );
    assert!(
        !ps.contains("asfloat(v5)"),
        "a contiguous read would have sampled v[4:5]:\n{ps}"
    );
}

/// A backward `s_branch` loop: `s_branch -3` at dword 2 targets dword 0.
/// **Before this change** it refused with `instruction 's_branch -3'`.
#[test]
fn a_backward_unconditional_branch_translates_to_a_state_machine() {
    let words = [
        S_MOV_S0_1,
        S_MOV_S1_2,
        sopp(S_BRANCH, -3),
        V_MOV_V0_S0,
        EXP_MRT0_V0[0],
        EXP_MRT0_V0[1],
        S_ENDPGM,
    ];
    let hlsl = ps_with(&words).expect("a backward s_branch now translates");
    assert!(hlsl.contains("uint pc = 0u;"), "{hlsl}");
    assert!(hlsl.contains("while (true) {"), "{hlsl}");
    assert!(hlsl.contains("switch (pc) {"), "{hlsl}");
    assert!(hlsl.contains("case 0u: {"), "{hlsl}");
    assert!(hlsl.contains("pc = 0u;"), "{hlsl}");
    assert!(hlsl.contains("continue;"), "{hlsl}");
    assert!(hlsl.contains("break;"), "{hlsl}");
    assert!(
        !hlsl.contains("uint scc = 0;"),
        "no condition is used: {hlsl}"
    );
}

/// `s_cbranch_scc0` after `s_cmp_lt_i32`: the compare sets `scc`, the branch
/// tests it. **Before** it refused with `instruction 's_cbranch_scc0 1'`.
#[test]
fn a_conditional_scc_branch_translates_the_compare_and_the_test() {
    let words = [
        S_MOV_S0_1,
        S_MOV_S1_2,
        S_CMP_LT_S0_S1,
        // dword 3: branch to dword 5 (skip one instruction).
        sopp(S_CBRANCH_SCC0, 1),
        V_MOV_V0_S0,
        EXP_MRT0_V0[0],
        EXP_MRT0_V0[1],
        S_ENDPGM,
    ];
    let hlsl = ps_with(&words).expect("an scc branch now translates");
    assert!(hlsl.contains("uint scc = 0;"), "{hlsl}");
    assert!(
        hlsl.contains("scc = (int)s0 < (int)s1 ? 1u : 0u;"),
        "{hlsl}"
    );
    assert!(hlsl.contains("if (scc == 0u) {"), "{hlsl}");
    assert!(hlsl.contains("switch (pc) {"), "{hlsl}");
    // The export is read **after** the `while`, so it must be declared before
    // the loop (a `case` scope does not outlive the `switch`), and the
    // end-of-program case must leave the `while`, not just the `switch`.
    assert!(
        hlsl.contains("float4 exp0_mrt0 = float4(0, 0, 0, 0);"),
        "the export must be hoisted ahead of the state machine: {hlsl}"
    );
    assert!(
        hlsl.contains("if (pc == 0xFFFFFFFFu) { break; }"),
        "the loop must exit on s_endpgm: {hlsl}"
    );
}

/// `s_cbranch_scc1` is the opposite test.
#[test]
fn an_scc1_branch_tests_scc_nonzero() {
    let words = [
        S_MOV_S0_1,
        S_MOV_S1_2,
        S_CMP_LT_S0_S1,
        sopp(S_CBRANCH_SCC1, 1),
        V_MOV_V0_S0,
        EXP_MRT0_V0[0],
        EXP_MRT0_V0[1],
        S_ENDPGM,
    ];
    let hlsl = ps_with(&words).expect("an scc1 branch now translates");
    assert!(hlsl.contains("if (scc != 0u) {"), "{hlsl}");
}

/// Per-lane masks (`vcc`, `exec`) are **not** lowered: a translated `if` would
/// take both paths for every lane. Each must refuse **by name**.
#[test]
fn per_lane_and_debug_branch_conditions_refuse_by_name() {
    // The reason phrase must name *why*, not just echo the instruction: the
    // pre-control-flow translator refused every branch with the generic
    // `instruction '...'`, which would satisfy a name-only check.
    let cases: &[(u32, &str, &str)] = &[
        (S_CBRANCH_VCCZ, "s_cbranch_vccz", "per-lane mask"),
        (S_CBRANCH_VCCNZ, "s_cbranch_vccnz", "per-lane mask"),
        (S_CBRANCH_EXECZ, "s_cbranch_execz", "per-lane mask"),
        (S_CBRANCH_EXECNZ, "s_cbranch_execnz", "per-lane mask"),
        (
            S_CBRANCH_CDBGSYS,
            "s_cbranch_cdbgsys",
            "debug-system condition",
        ),
        (
            S_CBRANCH_CDBGUSER,
            "s_cbranch_cdbguser",
            "debug-system condition",
        ),
        (
            S_CBRANCH_CDBGSYS_OR_USER,
            "s_cbranch_cdbgsys_or_user",
            "debug-system condition",
        ),
        (
            S_CBRANCH_CDBGSYS_AND_USER,
            "s_cbranch_cdbgsys_and_user",
            "debug-system condition",
        ),
    ];
    for &(op, name, reason) in cases {
        let words = [
            S_MOV_S0_1,
            sopp(op, 1),
            V_MOV_V0_S0,
            EXP_MRT0_V0[0],
            EXP_MRT0_V0[1],
            S_ENDPGM,
        ];
        let err = ps_with(&words).expect_err(&format!("{name} must refuse"));
        assert!(
            err.contains(name) && err.contains(reason),
            "{name}: the refusal must name the instruction and the reason \
             ('{reason}'), got: {err}"
        );
    }
}

/// A branch target that is not an instruction start is refused, not guessed.
#[test]
fn a_branch_to_a_non_instruction_start_is_refused() {
    let words = [
        S_MOV_S0_1,
        // dword 1: next = 2, simm16 = 100 -> dword 102, past the end.
        sopp(S_BRANCH, 100),
        V_MOV_V0_S0,
        EXP_MRT0_V0[0],
        EXP_MRT0_V0[1],
        S_ENDPGM,
    ];
    let err = ps_with(&words).expect_err("an out-of-range target must refuse");
    assert!(
        err.contains("branch target") && err.contains("not an instruction start"),
        "{err}"
    );
}

/// **Byte-identical** proof: a branch-free shader takes the linear path, so
/// its HLSL is exactly what the pre-control-flow translator produced. The
/// `alu` golden pair is branch-free and is compared verbatim.
#[test]
fn a_branch_free_shader_produces_byte_identical_hlsl() {
    let vs = decode(&words(include_str!("goldens/alu.vs.hex"))).expect("decode VS");
    let ps = decode(&words(include_str!("goldens/alu.ps.hex"))).expect("decode PS");
    let t = translate_pair(&vs, &ps).expect("translate the branch-free alu pair");
    assert_eq!(t.vs_hlsl, include_str!("goldens/alu.vs.hlsl"));
    assert_eq!(t.ps_hlsl, include_str!("goldens/alu.ps.hlsl"));
    assert_eq!(t.layout, include_str!("goldens/alu.il"));
    // No state-machine scaffolding may leak into a branch-free shader.
    assert!(!t.ps_hlsl.contains("switch (pc)"), "{}", t.ps_hlsl);
    assert!(!t.vs_hlsl.contains("switch (pc)"), "{}", t.vs_hlsl);
}

/// `s_bitcmp1_b32` and `s_cmp_eq_u64` write `scc` on hardware but are not
/// modelled, so a following `s_cbranch_scc*` would test a **stale** value.
/// Before this guard they translated silently; each must now refuse by name.
#[test]
fn scc_setters_that_are_unmodelled_refuse_by_name() {
    for (name, word) in [
        ("s_bitcmp1_b32", S_BITCMP1_B32),
        ("s_cmp_eq_u64", S_CMP_EQ_U64),
    ] {
        let words = [
            word,
            sopp(S_CBRANCH_SCC0, 1),
            V_MOV_V0_S0,
            EXP_MRT0_V0[0],
            EXP_MRT0_V0[1],
            S_ENDPGM,
        ];
        let err = ps_with(&words).expect_err("an unmodelled scc setter must refuse");
        assert!(
            err.contains(name),
            "the refusal must name '{name}', got: {err}"
        );
        assert!(
            err.contains("stale"),
            "the refusal must say why (a stale scc), got: {err}"
        );
    }
}

/// Two rules taken from upstream #715, both additive:
///   s_mul_hi_u32 s0, s1, s2           the high 32 bits of s1 * s2 (SOP2)
///   v_mov_b32_e32 v0, s0
///   v_fmac_f32_e64 v0, v1, v2         D = S0 * S1 + D (VOP3)
///   exp mrt0, v0, off, off, off done; s_endpgm
/// Encodings from llvm-mc (gfx1030). The expected HLSL follows each instruction's definition,
/// not the implementation.
#[test]
fn scalar_multiply_high_and_vop3_multiply_add() {
    let ps = ps_with(&words(
        "9a800201 7e000200 d52b0000 00020501 f8001801 00000000 bf810000",
    ))
    .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        ps.contains("s0 = (uint)(((uint64_t)s1 * (uint64_t)s2) >> 32);"),
        "{ps}"
    );
    assert!(
        ps.contains("v0 = asuint(mad(asfloat(v1), asfloat(v2), asfloat(v0)));"),
        "{ps}"
    );
}

/// Pixel shader outputs (RDNA 2 ISA, "EXP Fields": target 0-7 is MRT 0..7, 8 is Z, 9 the null
/// export with no data). Each color target exported becomes its SV_Target; a Z export with only
/// VSRC0 enabled becomes SV_Depth; a shader exporting only to the null target has no outputs.
/// Encodings from llvm-mc (gfx1030).
#[test]
fn pixel_outputs_follow_the_export_targets() {
    let ps = |hex: &str| {
        let insts = decode(&words(hex)).unwrap();
        let mut t = Translator::new(Stage::Pixel);
        t.run(&insts).unwrap_or_else(|e| panic!("{e}"));
        gfx10_translate::translate::build_ps(&t, &[])
    };
    // exp mrt0, v0, v0, v0, v0; exp mrt2, v1, v1, v1, v1 done vm
    let h = ps("f800000f 00000000 f800182f 01010101 bf810000").unwrap();
    assert!(
        h.contains("void main(float4 pos : SV_Position, out float4 bx_o0 : SV_Target0, out float4 bx_o2 : SV_Target2) {"),
        "{h}"
    );
    assert!(
        h.contains("bx_o0 = float4(exp0_mrt0.x, exp0_mrt0.y, exp0_mrt0.z, exp0_mrt0.w);"),
        "{h}"
    );
    assert!(
        h.contains("bx_o2 = float4(exp1_mrt2.x, exp1_mrt2.y, exp1_mrt2.z, exp1_mrt2.w);"),
        "{h}"
    );
    // exp mrtz, v0, off, off, off done vm
    let h = ps("f8001881 00000000 bf810000").unwrap();
    assert!(
        h.contains("void main(float4 pos : SV_Position, out float bx_depth : SV_Depth) {"),
        "{h}"
    );
    assert!(
        h.contains("float4 exp0_mrtz = float4(asfloat(v0), 0.0f, 0.0f, 0.0f);"),
        "{h}"
    );
    assert!(h.contains("bx_depth = exp0_mrtz.x;"), "{h}");
    // exp null, off, off, off, off done vm: a null-only shader has no outputs. (Upstream's
    // version of this case also sets exec with v_cmpx_lt_f32_e32 and expects a per-lane
    // `discard`; this fork's translator refuses per-lane compares, so it is not covered here.)
    let h = ps("f8001890 00000000 bf810000").unwrap();
    assert!(h.contains("void main(float4 pos : SV_Position) {"), "{h}");
    assert!(!h.contains("SV_Target"), "{h}");
    // A single mrt0 export keeps the plain form.
    let h = ps("f800180f 00000000 bf810000").unwrap();
    assert!(
        h.contains("float4 main(float4 pos : SV_Position) : SV_Target0 {"),
        "{h}"
    );
    // exp mrtz, v0, v1, off, off done vm: stencil is not translated.
    assert!(
        refusal(Stage::Pixel, "f8001883 00000100 bf810000")
            .unwrap()
            .contains("only a depth export to mrtz")
    );
}
/// Integer, conversion and lane instructions (#716). Encodings from llvm-mc (gfx1030); each
/// expected line follows the instruction's ISA definition.
#[test]
fn integer_conversion_and_lane_instructions() {
    // (instruction words, register moved to v0 before the export, expected line)
    let cases: &[(&str, &str, &str)] = &[
        ("81000201", "7e000200", "s0 = (s1 + s2);"),
        (
            "8300c201",
            "7e000200",
            "s0 = (uint)min((int)s1, (int)4294967294u);",
        ),
        (
            "7e000f01",
            "",
            "v0 = (isnan(asfloat(v1)) ? 0u : (asfloat(v1) >= 4294967296.0f ? 0xffffffffu : (uint)max(asfloat(v1), 0.0f)));",
        ),
        ("7e002301", "", "v0 = asuint((float)(v1 & 0xffu));"),
        ("7e002701", "", "v0 = asuint((float)((v1 >> 16) & 0xffu));"),
        ("7e005701", "", "v0 = asuint((1.0f / asfloat(v1)));"),
        ("d7460000 04090501", "", "v0 = ((v1 << (2u & 31u)) + v2);"),
        (
            "d5480000 02111101",
            "",
            "v0 = (((4u & 31u) == 0u) ? 0u : ((8u & 31u) + (4u & 31u) >= 32u ? (v1 >> (8u & 31u)) : ((v1 >> (8u & 31u)) & ((1u << (4u & 31u)) - 1u))));",
        ),
        ("d54a0000 040e0501", "", "v0 = ((v1 & v2) | (~v1 & v3));"),
        ("d76d0000 000e0501", "", "v0 = (v1 + v2 + s3);"),
        ("7e080501", "7e000204", "s4 = WaveReadLaneFirst(v1);"),
    ];
    let vs = decode(&words("be842104 f80008cf 07060504 bf810000")).unwrap();
    for (inst, mov, line) in cases {
        // PS: <instruction>; [v_mov_b32_e32 v0, sN]; exp mrt0, v0, off, off, off done; s_endpgm
        let ps = decode(&words(&format!("{inst} {mov} f8000801 00000000 bf810000"))).unwrap();
        let t = translate_pair(&vs, &ps).unwrap_or_else(|e| panic!("{inst}: {e}"));
        assert!(
            t.ps_hlsl.contains(&format!("    {line}\n")),
            "{inst}:\n{}",
            t.ps_hlsl
        );
    }
}

/// `v_fma_mix_f32` and the mix source selection (RDNA 2 ISA, VOP3P opcode 32: "Size and location
/// of S0, S1 and S2 controlled by OPSEL: 0=src[31:0], 1=src[31:0], 2=src[15:0], 3=src[31:16]",
/// with {op_sel_hi, op_sel} as the two bits, and "the NEG_HI field acts instead as an
/// absolute-value modifier"). Encodings from llvm-mc (gfx1030).
#[test]
fn fma_mix_selects_each_source_as_the_isa_says() {
    // v_fma_mix_f32 v0, s1, 1.0, -1.0 op_sel:[1,0,0] op_sel_hi:[1,0,0]: S0 = s1[31:16] as f16.
    let out = ps_with(&words("cc200800 0bcde401 f800180f 00000000 bf810000")).unwrap();
    assert!(
        out.contains("v0 = asuint(mad(f16tof32((s1 >> 16) & 0xffffu), asfloat(asuint(1.0f)), asfloat(asuint(-1.0f))));"),
        "{out}"
    );
    // v_fma_mix_f32 v0, -v1, |v2|, v3 op_sel:[0,0,1] op_sel_hi:[0,1,1].
    let out = ps_with(&words("cc206200 340e0501 f800180f 00000000 bf810000")).unwrap();
    assert!(
        out.contains("v0 = asuint(mad((-asfloat(v1)), abs(f16tof32(v2 & 0xffffu)), f16tof32((v3 >> 16) & 0xffffu)));"),
        "{out}"
    );
    // v_fma_mix_f32 v0, v1, v2, v3 clamp: the f32 result saturates.
    let out = ps_with(&words("cc208000 040e0501 f800180f 00000000 bf810000")).unwrap();
    assert!(
        out.contains("v0 = asuint(saturate(mad(asfloat(v1), asfloat(v2), asfloat(v3))));"),
        "{out}"
    );
    // v_fma_mixlo_f16 v0, v1, v2, v3 op_sel:[1,0,0], op_sel_hi clear: selection 1 is src[31:0].
    let out = ps_with(&words("cc210800 040e0501 f800180f 00000000 bf810000")).unwrap();
    assert!(
        out.contains(
            "v0 = (v0 & 0xffff0000u) | f32tof16(mad(asfloat(v1), asfloat(v2), asfloat(v3)));"
        ),
        "{out}"
    );
    // v_fma_mix_f32 v0, v1, 1.0, v2 op_sel_hi:[0,1,0]: an inline constant read as f16 is refused.
    let err = refusal(Stage::Pixel, "cc200000 1409e501 bf810000").unwrap();
    assert!(err.starts_with("an f16 constant"), "{err}");
}

/// `v_mad_u32_u24`, `v_mad_i32_i24` and `v_perm_b32` (RDNA 2 ISA VOP3 323, 322, 836): the
/// expressions each instruction becomes. Encodings from llvm-mc (gfx1030).
#[test]
fn twenty_four_bit_mads_and_byte_permute() {
    let h = ps_with(&words(
        "d744000a 04120702 d543000c 021e0702 d542000d 03fd0b02 00000064 f8000801 00000000 bf810000",
    ))
    .unwrap();
    for expected in [
        // v_perm_b32 v10, v2, v3, v4 lowers to the shared helper. Only the *shape* is
        // pinned here: which of S0/S1 owns selector bytes 0-3 is an open question
        // (see the v_perm_b32 entry in translate.rs), so asserting a byte-level
        // expectation would enshrine whichever reading this code happens to hold.
        "v10 = bx_perm(v2, v3, v4);",
        "uint bx_perm(uint hi, uint lo, uint s)",
        // The parts both readings agree on: selector 12 is 0x00 and 13 and above
        // are 0xff, and each selector byte picks its own result byte.
        "if (sel >= 13u) return 255u; if (sel == 12u) return 0u;",
        // v_mad_u32_u24 v12, v2, v3, 7: S0[23:0] * S1[23:0] + S2.
        "v12 = (((v2 & 0xffffffu) * (v3 & 0xffffffu)) + 7u);",
        // v_mad_i32_i24 v13, v2, 5, 0x64: the 24-bit sources sign-extended.
        "v13 = (uint)((((int)(v2 << 8u)) >> 8) * (((int)(5u << 8u)) >> 8) + (int)0x64u);",
    ] {
        assert!(h.contains(expected), "missing `{expected}` in:\n{h}");
    }
}
