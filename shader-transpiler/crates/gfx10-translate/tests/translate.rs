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
