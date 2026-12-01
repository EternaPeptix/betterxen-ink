//! The compute lane: one UAV path from GFX10.3 instructions to HLSL.
//!
//! These are **text-level** checks against the rules `translate` documents, so they show that the
//! translator emits what it says it emits — **not** that the HLSL compiles (no DXC runs on this
//! host) or that a GPU run produces the same values. Every fixture is the public LLVM assembler's
//! own encoding, checked both ways: `llvm-mc -arch=amdgcn -mcpu=gfx1030 -show-encoding` of the
//! mnemonic gives these bytes (little-endian), and `llvm-mc --disassemble` of these bytes gives the
//! mnemonic back.
//!
//! Each program ends in `s_endpgm` (`bf810000`), as every stage's code does.

use gfx10_translate::{GroupSize, Translation, translate_compute_blobs};

fn words(hex: &str) -> Vec<u32> {
    hex.split_whitespace()
        .map(|w| u32::from_str_radix(w, 16).unwrap())
        .collect()
}

fn translate_with(hex: &str, group: GroupSize) -> Translation {
    // `code_words` takes a bare code blob, so the little-endian instruction words are the container.
    let blob: Vec<u8> = words(hex).iter().flat_map(|w| w.to_le_bytes()).collect();
    translate_compute_blobs(&blob, group).unwrap_or_else(|e| panic!("{hex}: {e}"))
}

/// Translates at the default 8x8x1 group.
fn translate(hex: &str) -> Translation {
    translate_with(hex, GroupSize { x: 8, y: 8, z: 1 })
}

/// The refusal reason for a program, which must be refused.
fn refusal_with(hex: &str, group: GroupSize) -> String {
    let blob: Vec<u8> = words(hex).iter().flat_map(|w| w.to_le_bytes()).collect();
    match translate_compute_blobs(&blob, group) {
        Ok(t) => panic!("{hex} was translated:\n{}", t.ps_hlsl),
        Err(e) => e.0,
    }
}

fn refusal(hex: &str) -> String {
    refusal_with(hex, GroupSize { x: 8, y: 8, z: 1 })
}

/// `buffer_store_dword v1, v0, s[0:3], 0 idxen`: store v1 at the byte address in v0.
const STORE_DWORD: &str = "e0702000 80000100";
/// `buffer_load_dword v4, v5, s[0:3], 0 idxen`: load the dword at v5 into v4.
const LOAD_DWORD: &str = "e0302000 80000405";

#[test]
fn a_store_then_a_load_translates_end_to_end() {
    let t = translate(&format!("{STORE_DWORD} {LOAD_DWORD} bf810000"));
    assert_eq!(
        t.layout, "USE UAV 0\n",
        "the UAV slot becomes a layout line"
    );
    assert_eq!(t.vs_hlsl, "", "a compute shader has no vertex stage");
    assert_eq!(
        t.ps_hlsl,
        concat!(
            "RWByteAddressBuffer bx_uav0 : register(u0, space100);\n",
            "[numthreads(8, 8, 1)]\n",
            "void main(uint3 bx_tid : SV_DispatchThreadID) {\n",
            "    uint v0 = 0;\n",
            "    uint v1 = 0;\n",
            "    uint v4 = 0;\n",
            "    uint v5 = 0;\n",
            "    bx_uav0.Store(v0 + 0u, v1);\n",
            "    v4 = bx_uav0.Load(v5);\n",
            "}\n",
        )
    );
}

#[test]
fn wide_stores_tap_one_register_per_dword() {
    // buffer_store_dwordx2 v[2:3], v0, s[0:3], 0 idxen
    // buffer_store_dwordx4 v[4:7], v0, s[0:3], 0 idxen
    let t = translate("e0742000 80000200 e0782000 80000400 bf810000");
    let stores: Vec<&str> = t.ps_hlsl.lines().filter(|l| l.contains("Store(")).collect();
    assert_eq!(
        stores,
        [
            "    bx_uav0.Store(v0 + 0u, v2);",
            "    bx_uav0.Store(v0 + 4u, v3);",
            "    bx_uav0.Store(v0 + 0u, v4);",
            "    bx_uav0.Store(v0 + 4u, v5);",
            "    bx_uav0.Store(v0 + 8u, v6);",
            "    bx_uav0.Store(v0 + 12u, v7);",
        ],
        "x2 taps two registers four bytes apart, x4 taps four"
    );
}

#[test]
fn a_constant_offset_is_folded_into_the_address() {
    // Both places a constant address bias lives, and they are different fields:
    // `buffer_store_dword v1, v0, s[0:3], 0 idxen offset:8` carries 8 in the 12-bit
    // `offset` field of word 0, while `buffer_store_dword v1, v0, s[0:3], 8 idxen` carries
    // it as the inline-constant `soffset` in byte 7. Each must reach the address.
    for (hex, source) in [
        ("e0702008 80000100", "offset:8"),
        ("e0702000 88000100", "inline soffset 8"),
    ] {
        let t = translate(&format!("{hex} bf810000"));
        assert!(
            t.ps_hlsl
                .contains("    bx_uav0.Store((v0 + 8u) + 0u, v1);\n"),
            "the constant bias ({source}) joins the address:\n{}",
            t.ps_hlsl
        );
    }
}

#[test]
fn a_texture_pair_translates_to_one_texture2d() {
    // image_store v[2:5], v[0:1], s[0:7] dmask:0xf dim:SQ_RSRC_IMG_2D
    // image_load  v[2:5], v[0:1], s[0:7] dmask:0xf dim:SQ_RSRC_IMG_2D
    let t = translate("f0200f08 00000200 f0000f08 00000200 bf810000");
    assert_eq!(t.layout, "USE UAV 0\n");
    assert!(
        t.ps_hlsl
            .contains("RWTexture2D<float4> bx_uav0 : register(u0, space100);\n"),
        "an image descriptor declares a 2D texture, not a byte-address buffer:\n{}",
        t.ps_hlsl
    );
    assert!(
        t.ps_hlsl.contains(
            "    bx_uav0[uint2(v0, v1)] = float4(asfloat(v2), asfloat(v3), asfloat(v4), asfloat(v5));\n"
        ),
        "the store writes the x,y address pair as one float4 texel:\n{}",
        t.ps_hlsl
    );
    assert!(
        t.ps_hlsl
            .contains("    float4 bx_img0 = bx_uav0[uint2(v0, v1)];\n")
            && t.ps_hlsl.contains("    v2 = asuint(bx_img0.x);\n")
            && t.ps_hlsl.contains("    v5 = asuint(bx_img0.w);\n"),
        "the load reads one texel and unpacks its four dwords:\n{}",
        t.ps_hlsl
    );
}

#[test]
fn one_descriptor_cannot_be_both_a_buffer_and_a_texture() {
    // The same s[0:7] as a byte-address store and then as a 2D image store.
    let reason = refusal(&format!("{STORE_DWORD} f0200f08 00000200 bf810000"));
    assert!(
        reason.starts_with("descriptor s0 is used as ByteAddress elsewhere"),
        "a slot reached both ways is refused, not guessed: {reason}"
    );
}

#[test]
fn the_group_size_becomes_the_numthreads_attribute() {
    let small = translate_with("bf810000", GroupSize { x: 8, y: 8, z: 1 });
    let other = translate_with("bf810000", GroupSize { x: 16, y: 16, z: 1 });
    let wide = translate_with(
        "bf810000",
        GroupSize {
            x: 1024,
            y: 1,
            z: 1,
        },
    );
    assert_eq!(
        small.ps_hlsl,
        concat!(
            "[numthreads(8, 8, 1)]\n",
            "void main(uint3 bx_tid : SV_DispatchThreadID) {\n",
            "}\n",
        )
    );
    assert_eq!(
        other.ps_hlsl,
        "[numthreads(16, 16, 1)]\nvoid main(uint3 bx_tid : SV_DispatchThreadID) {\n}\n"
    );
    assert!(
        wide.ps_hlsl.starts_with("[numthreads(1024, 1, 1)]\n"),
        "1024 threads is the limit and is allowed: {}",
        wide.ps_hlsl
    );
    assert_ne!(
        small.ps_hlsl, other.ps_hlsl,
        "a different group size must not produce the same output"
    );
}

#[test]
fn a_group_size_outside_the_numthreads_rules_is_refused() {
    let zero = refusal_with("bf810000", GroupSize { x: 0, y: 8, z: 1 });
    assert!(
        zero.contains("has a zero dimension") && zero.contains("(0, 8, 1)"),
        "a zero dimension is refused by name: {zero}"
    );
    let too_many = refusal_with(
        "bf810000",
        GroupSize {
            x: 2048,
            y: 1,
            z: 1,
        },
    );
    assert!(
        too_many.contains("is 2048 threads, above the 1024-thread numthreads limit"),
        "the >1024 refusal states the total: {too_many}"
    );
    let product = refusal_with(
        "bf810000",
        GroupSize {
            x: 1024,
            y: 1,
            z: 2,
        },
    );
    assert!(
        product.contains("is 2048 threads"),
        "the limit is on the product, not one dimension: {product}"
    );
    assert_ne!(
        zero, too_many,
        "the two refusals must read differently, so a caller can tell them apart"
    );
}

#[test]
fn refuses_the_memory_instructions_it_does_not_model() {
    // ds_write_b32 v0, v1: LDS ordering and shared-memory layout are not modelled.
    assert_eq!(
        refusal("d8340000 00000100 bf810000"),
        "instruction 'ds_write_b32 v0, v1'"
    );
    // s_barrier: the model has no group-wide ordering.
    assert_eq!(refusal("bf8a0000 bf810000"), "instruction 's_barrier'");
    // global_load_dword: an unmodelled address space.
    assert!(
        refusal("dc308000 017d0000 bf810000").starts_with("instruction 'global_load_dword"),
        "a global access is refused by name"
    );
    // buffer_atomic_add: atomics have no modelled host counterpart.
    assert!(
        refusal("e0c82000 80000100 bf810000").starts_with("instruction 'buffer_atomic_add"),
        "a buffer atomic is refused by name"
    );
    // buffer_store_dword v1, v0, s[4:7], 0 idxen: a descriptor that is not the seeded UAV slot.
    assert_eq!(
        refusal("e0702000 80010100 bf810000"),
        "descriptor s4 in 'buffer_store_dword v1, v0, s[4:7], 0 idxen' does not resolve to a writable resource"
    );
}

#[test]
fn refuses_a_tfe_load_instead_of_leaving_its_status_vgpr_at_zero() {
    // buffer_load_dword v[4:5], v6, s[0:3], 0 idxen tfe: the second destination is the
    // bounds/cache status, which the model has no register for.
    assert_eq!(
        refusal("e0302000 80800406 bf810000"),
        "tfe in 'buffer_load_dword v[4:5], v6, s[0:3], 0 idxen tfe'"
    );
}

#[test]
fn refuses_vertex_and_pixel_shapes_in_a_compute_shader() {
    // tbuffer_load_format_xyzw v[0:3], v4, s[0:3], 0 format:[BUF_FMT_8_8_8_8_UNORM] idxen,
    // after s_load_dwordx4 s[0:3], s[8:9], 0x0 — without the compute guard this translated as a
    // 16-byte cbuffer read of a 4-byte typed texture-buffer fetch.
    let tbuffer = refusal("f4080004 fa000000 e9c32000 80000004 bf810000");
    assert!(
        tbuffer.starts_with("instruction 'tbuffer_load_format_xyzw"),
        "a tbuffer fetch is refused by name in a compute shader: {tbuffer}"
    );
    // exp mrt0 v0, v1, v2, v3: a render-target export.
    assert_eq!(
        refusal("f800000f 03020100 bf810000"),
        "instruction 'exp mrt0, v0, v1, v2, v3'"
    );
    // v_interp_p2_f32_e32 v2, v0, attr0.x: reads an attribute the compute entry point has not got.
    assert_eq!(
        refusal("c8090000 bf810000"),
        "instruction 'v_interp_p2_f32_e32 v2, v0, attr0.x'"
    );
}

#[test]
fn refuses_the_console_thread_id_sequence_it_cannot_map() {
    // v_mbcnt_lo_u32_b32 v2, -1, 0: the lane id `bx_tid` is not mapped from, so a kernel that
    // derives its address from the console thread id refuses rather than writing address 0.
    let reason = refusal("d7650002 000100c1 bf810000");
    assert!(
        reason.starts_with("instruction 'v_mbcnt_lo_u32_b32"),
        "the thread-id sequence is refused by name: {reason}"
    );
}

#[test]
fn a_wide_buffer_load_is_refused_by_name() {
    // buffer_load_dwordx2 v[4:5], v5, s[0:3], 0 idxen: only the single-dword load is modelled.
    assert_eq!(
        refusal("e0342000 80000405 bf810000"),
        "instruction 'buffer_load_dwordx2 v[4:5], v5, s[0:3], 0 idxen'"
    );
}

/// A synthetic 64-lane inclusive sum — the DPP row scans and `v_readlane` row totals that
/// `tests/wave.rs` recognises as `Reduction(AddU)` — followed by
/// `buffer_store_dword v1, v7, s[0:3], 0 idxen` and `s_endpgm`. Every word comes from
/// `llvm-mc -arch=amdgcn -mcpu=gfx1030 -show-encoding`; `tests/wave.rs` quotes the assembly.
const WAVE_SUM_THEN_STORE: &str = "\
        be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
        ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
        ff011801 4a020501 d7600002 00011f01 d7600003 00013f01 \
        d7600004 00015f01 d7600005 00017f01 d5250003 00000602 \
        d5250003 00000903 d5250003 00000b03 7e020303 befe0400 \
        e0702000 80000107 bf810000";

#[test]
fn a_recognised_whole_wave_section_becomes_a_helper_call() {
    // The section's own instructions are DPP/`v_readlane` steps that the ordinary rules refuse, so
    // this program translating at all — and reaching the store — is what proves the section was
    // rewritten rather than translated.
    let t = translate_with(WAVE_SUM_THEN_STORE, GroupSize { x: 64, y: 1, z: 1 });
    assert!(
        t.ps_hlsl.contains("groupshared uint bx_wave64_s0[32];\n"),
        "the section's scratch array is declared before the entry point:\n{}",
        t.ps_hlsl
    );
    assert!(
        t.ps_hlsl.contains(
            "void bx_wave64_s0_reduction_add_u(uint bx_group_index, uint bx_in_v0, out uint bx_out_v1) {\n"
        ),
        "the helper is one self-contained global-scope unit:\n{}",
        t.ps_hlsl
    );
    assert!(
        t.ps_hlsl
            .contains("    bx_wave64_s0_reduction_add_u(bx_group, v0, v1);\n"),
        "the section becomes one call, passing the entry point's own SV_GroupIndex:\n{}",
        t.ps_hlsl
    );
    assert!(
        t.ps_hlsl.contains(
            "void main(uint3 bx_tid : SV_DispatchThreadID, uint bx_group : SV_GroupIndex) {\n"
        ),
        "the entry point gains the group index exactly when a helper needs it:\n{}",
        t.ps_hlsl
    );
    assert!(
        t.ps_hlsl.contains("    bx_uav0.Store(v7 + 0u, v1);\n"),
        "the store after the section still translates:\n{}",
        t.ps_hlsl
    );
    assert!(
        !t.ps_hlsl.contains("row_shr") && !t.ps_hlsl.contains("v_readlane"),
        "no instruction of the section leaked into the body:\n{}",
        t.ps_hlsl
    );
}

#[test]
fn a_whole_wave_section_needs_a_group_that_is_a_multiple_of_64() {
    // The helper's cross-half exchange reads `bx_wave64[wave ^ 1]`, a slot only the other half of
    // a 64-lane console wave writes; a 32-thread group leaves it unwritten, so it is refused.
    let reason = refusal_with(WAVE_SUM_THEN_STORE, GroupSize { x: 32, y: 1, z: 1 });
    assert!(
        reason.contains("multiple of the console's 64 lanes") && reason.contains("is 32 threads"),
        "a group smaller than one console wave is refused with its size: {reason}"
    );
}

#[test]
fn refuses_a_section_whose_scratch_registers_are_read_afterwards() {
    // The same section, then `v_mov_b32_e32 v7, v3`: v3 is written only by the section's
    // `v_add_nc_u32_e64`, so skipping the section leaves it at zero and the move would read a
    // value the console never had. The helper reproduces only the result register (v1).
    let reason = refusal_with(
        "be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
         ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
         ff011801 4a020501 d7600002 00011f01 d7600003 00013f01 \
         d7600004 00015f01 d7600005 00017f01 d5250003 00000602 \
         d5250003 00000903 d5250003 00000b03 7e020303 befe0400 \
         7e0e0303 e0702000 80000108 bf810000",
        GroupSize { x: 64, y: 1, z: 1 },
    );
    assert!(
        reason.contains("writes register 3") && reason.contains("v_mov_b32_e32 v7, v3"),
        "a live-out scratch register is refused by name: {reason}"
    );
}

#[test]
fn refuses_a_section_whose_scratch_register_is_stored_afterwards() {
    // The same section, then `buffer_store_dword v3, v7, s[0:3], 0 idxen`: the store's **data**
    // operand is a source, and v3 is written only inside the section, so the guard must catch it.
    let reason = refusal_with(
        "be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
         ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
         ff011801 4a020501 d7600002 00011f01 d7600003 00013f01 \
         d7600004 00015f01 d7600005 00017f01 d5250003 00000602 \
         d5250003 00000903 d5250003 00000b03 7e020303 befe0400 \
         e0702000 80000307 bf810000",
        GroupSize { x: 64, y: 1, z: 1 },
    );
    assert!(
        reason.contains("writes register 3") && reason.contains("buffer_store_dword v3, v7"),
        "a stored live-out scratch register is refused by name: {reason}"
    );
}

#[test]
fn a_section_inside_a_branch_is_rewritten_in_its_block() {
    // `s_cbranch_scc0` over the same 64-lane sum (target = the store after the section), so the
    // section lives in one basic block of the emitted state machine.
    let t = translate_with(
        "bf84001e be8025c1 7e020300 7e0402fa ff011101 4a020501 7e0402fa \
         ff011201 4a020501 7e0402fa ff011401 4a020501 7e0402fa \
         ff011801 4a020501 d7600002 00011f01 d7600003 00013f01 \
         d7600004 00015f01 d7600005 00017f01 d5250003 00000602 \
         d5250003 00000903 d5250003 00000b03 7e020303 befe0400 \
         e0702000 80000107 bf810000",
        GroupSize { x: 64, y: 1, z: 1 },
    );
    assert!(
        t.ps_hlsl.contains("case 1u: {\n")
            && t.ps_hlsl
                .contains("    bx_wave64_s0_reduction_add_u(bx_group, v0, v1);\n"),
        "the call sits in the block the section opened in:\n{}",
        t.ps_hlsl
    );
    assert!(
        t.ps_hlsl.contains("    bx_uav0.Store(v7 + 0u, v1);\n"),
        "the store after the section still translates:\n{}",
        t.ps_hlsl
    );
}

#[test]
fn the_group_multiple_of_64_rule_applies_only_when_a_section_is_rewritten() {
    // No whole-wave section, so nothing needs the other half of a console wave resident: a
    // 32-thread group is legal here and must not be refused.
    let t = translate_with(
        "e0702000 80000100 bf810000",
        GroupSize { x: 32, y: 1, z: 1 },
    );
    assert!(
        t.ps_hlsl
            .contains("[numthreads(32, 1, 1)]\nvoid main(uint3 bx_tid : SV_DispatchThreadID) {\n"),
        "the 32-thread group is [numthreads] as given:\n{}",
        t.ps_hlsl
    );
}

#[test]
fn a_program_without_a_whole_wave_section_keeps_the_plain_entry_point() {
    // The previous test's signature must not leak into shaders with no section to lower.
    let t = translate("e0702000 80000100 bf810000");
    assert!(
        t.ps_hlsl
            .contains("void main(uint3 bx_tid : SV_DispatchThreadID) {\n")
    );
    assert!(!t.ps_hlsl.contains("SV_GroupIndex"));
    assert!(!t.ps_hlsl.contains("groupshared"));
}

#[test]
fn an_nsa_image_load_reads_the_addresses_the_encoding_lists() {
    // image_load v[2:5], [v4, v7], s[0:7] dmask:0xf dim:SQ_RSRC_IMG_2D, the NSA encoding: the
    // x,y pair is v4, v7 — not v[4:5], which a contiguous read would use (fix adopted from
    // upstream #778). Words from llvm-mc (gfx1030).
    let t = translate("f0000f0a 00000204 00000007 bf810000");
    assert!(
        t.ps_hlsl.contains("bx_uav0[uint2(v4, v7)]"),
        "the texel address is the registers the encoding lists:\n{}",
        t.ps_hlsl
    );
    assert!(
        !t.ps_hlsl.contains("uint2(v4, v5)"),
        "a contiguous read would have addressed v[4:5]:\n{}",
        t.ps_hlsl
    );
}

#[test]
fn an_nsa_image_store_writes_the_addresses_the_encoding_lists() {
    // image_store v[2:5], [v4, v7], s[0:7] dmask:0xf dim:SQ_RSRC_IMG_2D, the NSA encoding: the
    // x,y pair is v4, v7 — not v[4:5]. Words from llvm-mc (gfx1030).
    let t = translate("f0200f0a 00000204 00000007 bf810000");
    assert!(
        t.ps_hlsl.contains(
            "bx_uav0[uint2(v4, v7)] = float4(asfloat(v2), asfloat(v3), asfloat(v4), asfloat(v5));"
        ),
        "the texel address is the registers the encoding lists:\n{}",
        t.ps_hlsl
    );
    assert!(
        !t.ps_hlsl.contains("uint2(v4, v5)"),
        "a contiguous read would have addressed v[4:5]:\n{}",
        t.ps_hlsl
    );
}

#[test]
fn a_group_size_whose_product_overflows_is_still_refused() {
    // 2^21 x 2^21 x 2^22 = 2^64: a `u64` product wraps to zero here, which would accept an
    // impossible group and emit a `[numthreads]` no device can satisfy.
    let reason = refusal_with(
        "bf810000",
        GroupSize {
            x: 2_097_152,
            y: 2_097_152,
            z: 4_194_304,
        },
    );
    assert!(
        reason.contains("above the 1024-thread numthreads limit"),
        "the product is refused even when it does not fit in 64 bits: {reason}"
    );
}

#[test]
fn refuses_the_image_forms_it_does_not_model() {
    // image_store v[2:3], v[0:1], s[0:7] dmask:0x3 dim:SQ_RSRC_IMG_2D
    let partial = refusal("f0200308 00000200 bf810000");
    assert!(
        partial.starts_with("image dmask 0x3 in 'image_store v[2:3], v[0:1]"),
        "a partial dmask cannot fill an RWTexture2D<float4> texel: {partial}"
    );
    // image_store v[2:5], v0, s[0:7] dmask:0xf dim:SQ_RSRC_IMG_1D (dim is word 0 bits 5:3).
    let one_d = refusal("f0200f00 00000200 bf810000");
    assert!(
        one_d.starts_with("image dim 0 in 'image_store v[2:5], v0, s[0:7] dmask:0xf"),
        "only the 2D form is modelled: {one_d}"
    );
}
