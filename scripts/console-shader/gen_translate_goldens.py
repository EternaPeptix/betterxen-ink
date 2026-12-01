#!/usr/bin/env python3
"""Generates the translator's golden files: small VS/PS pairs written in GFX10.3 assembly,
assembled by the public LLVM assembler (llvm-mc), and translated by the Python prototype
(translate.py, the reference). The Rust translator must produce the same HLSL and layout.

Writes shader-transpiler/crates/gfx10-translate/tests/goldens/<case>.{vs,ps}.hex (instruction
words), .vs.hlsl, .ps.hlsl and .il. The programs are BetterXen's own, written for these tests.

usage: gen_translate_goldens.py [--llvm-mc PATH]
"""
import argparse
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import translate  # noqa: E402  (the prototype)

OUT = os.path.join(HERE, "..", "..", "shader-transpiler", "crates", "gfx10-translate", "tests", "goldens")

# VS reading a fetch-subroutine input and a constant buffer; PS sampling a texture.
TEXTURED_VS = """
s_swappc_b64 s[4:5], s[4:5]
s_load_dwordx4 s[12:15], s[8:9], 0x0
s_waitcnt lgkmcnt(0)
s_buffer_load_dwordx4 s[16:19], s[12:15], 0x0
s_waitcnt lgkmcnt(0)
v_mul_f32_e32 v0, s16, v4
v_fma_f32 v1, s17, v5, s19
v_mov_b32_e32 v2, 0
v_mov_b32_e32 v3, 1.0
exp pos0, v0, v1, v2, v3 done
exp param0, v6, v7, v2, v3
s_endpgm
"""
TEXTURED_PS = """
s_mov_b64 s[10:11], exec
s_wqm_b64 exec, exec
s_mov_b32 m0, s2
v_interp_p1_f32_e32 v2, v0, attr0.x
v_interp_p2_f32_e32 v2, v1, attr0.x
v_interp_p1_f32_e32 v3, v0, attr0.y
v_interp_p2_f32_e32 v3, v1, attr0.y
s_load_dwordx8 s[0:7], s[8:9], 0x20
s_load_dwordx4 s[12:15], s[20:21], 0x0
s_and_b64 exec, exec, s[10:11]
s_waitcnt lgkmcnt(0)
image_sample v[4:7], v[2:3], s[0:7], s[12:15] dmask:0xf dim:SQ_RSRC_IMG_2D
s_waitcnt vmcnt(0)
v_mul_f32_e32 v4, v4, v4
exp mrt0, v4, v5, v6, v7 done vm
s_endpgm
"""

# The ALU families and single rules, in a PS.
ALU_VS = """
s_swappc_b64 s[4:5], s[4:5]
exp pos0, v4, v5, v6, v7 done
exp param0, v8, v9, v10, v11
s_endpgm
"""
ALU_PS = """
v_interp_p1_f32_e32 v2, v0, attr0.x
v_interp_p2_f32_e32 v2, v1, attr0.x
v_interp_mov_f32_e32 v3, p0, attr0.y
s_movk_i32 s20, 0x1234
s_mov_b32 s21, 0x3f800000
s_lshl_b32 s22, s20, 2
s_or_b32 s23, s22, 7
s_and_b32 s23, s23, s21
s_xor_b32 s23, s23, s20
s_mul_i32 s23, s23, s22
s_add_u32 s23, s23, 64
s_sub_u32 s23, s23, s20
s_lshr_b32 s23, s23, 4
s_min_u32 s24, s23, s22
s_max_u32 s24, s24, s20
s_brev_b32 s25, s24
s_bfe_u32 s26, s25, 0x100000
s_setreg_imm32_b32 hwreg(HW_REG_MODE, 0, 4), 3
v_lshlrev_b32_e32 v4, 2, v2
v_lshrrev_b32_e32 v4, 16, v4
v_ashrrev_i32_e32 v4, 1, v4
v_and_b32_e32 v4, 0xff, v4
v_or_b32_e32 v4, v4, v3
v_xor_b32_e32 v4, v4, v2
v_sub_nc_u32_e32 v4, v4, v3
v_subrev_nc_u32_e32 v4, v4, v2
v_mul_u32_u24_e32 v4, v4, v3
v_min_u32_e32 v4, v4, v2
v_max_u32_e32 v4, v4, v3
v_mul_lo_u32 v4, v4, v2
v_mul_hi_u32 v4, v4, s25
v_lshlrev_b32_e64 v4, s24, v4
v_add_f32_e32 v5, 0.5, v2
v_mul_f32_e32 v5, 0x3e800000, v5
v_sub_f32_e32 v5, v5, v3
v_subrev_f32_e32 v5, v5, v3
v_max_f32_e32 v5, v5, v2
v_min_f32_e32 v5, v5, v3
v_add_f32_e64 v5, v5, -v2
v_mul_f32_e64 v5, -v5, v3
v_sub_f32_e64 v5, v5, v2
v_max_f32_e64 v5, v5, s21
v_fmac_f32_e32 v5, v2, v3
v_rcp_f32_e32 v6, v5
v_rsq_f32_e32 v6, v6
v_sqrt_f32_e32 v6, v6
v_floor_f32_e32 v6, v6
v_fract_f32_e32 v6, v6
v_exp_f32_e32 v6, v6
v_log_f32_e32 v6, v6
v_trunc_f32_e32 v6, v6
v_rndne_f32_e32 v6, v6
v_ceil_f32_e32 v6, v6
v_sin_f32_e32 v6, v6
v_cos_f32_e32 v6, v6
v_rcp_f32_e64 v6, -v6
v_cvt_f32_u32_e32 v7, v4
v_cvt_f32_i32_e32 v7, v4
v_cvt_i32_f32_e32 v8, v7
v_med3_f32 v7, v7, 0, 1.0
v_fma_f32 v7, -v7, v2, 1.0
v_mul_legacy_f32_e32 v7, v7, v3
v_cvt_pkrtz_f16_f32_e32 v9, v7, v6
v_fma_mixlo_f16 v10, v9, v2, v3 op_sel_hi:[1,0,0]
v_fma_mixhi_f16 v10, v9, v9, v10 op_sel_hi:[1,1,1]
v_mov_b32_e32 v11, s23
v_add_nc_u32_e32 v11, v11, v8
exp mrt0, v9, v9, v10, v10 done compr vm
s_endpgm
"""

# A VS without the fetch subroutine: vertex buffers through s[0:1], typed buffer loads, and an
# indexed load from a buffer bound through the root table.
BUFFERS_VS = """
s_load_dwordx4 s[12:15], s[0:1], 0x0
s_load_dwordx4 s[16:19], s[0:1], 0x10
s_load_dwordx4 s[20:23], s[8:9], 0x20
v_add_nc_u32_e32 v1, s2, v0
s_waitcnt lgkmcnt(0)
buffer_load_dwordx2 v[2:3], v1, s[12:15], 0 idxen
tbuffer_load_format_xyzw v[4:7], v1, s[16:19], 0 format:[BUF_FMT_8_8_8_8_UNORM] idxen offset:8
buffer_load_dwordx3 v[8:10], v1, s[12:15], 0 idxen offset:8
buffer_load_dwordx4 v[12:15], v0, s[20:23], 0 idxen
s_waitcnt vmcnt(0)
v_mov_b32_e32 v11, 1.0
exp pos0, v2, v3, v8, v11 done
exp param0, v4, v5, v6, v7
exp param1, v12, v13, v14, v15
s_endpgm
"""
BUFFERS_PS = """
v_interp_mov_f32_e32 v2, p0, attr1.x
v_interp_mov_f32_e32 v3, p0, attr1.w
v_interp_p1_f32_e32 v4, v0, attr0.z
v_interp_p2_f32_e32 v4, v1, attr0.z
exp mrt0, v2, v3, v4, off done vm
s_endpgm
"""

CASES = [("textured", TEXTURED_VS, TEXTURED_PS), ("alu", ALU_VS, ALU_PS), ("buffers", BUFFERS_VS, BUFFERS_PS)]


def assemble(llvm_mc, text):
    r = subprocess.run([llvm_mc, "-arch=amdgcn", "-mcpu=gfx1030", "-show-encoding"], input=text,
                       capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit("llvm-mc failed:\n" + r.stderr)
    data = bytearray()
    for line in r.stdout.splitlines():
        if "encoding:" in line:
            data += bytes(int(b, 16) for b in line.split("encoding:")[1].strip().strip("[]").split(","))
    return bytes(data)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--llvm-mc", default=os.environ.get("LLVM_MC", "/opt/homebrew/opt/llvm/bin/llvm-mc"))
    a = ap.parse_args()
    translate.LLVM_MC = a.llvm_mc
    os.makedirs(OUT, exist_ok=True)
    for name, vs_asm, ps_asm in CASES:
        vs, ps = assemble(a.llvm_mc, vs_asm), assemble(a.llvm_mc, ps_asm)
        vt, pt = translate.Translator("vs"), translate.Translator("ps")
        vt.run(translate.disassemble(vs))
        pt.run(translate.disassemble(ps))
        vs_src, params = translate.build_vs(vt)
        ps_src = translate.build_ps(pt, params)
        il = ""
        if vt.fetch_call:
            il += "FETCH %d\n" % (max(vt.fetch_attrs) + 1 if vt.fetch_attrs else 0)
        for sem, fmt, slot, off, n, kind in vt.inputs:
            il += "ATTR %d %d %d %d\n" % (sem, translate.DXGI[fmt], slot, off)
        for cb in sorted(vt.cbs | pt.cbs):
            il += "USE CB %d\n" % cb
        for tex in sorted(vt.textures | pt.textures):
            il += "USE TEX %d\n" % tex
        base = os.path.join(OUT, name)
        for suffix, blob in ((".vs.hex", vs), (".ps.hex", ps)):
            words = [int.from_bytes(blob[i:i + 4], "little") for i in range(0, len(blob), 4)]
            open(base + suffix, "w").write(" ".join("%08x" % w for w in words) + "\n")
        open(base + ".vs.hlsl", "w").write(vs_src)
        open(base + ".ps.hlsl", "w").write(ps_src)
        open(base + ".il", "w").write(il)
        print("%s: VS %d words, PS %d words" % (name, len(vs) // 4, len(ps) // 4))


if __name__ == "__main__":
    main()
