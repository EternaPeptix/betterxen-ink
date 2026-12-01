#!/usr/bin/env python3
"""Generates shader-transpiler/crates/gfx10-translate/tests/llvm_vectors.txt: instruction
encodings and their canonical text from the public LLVM AMDGPU assembler (llvm-mc, gfx1030).

Each line is `<hex words> | <text>`. The decoder test decodes the words and requires the same
text, so the decoder is checked against an implementation independent of BetterXen.

usage: gen_llvm_vectors.py [--llvm-mc PATH] > shader-transpiler/crates/gfx10-translate/tests/llvm_vectors.txt
"""
import argparse
import os
import subprocess

# Every shape the translator handles, and common instructions of each format.
INSTRUCTIONS = """
s_add_u32 s0, s1, s2
s_add_u32 s3, s1, 0x12345678
s_or_b32 s0, s1, 7
s_and_b32 s4, s5, -1
s_xor_b32 s0, s1, s2
s_mul_i32 s0, s1, s2
s_sub_u32 s0, s1, 64
s_lshr_b32 s0, s1, 4
s_lshl_b32 s0, s1, 2
s_min_u32 s0, s1, s2
s_max_u32 s0, s1, s2
s_bfe_u32 s0, s1, 0x100000
s_mov_b32 s0, s1
s_mov_b32 s0, 0x3f800000
s_mov_b32 m0, s1
s_mov_b64 s[0:1], s[2:3]
s_mov_b64 s[0:1], exec
s_and_b64 exec, exec, s[2:3]
s_wqm_b64 exec, exec
s_brev_b32 s0, s1
s_swappc_b64 s[4:5], s[4:5]
s_movk_i32 s0, 0x1234
s_cmp_eq_u32 s0, s1
s_cbranch_scc0 4
s_endpgm
s_load_dwordx4 s[0:3], s[4:5], 0x10
s_load_dwordx8 s[8:15], s[4:5], 0x20
s_load_dwordx4 s[0:3], s[4:5], 0x0
s_buffer_load_dword s0, s[4:7], 0x0
s_buffer_load_dwordx2 s[0:1], s[4:7], 0x8
s_buffer_load_dwordx4 s[8:11], s[4:7], 0x10
s_buffer_load_dwordx8 s[8:15], s[4:7], 0x20
s_buffer_load_dwordx16 s[16:31], s[4:7], 0x40
v_mov_b32_e32 v0, v1
v_mov_b32_e32 v0, s2
v_mov_b32_e32 v0, 0x40490fdb
v_mov_b32_e32 v0, 1.0
v_mov_b32_e32 v0, -4.0
v_mov_b32_e32 v0, 0.15915494
v_mov_b32_e32 v0, 17
v_mov_b32_e32 v0, -3
v_add_f32_e32 v0, v1, v2
v_add_f32_e32 v0, 0.5, v1
v_mul_f32_e32 v0, 0x3e800000, v1
v_sub_f32_e32 v0, v1, v2
v_subrev_f32_e32 v0, v1, v2
v_max_f32_e32 v0, v1, v2
v_min_f32_e32 v0, v1, v2
v_fmac_f32_e32 v0, v1, v2
v_mul_legacy_f32_e32 v0, v1, v2
v_cvt_pkrtz_f16_f32_e32 v0, v1, v2
v_lshlrev_b32_e32 v0, 2, v1
v_lshrrev_b32_e32 v0, 16, v1
v_ashrrev_i32_e32 v0, 16, v1
v_and_b32_e32 v0, 0xff, v1
v_or_b32_e32 v0, v1, v2
v_xor_b32_e32 v0, v1, v2
v_sub_nc_u32_e32 v0, v1, v2
v_subrev_nc_u32_e32 v0, v1, v2
v_add_nc_u32_e32 v0, s2, v1
v_mul_u32_u24_e32 v0, v1, v2
v_min_u32_e32 v0, v1, v2
v_max_u32_e32 v0, v1, v2
v_rcp_f32_e32 v0, v1
v_rsq_f32_e32 v0, v1
v_sqrt_f32_e32 v0, v1
v_floor_f32_e32 v0, v1
v_fract_f32_e32 v0, v1
v_exp_f32_e32 v0, v1
v_log_f32_e32 v0, v1
v_trunc_f32_e32 v0, v1
v_rndne_f32_e32 v0, v1
v_ceil_f32_e32 v0, v1
v_cvt_f32_u32_e32 v0, v1
v_cvt_f32_i32_e32 v0, v1
v_cvt_i32_f32_e32 v0, v1
v_sin_f32_e32 v0, v1
v_cos_f32_e32 v0, v1
v_add_f32_e64 v0, v1, v2
v_mul_f32_e64 v0, -v1, v2
v_mul_f32_e64 v0, v1, -v2
v_mul_f32_e64 v0, -v1, |v2|
v_add_f32_e64 v0, v1, v2 clamp
v_mul_f32_e64 v0, v1, v2 mul:2
v_max_f32_e64 v0, v1, s2
v_sub_f32_e64 v0, v1, v2
v_rcp_f32_e64 v0, -v1
v_lshlrev_b32_e64 v0, s2, v1
v_mul_lo_u32 v0, v1, v2
v_mul_hi_u32 v0, v1, v2
v_fma_f32 v0, v1, v2, v3
v_fma_f32 v0, -v1, v2, 1.0
v_med3_f32 v0, v1, 0, 1.0
v_bfe_u32 v0, v1, 8, 8
v_cmp_lt_f32_e32 vcc_lo, v1, v2
v_cmpx_eq_u32_e32 v1, v2
v_cndmask_b32_e32 v0, v1, v2, vcc_lo
v_interp_p1_f32_e32 v2, v0, attr0.x
v_interp_p2_f32_e32 v2, v1, attr0.x
v_interp_p2_f32_e32 v3, v1, attr3.w
v_interp_mov_f32_e32 v0, p0, attr2.y
v_fma_mixlo_f16 v0, v1, v2, v3 op_sel_hi:[1,1,0]
v_fma_mixhi_f16 v0, v1, v2, v3 op_sel_hi:[1,1,1]
buffer_load_dword v0, v1, s[4:7], 0 idxen
buffer_load_dword v0, v1, s[4:7], 0 idxen offset:12
buffer_load_dwordx2 v[0:1], v2, s[4:7], 0 idxen
buffer_load_dwordx3 v[0:2], v3, s[4:7], 0 idxen offset:4
buffer_load_dwordx4 v[0:3], v4, s[8:11], 0 idxen
buffer_load_dword v0, v1, s[4:7], 0 offen
buffer_load_dword v0, off, s[4:7], s2 offset:16
tbuffer_load_format_xyzw v[0:3], v4, s[0:3], 0 format:[BUF_FMT_8_8_8_8_UNORM] idxen
tbuffer_load_format_xyzw v[0:3], v4, s[0:3], 0 format:[BUF_FMT_16_16_FLOAT] idxen offset:8
image_sample v[0:3], v[4:5], s[8:15], s[16:19] dmask:0xf dim:SQ_RSRC_IMG_2D
image_sample v0, v[4:5], s[8:15], s[16:19] dmask:0x8 dim:SQ_RSRC_IMG_2D
image_sample_lz v[0:1], v[2:3], s[8:15], s[16:19] dmask:0x3 dim:SQ_RSRC_IMG_2D
image_sample v3, [v4, v7], s[20:27], s[36:39] dmask:0x1 dim:SQ_RSRC_IMG_2D
image_sample_lz v[0:2], [v4, v9, v2], s[8:15], s[16:19] dmask:0x7 dim:SQ_RSRC_IMG_3D
exp pos0, v0, v1, v2, v3 done
exp mrt0, v0, v1, v2, v3 done vm
exp mrt0, v0, off, off, off
exp param3, v4, v5, v6, v7
exp mrt0, v0, v0, v1, v1 done compr vm
v_fmaak_f32 v0, v1, v2, 0x3f800000
v_fmamk_f32 v0, v1, 0x40000000, v2
gfx1010 v_mac_f32_e32 v0, v1, v2
gfx1010 v_mac_f32_e64 v0, -v1, v2
gfx1010 v_mad_f32 v0, v1, v2, v3
gfx1010 v_madak_f32 v0, v1, v2, 0x3f800000
gfx1010 v_madmk_f32 v0, v1, 0x40000000, v2
"""
# Lines starting with a target name are assembled for that target: the console compiler emits a
# few GFX10.1 instructions (v_mac_f32, v_mad_f32, v_madak/madmk_f32) that LLVM knows only there.


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--llvm-mc", default=os.environ.get("LLVM_MC", "/opt/homebrew/opt/llvm/bin/llvm-mc"))
    a = ap.parse_args()
    lines = [l.strip() for l in INSTRUCTIONS.strip().splitlines() if l.strip()]
    version = subprocess.run([a.llvm_mc, "--version"], capture_output=True, text=True).stdout.split("\n")
    version = next((v.strip() for v in version if "version" in v.lower()), "unknown")
    print("# @generated by scripts/console-shader/gen_llvm_vectors.py from %s (gfx1030)." % version)
    print("# <instruction words> | <llvm-mc's text for them>")
    for line in lines:
        mcpu = "gfx1030"
        if line.startswith("gfx"):
            mcpu, line = line.split(" ", 1)
        r = subprocess.run([a.llvm_mc, "-arch=amdgcn", "-mcpu=" + mcpu, "-show-encoding"], input=line,
                           capture_output=True, text=True)
        enc = next(l for l in r.stdout.splitlines() if "encoding:" in l)
        data = bytes(int(b, 16) for b in enc.split("encoding:")[1].strip().strip("[]").split(","))
        words = " ".join("%08x" % int.from_bytes(data[i:i + 4], "little") for i in range(0, len(data), 4))
        # The canonical text is what the disassembler prints for these bytes.
        d = subprocess.run([a.llvm_mc, "--disassemble", "-arch=amdgcn", "-mcpu=" + mcpu],
                           input=" ".join("0x%02x" % b for b in data), capture_output=True, text=True)
        text = next(l.strip() for l in d.stdout.splitlines() if l.strip() and not l.strip().startswith("."))
        print("%s | %s" % (words, text))


if __name__ == "__main__":
    main()
