//! Root signature layouts: a rooted translation declares resources at the title's own
//! registers, and an unrooted one is unchanged.
//!
//! The ABI rules are in `abi/include/bx_shader_bridge.h` (`bx_shader_root_layout_t`): root
//! arguments are packed 32-bit values in parameter order (a table pointer 1, a root CBV/SRV/UAV
//! 2, one per constant); value d is s(8 + d), or byte 4 * d of root data addressed through s0
//! and the low byte of s1. The programs below are our own assembly (llvm-mc, gfx1030), not
//! compiler output; the expected lines follow from those rules and each program's comments.

use gfx10_translate::decode::decode;
use gfx10_translate::translate::{Stage, Translator};
use gfx10_translate::{
    RootKind, RootLayout, RootParameter, Translation, translate_pair, translate_pair_rooted,
};

fn words(hex: &str) -> Vec<u32> {
    hex.split_whitespace()
        .map(|w| u32::from_str_radix(w, 16).unwrap())
        .collect()
}

fn p(kind: RootKind, values: u32, register: u32, space: u32) -> RootParameter {
    RootParameter {
        kind,
        values,
        register,
        space,
    }
}

/// A table, a root SRV at t3 space 2, two constants at b1 space 0, a root CBV at b2 space 1.
fn mixed_layout(memory_based: bool) -> RootLayout {
    RootLayout {
        parameters: vec![
            p(RootKind::Table, 0, 0, 0),
            p(RootKind::Srv, 0, 3, 2),
            p(RootKind::Constants, 2, 1, 0),
            p(RootKind::Cbv, 0, 2, 1),
        ],
        memory_based,
    }
}

/// v_mov_b32 v0, 1.0 ; exp mrt0 v0, v0, v0, v0 done vm ; s_endpgm
const FLAT_PS: &str = "7e0002f2 f800180f 00000000 bf810000";

fn flat_ps() -> Vec<gfx10_translate::Inst> {
    decode(&words(FLAT_PS)).expect("flat PS decodes")
}

fn rooted(vs_hex: &str, layout: &RootLayout) -> Result<Translation, String> {
    let vs = decode(&words(vs_hex)).expect("VS decodes");
    translate_pair_rooted(&vs, &flat_ps(), Some(layout)).map_err(|e| e.0)
}

/// Every line the test requires, or a failure that prints the whole HLSL for diagnosis.
fn assert_has(hlsl: &str, line: &str) {
    assert!(hlsl.contains(line), "missing `{line}` in\n{hlsl}");
}

// Root values: 0 table pointer (s8); 1, 2 SRV address (s9, s10); 3, 4 constants (s11, s12);
// 5, 6 CBV address (s13, s14).
//   s0 = s9 ; s1 = s10 | (16 << 16) ; s2 = -1 ; s3 = 0x11014fac      the SRV's descriptor, stride 16
//   buffer_load_dwordx4 v[0:3], v0, s[0:3], 0 idxen                   element v0 (the vertex index)
//   s4 = s13 ; s5 = s14 | (16 << 16) ; s6 = -1 ; s7 = 0x11014fac     the CBV's descriptor
//   s_buffer_load_dwordx4 s[4:7], s[4:7], 0x10                        its bytes 16..31
//   s9 = 0 ; s_load_dwordx4 s[16:19], s[8:9], 0x20                    entry 1 of the table
//   s_buffer_load_dwordx4 s[16:19], s[16:19], 0
//   v0 *= s11 ; v1 *= s12 ; v2 += s4 ; v3 += s16 ; exp pos0 ; s_endpgm
const REGISTER_FORM_VS: &str = "be800309 8801ff0a 00100000 be8203c1 be8303ff 11014fac e0382000 80000000 \
     be84030d 8805ff0e 00100000 be8603c1 be8703ff 11014fac f4280102 fa000010 be890380 f4080404 fa000020 f4280408 fa000000 \
     1000000b 1002020c 06040404 06060610 f80008cf 03020100 bf810000";

#[test]
fn root_layout_register_form() {
    let t = rooted(REGISTER_FORM_VS, &mixed_layout(false)).unwrap_or_else(|e| panic!("{e}"));
    let h = &t.vs_hlsl;
    // Each root parameter at the title's own register and space; the table in space 100.
    assert_has(h, "ByteAddressBuffer rootbuf1 : register(t3, space2);");
    assert_has(
        h,
        "cbuffer ROOTC2 : register(b1, space0) { uint rootc2_0; uint rootc2_1; };",
    );
    assert_has(
        h,
        "cbuffer ROOTCB3 : register(b2, space1) { uint4 rootcb3[4096]; };",
    );
    assert_has(
        h,
        "cbuffer CB1 : register(b1, space100) { uint4 cb1[4096]; };",
    );
    // The SRV read: element v0 of 16 bytes, and v0 on entry is the vertex index.
    assert_has(h, "uint vertex_id : SV_VertexID");
    assert_has(h, "uint v0 = vertex_id;");
    assert_has(h, "rootbuf1.Load((v0 * 16u + 0u) + 0u)");
    assert_has(h, "rootbuf1.Load((v0 * 16u + 0u) + 12u)");
    // The CBV read at byte 16, the constants in their registers, the table entry.
    assert_has(h, "s4 = rootcb3_word(((16u) >> 2) + 0u);");
    assert_has(h, "uint s11 = rootc2_0;");
    assert_has(h, "uint s12 = rootc2_1;");
    assert_has(h, "s16 = cb1_word(0);");
    // The table is entry 1 of root parameter 0's table, in space 100 — not a root descriptor.
    assert_eq!(t.layout, "USE CB 1\nUSE ROOT 1\nUSE ROOT 2\nUSE ROOT 3\n");
}

// The same parameters with the root data in memory:
//   s3 = s1 & 0xff ; s2 = s0                           the address of the root data
//   s_load_dwordx2 s[10:11], s[2:3], 0x4               values 1, 2: the SRV address
//   s_load_dwordx2 s[8:9], s[2:3], 0xc                 values 3, 4: the constants
//   s_load_dword s6, s[2:3], 0 ; s7 = 0                value 0: the table pointer
//   s0 = s10 ; s1 = s11 | (4 << 16) ; s2 = -1 ; s3 = 0x11014fac    the SRV's descriptor, stride 4
//   buffer_load_dword v0, v0, s[0:3], 0 idxen
//   s_load_dwordx4 s[16:19], s[6:7], 0x40              entry 2 of the table
//   s_buffer_load_dword s16, s[16:19], 0
//   v1 = s8 * v0 ; v2 = s9 * v0 ; v3 = s16 ; exp pos0 ; s_endpgm
const MEMORY_FORM_VS: &str = "8703ff01 000000ff be820300 f4040281 fa000004 f4040201 fa00000c f4000181 fa000000 \
     be870380 be80030a 8801ff0b 00040000 be8203c1 be8303ff 11014fac e0302000 80000000 f4080403 fa000040 f4200408 fa000000 \
     10020008 10040009 7e060210 f80008cf 03020100 bf810000";

#[test]
fn root_layout_memory_form() {
    let t = rooted(MEMORY_FORM_VS, &mixed_layout(true)).unwrap_or_else(|e| panic!("{e}"));
    let h = &t.vs_hlsl;
    assert_has(h, "ByteAddressBuffer rootbuf1 : register(t3, space2);");
    assert_has(
        h,
        "cbuffer ROOTC2 : register(b1, space0) { uint rootc2_0; uint rootc2_1; };",
    );
    assert_has(
        h,
        "cbuffer CB2 : register(b2, space100) { uint4 cb2[4096]; };",
    );
    // The constants are assigned where they are loaded, not on entry: s8 and s9 are ordinary
    // registers in this form.
    assert_has(h, "s8 = rootc2_0;");
    assert_has(h, "s9 = rootc2_1;");
    assert!(!h.contains("uint s8 = rootc2_0;"), "{h}");
    assert_has(h, "rootbuf1.Load((v0 * 4u + 0u) + 0u)");
    assert_has(h, "s16 = cb2_word(0);");
    assert_eq!(t.layout, "USE CB 2\nUSE ROOT 1\nUSE ROOT 2\n");
    // Read as the register form, the same code loads from s0 as from the vertex-buffer table
    // and is refused.
    assert!(rooted(MEMORY_FORM_VS, &mixed_layout(false)).is_err());
}

#[test]
fn root_buffer_byte_offsets_and_the_vertex_index() {
    // One root SRV at t5 (s8, s9), a byte-addressed buffer (stride 1):
    //   s0 = s8 ; s1 = s9 | (1 << 16) ; s2 = -1 ; s3 = 0x11014fac
    //   v1 = v0 + v0                                     v0 on entry: the vertex index
    //   buffer_load_dwordx3 v[1:3], v1, s[0:3], 8 offen offset:4
    //                                                    three dwords at byte v1 + 8 + 4: the
    //                                                    scalar offset operand and the immediate
    //   exp pos0, v1, v2, v3, v4 done ; s_endpgm
    let vs = "be800308 8801ff09 00010000 be8203c1 be8303ff 11014fac 4a020100 e03c1004 88000101 \
              7e0802f2 f80008cf 04030201 bf810000";
    let layout = RootLayout {
        parameters: vec![p(RootKind::Srv, 0, 5, 0)],
        memory_based: false,
    };
    let t = rooted(vs, &layout).unwrap_or_else(|e| panic!("{e}"));
    let h = &t.vs_hlsl;
    assert_has(h, "ByteAddressBuffer rootbuf0 : register(t5, space0);");
    assert_has(h, "VSOut main(uint vertex_id : SV_VertexID)");
    assert_has(h, "uint v0 = vertex_id;");
    assert_has(h, "v1 = v0 + v0;");
    assert_has(h, "rootbuf0.Load((v1 + 8u + 4u) + 0u)");
    assert_has(h, "rootbuf0.Load((v1 + 8u + 4u) + 8u)");
    assert_eq!(t.layout, "USE ROOT 0\n");
}

#[test]
fn root_uav_is_declared_at_the_title_register_and_space() {
    // One root UAV at u4 space 3, stride 4: s0 = s8; s1 = s9 | (4 << 16); s2 = -1;
    // s3 = 0x11014fac; buffer_load_dword v0, v0, s[0:3], 0 idxen; exp pos0; s_endpgm.
    let vs = "be800308 8801ff09 00040000 be8203c1 be8303ff 11014fac e0302000 80000000 \
              f80018cf 00000000 bf810000";
    let layout = RootLayout {
        parameters: vec![p(RootKind::Uav, 0, 4, 3)],
        memory_based: false,
    };
    let t = rooted(vs, &layout).unwrap_or_else(|e| panic!("{e}"));
    let h = &t.vs_hlsl;
    assert_has(h, "RWByteAddressBuffer rootbuf0 : register(u4, space3);");
    assert_has(h, "rootbuf0.Load((v0 * 4u + 0u) + 0u)");
    assert!(
        !h.contains("ByteAddressBuffer rootbuf0 : register(t"),
        "{h}"
    );
    assert_eq!(t.layout, "USE ROOT 0\n");
}

#[test]
fn root_constants_are_a_cbuffer_at_the_title_register() {
    // One constants parameter: two values at b3 space 4. v0 = s8; v1 = s9; exp mrt0; s_endpgm.
    let ps = "7e000208 7e020209 f8001803 00000100 bf810000";
    let layout = RootLayout {
        parameters: vec![p(RootKind::Constants, 2, 3, 4)],
        memory_based: false,
    };
    let vs = decode(&words("7e0002f2 f80018cf 00000000 bf810000")).unwrap();
    let ps = decode(&words(ps)).unwrap();
    let t = translate_pair_rooted(&vs, &ps, Some(&layout)).unwrap_or_else(|e| panic!("{e}"));
    let h = &t.ps_hlsl;
    assert_has(
        h,
        "cbuffer ROOTC0 : register(b3, space4) { uint rootc0_0; uint rootc0_1; };",
    );
    assert_has(h, "uint s8 = rootc0_0;");
    assert_has(h, "uint s9 = rootc0_1;");
    assert_eq!(t.layout, "USE ROOT 0\n");
}

#[test]
fn root_high_built_with_s_bitset1_is_recognised() {
    // One root SRV at t5 (s8, s9), stride 16 built with s_bitset1_b32 (bit 20):
    //   s0 = s8 ; s1 = s9 ; s_bitset1_b32 s1, 20 ; s2 = -1 ; s3 = 0x11014fac
    //   buffer_load_dword v0, v0, s[0:3], 0 idxen ; exp pos0 ; s_endpgm
    let vs = "be800308 be810309 be811d94 be8203c1 be8303ff 11014fac e0302000 80000000 \
              f80018cf 00000000 bf810000";
    let layout = RootLayout {
        parameters: vec![p(RootKind::Srv, 0, 5, 0)],
        memory_based: false,
    };
    let t = rooted(vs, &layout).unwrap_or_else(|e| panic!("{e}"));
    assert_has(&t.vs_hlsl, "rootbuf0.Load((v0 * 16u + 0u) + 0u)");
}

#[test]
fn a_table_parameter_resolves_to_its_own_space_in_the_layout() {
    // Two constants occupy values 0 and 1, so the table's single pointer value is value 2 (s10;
    // value 3 would be s11, the next parameter's, and the layout has none):
    //   s_load_dwordx4 s[16:19], s[10:11], 0x20     entry 1 of the table
    //   s_buffer_load_dwordx4 s[16:19], s[16:19], 0
    //   v0 = s16 ; exp mrt0 ; s_endpgm
    // The table is root parameter 1, so its entry 1 is register b1 of space 101 and is named
    // `cb1_1`; the layout line carries the parameter before the entry.
    let ps = "f4080405 fa000020 f4280408 fa000000 7e000210 f8001801 00000000 bf810000";
    let layout = RootLayout {
        parameters: vec![p(RootKind::Constants, 2, 5, 6), p(RootKind::Table, 0, 0, 0)],
        memory_based: false,
    };
    let vs = decode(&words("7e0002f2 f80018cf 00000000 bf810000")).unwrap();
    let ps = decode(&words(ps)).unwrap();
    let t = translate_pair_rooted(&vs, &ps, Some(&layout)).unwrap_or_else(|e| panic!("{e}"));
    // A table is not a root descriptor: its entry is a space-101 constant buffer, and no
    // `USE ROOT` line is emitted for the table parameter itself.
    assert_has(
        &t.ps_hlsl,
        "cbuffer CB1_1 : register(b1, space101) { uint4 cb1_1[4096]; };",
    );
    assert_has(&t.ps_hlsl, "s16 = cb1_1_word(0);");
    assert_eq!(t.layout, "USE CB 1 1\n");
}

#[test]
fn two_tables_with_colliding_entry_numbers_keep_their_own_space_and_name() {
    // Two table parameters (values 0 and 1, pointers s8 and s9). Entry 3 of each is byte 0x60:
    //   s_mov_b32 s10, s9 ; s_mov_b32 s11, 0     table 1's pointer in an aligned pair
    //   s_load_dwordx4 s[0:3], s[8:9], 0x60      entry 3 of table 0
    //   s_load_dwordx4 s[4:7], s[10:11], 0x60    entry 3 of table 1
    //   s_buffer_load_dword s16, s[0:3], 0x8     word 2 of table 0's entry
    //   s_buffer_load_dword s17, s[4:7], 0x8     word 2 of table 1's entry
    //   v0 = s16 ; v1 = s17 ; exp mrt0 ; s_endpgm
    // The entry number collides, but the space (`100 + parameter`) and the name do not: table 0
    // keeps the prototype's `cb3`/`USE CB 3`, table 1 is `cb1_3` in space 101 with
    // `USE CB 1 3`.
    let ps = "be8a0309 be8b0380 f4080004 fa000060 f4080105 fa000060 f4200400 fa000008 \
              f4200442 fa000008 7e000210 7e020211 f8001803 00000100 bf810000";
    let layout = RootLayout {
        parameters: vec![p(RootKind::Table, 0, 0, 0), p(RootKind::Table, 0, 0, 0)],
        memory_based: false,
    };
    let vs = decode(&words("7e0002f2 f80018cf 00000000 bf810000")).unwrap();
    let ps = decode(&words(ps)).unwrap();
    let t = translate_pair_rooted(&vs, &ps, Some(&layout)).unwrap_or_else(|e| panic!("{e}"));
    let h = &t.ps_hlsl;
    assert_has(
        h,
        "cbuffer CB3 : register(b3, space100) { uint4 cb3[4096]; };",
    );
    assert_has(
        h,
        "cbuffer CB1_3 : register(b3, space101) { uint4 cb1_3[4096]; };",
    );
    assert_has(h, "s16 = cb3_word(2);");
    assert_has(h, "s17 = cb1_3_word(2);");
    assert_eq!(t.layout, "USE CB 3\nUSE CB 1 3\n");
}

#[test]
fn an_indexed_root_buffer_load_without_a_known_stride_is_refused() {
    // No `s_or_b32`/`s_bitset1_b32` builds descriptor word 1, so the stride is unknown:
    //   s0 = s8 ; s1 = s9 ; s2 = -1 ; s3 = 0x11014fac
    //   buffer_load_dword v0, v0, s[0:3], 0 idxen ; exp pos0 ; s_endpgm
    let vs =
        "be800308 be810309 be8203c1 be8303ff 11014fac e0302000 80000000 f80018cf 00000000 bf810000";
    let layout = RootLayout {
        parameters: vec![p(RootKind::Srv, 0, 0, 0)],
        memory_based: false,
    };
    let err = rooted(vs, &layout).expect_err("an unknown stride must not be guessed");
    assert!(
        err.contains("stride") && err.contains("not known"),
        "the refusal must say why, got: {err}"
    );
}

#[test]
fn a_shader_reading_root_data_the_layout_does_not_describe_is_refused() {
    // A signature of one table does not describe s9 (root value 1): REGISTER_FORM_VS reads it.
    let short = RootLayout {
        parameters: vec![p(RootKind::Table, 0, 0, 0)],
        memory_based: false,
    };
    let err = rooted(REGISTER_FORM_VS, &short).expect_err("root value 1 is outside the signature");
    assert!(
        err.contains("beyond the root signature") && err.contains("s9"),
        "the refusal must name the register and why, got: {err}"
    );

    // A rooted value the layout calls a root SRV is not a table: a descriptor load from it is
    // refused by name rather than read as a table pointer.
    // s_load_dwordx8 s[16:23], s[8:9], 0x20 ; exp mrt0, v0, off, off, off done vm ; s_endpgm.
    let ps = decode(&words("f40c0404 fa000020 f8000801 00000000 bf810000")).unwrap();
    let vs = decode(&words("be842104 f80008cf 07060504 bf810000")).unwrap();
    let srv = RootLayout {
        parameters: vec![p(RootKind::Srv, 0, 0, 0)],
        memory_based: false,
    };
    let err = translate_pair_rooted(&vs, &ps, Some(&srv)).expect_err("not a table");
    assert!(
        err.0.contains("which is not a table") && err.0.contains("root parameter 0"),
        "the refusal must say what the value is, got: {}",
        err.0
    );
}

#[test]
fn a_root_value_copied_beyond_the_layout_is_refused() {
    // s_mov_b64 s[12:13], s[8:9] copies the table pointer's root value into registers the layout
    // does not describe; reading s12 there would be root data the caller never gave. Encodings
    // from llvm-mc (gfx1030).
    let ps = words("be8c0408 8002810c bf810000");
    let layout = RootLayout {
        parameters: vec![p(RootKind::Table, 0, 0, 0)],
        ..RootLayout::default()
    };
    let insts = decode(&ps).unwrap();
    let mut t = Translator::with_root(Stage::Pixel, layout);
    let reason = t
        .run(&insts)
        .expect_err("a root value copied beyond the layout must be refused")
        .0;
    assert!(
        reason.contains("s12") && reason.contains("would hold root value 4"),
        "the refusal names the register and the value: {reason}"
    );
}

#[test]
fn a_root_parameter_inside_a_table_space_is_refused() {
    // Table 1's entries live in space 101, so a root CBV the title declares at b0, space101 would
    // bind the same register as entry 0 of that table; DXC would reject the shader, so the layout
    // is refused instead of producing one.
    let layout = RootLayout {
        parameters: vec![
            p(RootKind::Table, 0, 0, 0),
            p(RootKind::Table, 0, 0, 0),
            p(RootKind::Cbv, 0, 0, 101),
        ],
        ..RootLayout::default()
    };
    let reason = layout
        .collision_refusal()
        .expect("a root parameter inside a table's space must be refused");
    assert!(
        reason.contains("root parameter 2") && reason.contains("space 101"),
        "the refusal names the parameter and the space: {reason}"
    );
    // A layout with no such overlap is accepted.
    let fine = RootLayout {
        parameters: vec![p(RootKind::Table, 0, 0, 0), p(RootKind::Cbv, 0, 0, 5)],
        ..RootLayout::default()
    };
    assert!(fine.collision_refusal().is_none());
}

#[test]
fn without_a_layout_nothing_changes() {
    // The three golden pairs were generated before the root model existed; translating them
    // unrooted must still reproduce every byte of their HLSL and layout.
    let cases: [(&str, &str, &str, &str, &str, &str); 3] = [
        (
            "textured",
            include_str!("goldens/textured.vs.hex"),
            include_str!("goldens/textured.ps.hex"),
            include_str!("goldens/textured.vs.hlsl"),
            include_str!("goldens/textured.ps.hlsl"),
            include_str!("goldens/textured.il"),
        ),
        (
            "alu",
            include_str!("goldens/alu.vs.hex"),
            include_str!("goldens/alu.ps.hex"),
            include_str!("goldens/alu.vs.hlsl"),
            include_str!("goldens/alu.ps.hlsl"),
            include_str!("goldens/alu.il"),
        ),
        (
            "buffers",
            include_str!("goldens/buffers.vs.hex"),
            include_str!("goldens/buffers.ps.hex"),
            include_str!("goldens/buffers.vs.hlsl"),
            include_str!("goldens/buffers.ps.hlsl"),
            include_str!("goldens/buffers.il"),
        ),
    ];
    for (case, vs, ps, vs_hlsl, ps_hlsl, il) in cases {
        let vs = decode(&words(vs)).unwrap();
        let ps = decode(&words(ps)).unwrap();
        let t = translate_pair(&vs, &ps).unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(t.vs_hlsl, vs_hlsl, "{case} VS HLSL");
        assert_eq!(t.ps_hlsl, ps_hlsl, "{case} PS HLSL");
        assert_eq!(t.layout, il, "{case} layout");
        // An explicit `None` is the same translation as the unrooted entry point.
        let u = translate_pair_rooted(&vs, &ps, None).unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(u, t, "{case}: an unrooted translation must not change");
    }
    // And a root-shaped shader still refuses without a layout: its descriptors do not resolve.
    let vs = decode(&words(REGISTER_FORM_VS)).unwrap();
    assert!(
        translate_pair(&vs, &flat_ps()).is_err(),
        "without a layout every parameter is a table, and this shader is refused"
    );
}

#[test]
fn a_root_register_beyond_the_layout_is_refused_even_outside_a_descriptor() {
    // s_mov_b32 s0, s20 reads root value 12, which a one-constant signature does not describe.
    // s_mov_b32 s0, s20 ; v_mov_b32_e32 v0, s0 ; exp mrt0, v0, off, off, off done vm ; s_endpgm
    let ps = decode(&words("be800314 7e000200 f8001801 00000000 bf810000")).unwrap();
    let vs = decode(&words("7e0002f2 f80018cf 00000000 bf810000")).unwrap();
    let layout = RootLayout {
        parameters: vec![p(RootKind::Constants, 1, 0, 0)],
        memory_based: false,
    };
    let err = translate_pair_rooted(&vs, &ps, Some(&layout)).expect_err("s20 is outside");
    assert!(
        err.0.contains("root value 12") && err.0.contains("beyond the root signature"),
        "{err}"
    );
}

#[test]
fn a_rooted_read_inside_a_control_flow_case_is_a_plain_assignment() {
    // One root CBV at b0 space 0, stride 4, read inside a backward branch loop:
    //   s0 = s8 ; s1 = s9 | (4 << 16) ; s2 = -1 ; s3 = 0x11014fac
    //   L0: s_buffer_load_dword s5, s[0:3], 0x10 ; s_branch L0
    //   v0 = s5 ; exp mrt0 ; s_endpgm
    // The state machine emits `s5 = rootcb0_word(...)` inside a `case`; s5 is declared before
    // the loop, so the root model does not add a declaration the case scope would lose.
    let ps = "be800308 8801ff09 00040000 be8203c1 be8303ff 11014fac f4200140 fa000010 bf82fffd \
              7e000205 f8001801 00000000 bf810000";
    let vs = decode(&words("7e0002f2 f80018cf 00000000 bf810000")).unwrap();
    let ps = decode(&words(ps)).unwrap();
    let layout = RootLayout {
        parameters: vec![p(RootKind::Cbv, 0, 0, 0)],
        memory_based: false,
    };
    let t = translate_pair_rooted(&vs, &ps, Some(&layout)).unwrap_or_else(|e| panic!("{e}"));
    let h = &t.ps_hlsl;
    assert_has(h, "switch (pc) {");
    assert_has(h, "uint s5 = 0;");
    assert_has(h, "s5 = rootcb0_word(((16u) >> 2) + 0u);");
    assert_has(
        h,
        "cbuffer ROOTCB0 : register(b0, space0) { uint4 rootcb0[4096]; };",
    );
    assert_eq!(t.layout, "USE ROOT 0\n");
}
