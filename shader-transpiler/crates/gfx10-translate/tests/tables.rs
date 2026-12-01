//! Descriptor tables of every root parameter, on the path without a root layout.
//!
//! Without a layout the model is upstream #715's: `s(8 + k)` is root parameter `k`'s table
//! pointer, so `s8` is table 0 and `s9` is table 1. Entry `entry` of table `table` is register
//! `entry` of space `100 + table`: table 0 keeps the prototype's names (`cb<entry>`,
//! `tex<entry>`) and one-number layout lines, which `tests/goldens/` pins byte-for-byte for the
//! whole HLSL and `.il` output; the others are `cb<table>_<entry>` / `tex<table>_<entry>` with
//! `USE CB <table> <entry>` / `USE TEX <table> <entry>`.
//!
//! The programs are our own assembly (llvm-mc, gfx1030), not compiler output; the expected lines
//! follow from each program's comments.

use gfx10_translate::decode::decode;
use gfx10_translate::translate::translate_pair;

fn words(hex: &str) -> Vec<u32> {
    hex.split_whitespace()
        .map(|w| u32::from_str_radix(w, 16).unwrap())
        .collect()
}

fn pair(vs_hex: &str, ps_hex: &str) -> gfx10_translate::Translation {
    let vs = decode(&words(vs_hex)).unwrap_or_else(|e| panic!("VS: {e}"));
    let ps = decode(&words(ps_hex)).unwrap_or_else(|e| panic!("PS: {e}"));
    translate_pair(&vs, &ps).unwrap_or_else(|e| panic!("{e}"))
}

fn assert_has(hlsl: &str, line: &str) {
    assert!(hlsl.contains(line), "missing `{line}` in\n{hlsl}");
}

/// Descriptor tables of further root parameters (upstream #715): s9 is root parameter 1's table
/// pointer, read through `s_mov_b32 s10, s9; s_mov_b32 s11, 0`. Its entry 2 (byte 0x40, 32-byte
/// entries) is a constant buffer in register space 101; a constant-buffer load with a register
/// offset is an indexed read. Encodings from llvm-mc (gfx1030).
#[test]
fn root_parameter_tables_and_register_offsets() {
    let vs = "be842104 f80008cf 07060504 bf810000";
    // s_mov_b32 s10, s9; s_mov_b32 s11, 0; s_load_dwordx4 s[0:3], s[10:11], 0x40;
    // s_buffer_load_dword s4, s[0:3], 0x8; s_buffer_load_dword s5, s[0:3], s6;
    // v_mov_b32_e32 v0, s4; v_mov_b32_e32 v1, s5; exp mrt0, v0, v1, off, off done; s_endpgm
    let ps = "be8a0309 be8b0380 f4080005 fa000040 f4200100 fa000008 f4200140 0c000000 \
              7e000204 7e020205 f8000803 00000100 bf810000";
    let t = pair(vs, ps);
    assert_has(
        &t.ps_hlsl,
        "cbuffer CB1_2 : register(b2, space101) { uint4 cb1_2[4096]; };",
    );
    assert_has(&t.ps_hlsl, "s4 = cb1_2_word(2);");
    assert_has(&t.ps_hlsl, "s5 = cb1_2_word((s6 >> 2) + 0u);");
    assert_eq!(t.layout, "FETCH 1\nUSE CB 1 2\n");
}

/// Two tables whose entries have the same number (2): table 0's entry is register b2 of space
/// 100 and keeps the prototype's `cb2`/`USE CB 2`; table 1's is register b2 of space 101, named
/// `cb1_2`, with `USE CB 1 2`. Neither the HLSL name, the register space nor the layout line can
/// collide. s8 and s9 are the two table pointers on the unrooted path.
#[test]
fn two_tables_with_colliding_entry_numbers_keep_their_own_space_and_name() {
    //   s_mov_b32 s10, s9 ; s_mov_b32 s11, 0
    //   s_load_dwordx4 s[0:3], s[8:9], 0x40       entry 2 of table 0
    //   s_load_dwordx4 s[4:7], s[10:11], 0x40     entry 2 of table 1
    //   s_buffer_load_dword s16, s[0:3], 0x8      word 2 of table 0's entry
    //   s_buffer_load_dword s17, s[4:7], 0x8      word 2 of table 1's entry
    //   v0 = s16 ; v1 = s17 ; exp mrt0 ; s_endpgm
    let ps = "be8a0309 be8b0380 f4080004 fa000040 f4080105 fa000040 f4200400 fa000008 \
              f4200442 fa000008 7e000210 7e020211 f8001803 00000100 bf810000";
    let t = pair("7e0002f2 f80018cf 00000000 bf810000", ps);
    let h = &t.ps_hlsl;
    assert_has(
        h,
        "cbuffer CB2 : register(b2, space100) { uint4 cb2[4096]; };",
    );
    assert_has(
        h,
        "cbuffer CB1_2 : register(b2, space101) { uint4 cb1_2[4096]; };",
    );
    assert_has(h, "s16 = cb2_word(2);");
    assert_has(h, "s17 = cb1_2_word(2);");
    assert_eq!(t.layout, "USE CB 2\nUSE CB 1 2\n");
}

/// A texture descriptor has the same per-table form as a constant buffer: entry 1 of table 1 is
/// an 8-dword T# loaded from `s[10:11]`, declared as `tex1_1` at register t1 of space 101. The
/// sampler stays the prototype's `smp0` in space 100.
#[test]
fn a_texture_from_a_further_table_is_declared_in_its_own_space() {
    //   s_mov_b32 s10, s9 ; s_mov_b32 s11, 0
    //   s_load_dwordx8 s[0:7], s[10:11], 0x20      entry 1 of table 1
    //   image_sample v0, v[1:2], s[0:7], s[12:15] dmask:1 dim:2D
    //   exp mrt0, v0, off, off, off done; s_endpgm
    let ps = "be8a0309 be8b0380 f40c0005 fa000020 f0800108 00600001 f8001801 00000000 bf810000";
    let t = pair("7e0002f2 f80018cf 00000000 bf810000", ps);
    assert_has(
        &t.ps_hlsl,
        "Texture2D<float4> tex1_1 : register(t1, space101);",
    );
    assert_has(
        &t.ps_hlsl,
        "tex1_1.Sample(smp0, float2(asfloat(v1), asfloat(v2)))",
    );
    assert_has(&t.ps_hlsl, "SamplerState smp0 : register(s0, space100);");
    assert_eq!(t.layout, "USE TEX 1 1\n");
}
