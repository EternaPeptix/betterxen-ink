#!/usr/bin/env python3
"""Experimental RDNA 2 (gfx1030) -> HLSL translator for straight-line console VS/PS pairs.

Input: the VS and PS of a console graphics pipeline, each either a raw GPU instruction blob
(from a deserialized pipeline) or a console shader container (DXBC with an XBCH record).
Output, in --out: <vs>_<ps>.vs.hlsl / .ps.hlsl, compiled .vs.dxil / .ps.dxil (when --dxc is
given), and <vs>_<ps>.il, the input layout the shim creates the host pipeline with.

Reference implementation for shader-transpiler/crates/gfx10-translate, which replaces it: the
crate's golden tests compare against this script's output (see that crate's README).

Known divergence: the Rust translator now numbers descriptor tables of root parameters other than 0
by the parameter (register space 100 + parameter, `USE CB <parameter> <entry>` layout lines); this
script still puts every table in space 100 with one-number lines. The golden pairs only read s8, so
their output is unaffected.

Model (inferences from the console compiler's listings and the target build's code, AGENTS.md
section 6):
  * Code starts after a header of 12-byte `v_nop` + literal records (VOP3 word top half 0xD580).
  * VS user data: s[0:1] = vertex-buffer descriptor table (16-byte V#s), s2 = base vertex.
    Both stages: s8 = 32-bit pointer to root parameter 0's descriptor table (32-byte entries).
  * A buffer V# loaded from the root table is a constant buffer; an 8-dword T# is a texture.
  * PS v0:v1 are barycentrics; `v_interp_p1/p2 ... attrN.c` is attribute N, component c.
  * VS `exp paramN` pairs with PS `attrN`; `exp pos0` is the position.
HLSL resources use register space 100 (+ root parameter index); the shim widens each title root
signature with overlapping ranges in that space so table entry k is register k.

Only straight-line code with the instructions below is accepted; anything else fails loudly.
"""
import argparse
import json
import os
import re
import struct
import zlib
import subprocess
import sys

LLVM_MC = os.environ.get("LLVM_MC", "/opt/homebrew/opt/llvm/bin/llvm-mc")

DXGI = {"R32_UINT": 42, "R32G32_UINT": 17, "R32G32B32_UINT": 7, "R32G32B32A32_UINT": 3,
        "R8G8B8A8_UNORM": 28, "R16G16_FLOAT": 34, "R16G16B16A16_FLOAT": 10, "R32G32_FLOAT": 16}
TBUF_FMT = {"BUF_FMT_8_8_8_8_UNORM": ("R8G8B8A8_UNORM", 4, "float"),
            "BUF_FMT_16_16_FLOAT": ("R16G16_FLOAT", 2, "float"),
            "BUF_FMT_16_16_16_16_FLOAT": ("R16G16B16A16_FLOAT", 4, "float"),
            "BUF_FMT_32_32_FLOAT": ("R32G32_FLOAT", 2, "float")}


class Unsupported(Exception):
    pass


def container_code(blob):
    """The GPU code of one stage from a console shader container.

    A container is a DXBC file whose DXIL part carries no bitcode; the console code is in an
    `XBCH` record: magic, version, compressed size (u64), uncompressed size (u64), then a zlib
    stream. It inflates to an `FSSM` block: a 16-byte header (magic, version, size), then
    offsets relative to the end of that header. One of the per-stage slots at 0x18..0x78 is not
    0xDEADBEEF filler and locates the stage record, whose first two u64 fields are the code
    offset and the code size. (Layout inferred from containers of a project-authorized build.)
    """
    at = blob.find(b"XBCH")
    if at < 0:
        raise Unsupported("container has no XBCH record")
    csize, usize = struct.unpack_from("<QQ", blob, at + 8)
    fssm = zlib.decompress(blob[at + 24:at + 24 + csize])
    if len(fssm) != usize or fssm[:4] != b"FSSM":
        raise Unsupported("XBCH record does not inflate to an FSSM block")
    base = 16
    record = None
    for slot in range(0x18, 0x78, 8):
        (v,) = struct.unpack_from("<Q", fssm, slot)
        if v != 0xDEADBEEFDEADBEEF:
            record = base + v
            break
    if record is None:
        raise Unsupported("FSSM block has no stage record")
    code_off, code_size = struct.unpack_from("<QQ", fssm, record)
    code = fssm[base + code_off:base + code_off + code_size]
    if len(code) < 12 or struct.unpack_from("<I", code, 0)[0] >> 16 != 0xD580:
        raise Unsupported("stage code does not start with the expected header records")
    return code


def code_words(blob):
    if blob[:4] == b"DXBC":
        blob = container_code(blob)
    off = 0
    while off + 12 <= len(blob) and struct.unpack_from("<I", blob, off)[0] >> 16 == 0xD580:
        off += 12
    return blob[off:]


def disassemble(blob):
    body = code_words(blob)
    text = " ".join("0x%02x" % b for b in body)
    r = subprocess.run([LLVM_MC, "--disassemble", "-arch=amdgcn", "-mcpu=gfx1030"], input=text,
                       capture_output=True, text=True)
    out = []
    for line in r.stdout.splitlines():
        line = line.split(";")[0].strip()
        if not line or line.startswith("."):
            continue
        out.append(line)
        if line == "s_endpgm":
            break
    if "s_endpgm" not in out:
        raise Unsupported("no s_endpgm in decoded code")
    return out


def split_ops(rest):
    ops, depth, cur = [], 0, ""
    for ch in rest:
        if ch in "[(":
            depth += 1
        elif ch in "])":
            depth -= 1
        if ch == "," and depth == 0:
            ops.append(cur.strip())
            cur = ""
        else:
            cur += ch
    if cur.strip():
        ops.append(cur.strip())
    return ops


def reg_range(op):
    m = re.fullmatch(r"([sv])\[(\d+):(\d+)\]", op)
    if m:
        return m.group(1), int(m.group(2)), int(m.group(3))
    m = re.fullmatch(r"([sv])(\d+)", op)
    if m:
        return m.group(1), int(m.group(2)), int(m.group(2))
    return None


class Translator:
    def __init__(self, stage):
        self.stage = stage
        self.lines = []
        self.sprov = {}        # sgpr -> provenance tuple
        self.cbs = set()       # table indices used as constant buffers
        self.textures = set()
        self.inputs = []       # VS: (semantic index, fmt, slot, offset, ncomp, kind)
        self.attrs = set()     # PS attribute indices read
        self.exports = {}      # name -> list of 4 expressions
        self.used_v = set()
        self.used_s = set()
        self.written_v = set()
        self.fetch_call = False   # VS: attributes arrive in v4.. from the vertex-fetch subroutine
        self.fetch_attrs = set()  # attribute indices read that way
        self.nexp = 0
        self.ntmp = 0
        self.tmps = []

    # ---- operands -------------------------------------------------------------
    def src(self, op, as_float=False):
        """HLSL expression (uint) for a 32-bit source operand."""
        neg = False
        if op.startswith("-") and not re.fullmatch(r"-\d+(\.\d+)?", op):
            neg, op = True, op[1:]
        m = re.fullmatch(r"neg\((.+)\)", op)
        if m:
            neg, op = True, m.group(1)
        r = reg_range(op)
        if r and r[1] == r[2]:
            kind, n, _ = r
            (self.used_v if kind == "v" else self.used_s).add(n)
            if kind == "v" and self.fetch_call and n >= 4 and n not in self.written_v:
                self.fetch_attrs.add((n - 4) // 4)
            e = "%s%d" % (kind, n)
        elif re.fullmatch(r"-?\d+\.\d+", op):
            e = "asuint(%sf)" % op
        elif re.fullmatch(r"0x[0-9a-fA-F]+", op):
            e = "0x%xu" % int(op, 16)
        elif re.fullmatch(r"-?\d+", op):
            v = int(op)
            e = "%du" % (v & 0xFFFFFFFF)
        else:
            raise Unsupported("operand %r" % op)
        if neg:
            e = "(asuint(-asfloat(%s)))" % e
        return "asfloat(%s)" % e if as_float else e

    def dst(self, op):
        r = reg_range(op)
        if not r or r[1] != r[2]:
            raise Unsupported("destination %r" % op)
        (self.used_v if r[0] == "v" else self.used_s).add(r[1])
        if r[0] == "v":
            self.written_v.add(r[1])
        return "%s%d" % (r[0], r[1])

    def emit(self, s):
        self.lines.append("    " + s)

    # ---- instructions -----------------------------------------------------------
    def run(self, insts):
        ignore = re.compile(r"^(s_waitcnt|s_clause|s_inst_prefetch|s_setprio|s_nop|s_wqm_b64|s_endpgm|v_nop)\b")
        for line in insts:
            if ignore.match(line):
                continue
            parts = line.split(None, 1)
            op, rest = parts[0], parts[1] if len(parts) > 1 else ""
            mods = ""
            ops = split_ops(rest)
            # modifiers after operands (e.g. "0 idxen offset:12", "dmask:0xf dim:...")
            if op.endswith("_e64") and re.search(r"\b(clamp|mul:|div:|op_sel|abs\()", rest):
                raise Unsupported("modifier in %r" % line)
            handler = getattr(self, "i_" + op, None)
            if handler is None:
                raise Unsupported("instruction %r" % line)
            handler(ops, line)

    def exec_write(self, ops):
        return ops and ops[0].startswith("exec")

    def i_s_mov_b32(self, ops, line):
        if ops[0] == "m0":
            return
        r = reg_range(ops[0])
        s = reg_range(ops[1])
        if s and s[0] == "s":
            self.sprov[r[1]] = self.sprov.get(s[1], ("sgpr", s[1]))
        elif re.fullmatch(r"-?(0x[0-9a-fA-F]+|\d+)", ops[1]):
            self.sprov[r[1]] = ("imm", int(ops[1], 0) & 0xFFFFFFFF)
        else:
            self.sprov[r[1]] = ("unknown",)
        self.emit("%s = %s;" % (self.dst(ops[0]), self.src(ops[1])))

    def i_s_swappc_b64(self, ops, line):
        # The call to the vertex-fetch subroutine the console runtime builds from the pipeline's
        # input layout: on return, input element k is in v[4+4k : 7+4k] (observed: three-element
        # layouts read v4..v15 in groups of four). The host input assembler does the fetch.
        if self.stage != "vs" or self.lines or ops != ["s[4:5]", "s[4:5]"]:
            raise Unsupported(line)
        self.fetch_call = True

    def i_s_mov_b64(self, ops, line):
        if ops[0] == "exec" or ops[1] == "exec":
            return
        d = reg_range(ops[0])
        s = reg_range(ops[1])
        if s:
            self.sprov[d[1]] = self.sprov.get(s[1], ("sgpr", s[1]))
            self.sprov[d[1] + 1] = self.sprov.get(s[1] + 1, ("sgpr", s[1] + 1))
        else:
            v = int(ops[1], 0)
            self.sprov[d[1]] = ("imm", v & 0xFFFFFFFF)
            self.sprov[d[1] + 1] = ("imm", (v >> 32) & 0xFFFFFFFF)

    def i_s_and_b64(self, ops, line):
        # `s_and_b64 exec, exec, s[n:n+1]` restores the execution mask saved before s_wqm_b64
        # (helper-pixel bookkeeping); it has no HLSL counterpart.
        if ops[0] != "exec" or ops[1] != "exec":
            raise Unsupported(line)

    def i_s_movk_i32(self, ops, line):
        r = reg_range(ops[0])
        self.sprov[r[1]] = ("imm", int(ops[1], 0) & 0xFFFFFFFF)
        self.emit("%s = %du;" % (self.dst(ops[0]), int(ops[1], 0) & 0xFFFFFFFF))

    def i_s_lshl_b32(self, ops, line):
        self.sprov[reg_range(ops[0])[1]] = ("unknown",)
        self.emit("%s = %s << (%s & 31u);" % (self.dst(ops[0]), self.src(ops[1]), self.src(ops[2])))

    def i_s_bfe_u32(self, ops, line):
        pass   # masks the high half of a copied table pointer; provenance is unchanged

    def table_of(self, base):
        b = reg_range(base)
        p = self.sprov.get(b[1], ("sgpr", b[1]))
        if p == ("sgpr", 0) and self.stage == "vs":
            return "vbtable"
        if p == ("sgpr", 8):
            return "root0"
        raise Unsupported("descriptor load from %r (provenance %r)" % (base, p))

    def smem_load(self, ops, line, ndw):
        d = reg_range(ops[0])
        try:
            table = self.table_of(ops[1])
        except Unsupported:
            if ndw != 4:
                raise
            for i in range(ndw):
                self.sprov[d[1] + i] = ("smp", ops[1])
            return
        off = 0 if ops[2] == "null" else int(ops[2], 0)
        if table == "vbtable":
            prov = ("vb", off // 16)
        elif ndw == 4:
            prov = ("cb", off // 32)
        elif ndw == 8:
            prov = ("tex", off // 32)
        else:
            raise Unsupported(line)
        for i in range(ndw):
            self.sprov[d[1] + i] = prov

    def i_s_load_dwordx4(self, ops, line):
        self.smem_load(ops, line, 4)

    def i_s_load_dwordx8(self, ops, line):
        self.smem_load(ops, line, 8)

    def s_buffer_load(self, ops, line, ndw):
        d = reg_range(ops[0])
        desc = reg_range(ops[1])
        p = self.sprov.get(desc[1])
        if not p or p[0] != "cb":
            raise Unsupported("s_buffer_load from %r" % (p,))
        cb = p[1]
        self.cbs.add(cb)
        off = 0 if ops[2] == "null" else int(ops[2], 0)
        for i in range(ndw):
            word = off // 4 + i
            self.sprov[d[1] + i] = ("cbword", cb, word)
            self.emit("s%d = cb%d_word(%d);" % (d[1] + i, cb, word))
            self.used_s.add(d[1] + i)

    def i_s_buffer_load_dword(self, ops, line):
        self.s_buffer_load(ops, line, 1)

    def i_s_buffer_load_dwordx2(self, ops, line):
        self.s_buffer_load(ops, line, 2)

    def i_s_buffer_load_dwordx4(self, ops, line):
        self.s_buffer_load(ops, line, 4)

    def i_s_buffer_load_dwordx8(self, ops, line):
        self.s_buffer_load(ops, line, 8)

    def i_s_buffer_load_dwordx16(self, ops, line):
        self.s_buffer_load(ops, line, 16)

    # vertex fetch -> input layout element
    def vb_slot(self, op):
        p = self.sprov.get(reg_range(op)[1])
        if not p or p[0] != "vb":
            raise Unsupported("vertex fetch through %r" % (p,))
        return p[1]

    def fetch(self, ops, line, ncomp, fmt, kind):
        if "idxen" not in line or "offen" in line:
            raise Unsupported(line)
        d = reg_range(ops[0])
        p = self.sprov.get(reg_range(ops[2])[1])
        if p and p[0] == "cb" and "offset:" not in line:
            # An indexed load from a buffer bound through the root table: element i is 16 bytes.
            cb = p[1]
            self.cbs.add(cb)
            idx = self.src(ops[1])
            for i in range(d[2] - d[1] + 1):
                self.emit("t%d_%d = cb%d[%s].%s;" % (self.ntmp, i, cb, idx, "xyzw"[i]))
            for i in range(d[2] - d[1] + 1):
                self.emit("%s = t%d_%d;" % (self.dst("v%d" % (d[1] + i)), self.ntmp, i))
            self.tmps.append((self.ntmp, d[2] - d[1] + 1))
            self.ntmp += 1
            return
        slot = self.vb_slot(ops[2])
        m = re.search(r"offset:(\d+)", line)
        off = int(m.group(1)) if m else 0
        sem = len(self.inputs)
        self.inputs.append((sem, fmt, slot, off, ncomp, kind))
        comps = "xyzw"
        for i in range(d[2] - d[1] + 1):
            src = "in%d.%s" % (sem, comps[i])
            self.emit("v%d = %s;" % (d[1] + i, "asuint(%s)" % src if kind == "float" else src))
            self.used_v.add(d[1] + i)

    def i_buffer_load_dword(self, ops, line):
        self.fetch(ops, line, 1, "R32_UINT", "uint")

    def i_buffer_load_dwordx2(self, ops, line):
        self.fetch(ops, line, 2, "R32G32_UINT", "uint")

    def i_buffer_load_dwordx3(self, ops, line):
        self.fetch(ops, line, 3, "R32G32B32_UINT", "uint")

    def i_buffer_load_dwordx4(self, ops, line):
        self.fetch(ops, line, 4, "R32G32B32A32_UINT", "uint")

    def i_tbuffer_load_format_xyzw(self, ops, line):
        m = re.search(r"format:\[(\w+)\]", line)
        if not m or m.group(1) not in TBUF_FMT:
            raise Unsupported(line)
        fmt, n, kind = TBUF_FMT[m.group(1)]
        self.fetch(ops, line, 4, fmt, kind)

    # ALU
    def vop2f(self, ops, expr):
        a, b = self.src(ops[1], True), self.src(ops[2], True)
        self.emit("%s = asuint(%s);" % (self.dst(ops[0]), expr % (a, b)))

    def i_v_mul_f32_e32(self, ops, line):
        self.vop2f(ops, "%s * %s")

    i_v_mul_f32_e64 = i_v_mul_f32_e32

    def i_v_add_f32_e32(self, ops, line):
        self.vop2f(ops, "%s + %s")

    i_v_add_f32_e64 = i_v_add_f32_e32

    def i_v_sub_f32_e32(self, ops, line):
        self.vop2f(ops, "%s - %s")

    def i_v_max_f32_e32(self, ops, line):
        self.vop2f(ops, "max(%s, %s)")

    def i_v_min_f32_e32(self, ops, line):
        self.vop2f(ops, "min(%s, %s)")

    def i_v_fmac_f32_e32(self, ops, line):
        d = self.dst(ops[0])
        self.emit("%s = asuint(mad(%s, %s, asfloat(%s)));" % (d, self.src(ops[1], True), self.src(ops[2], True), d))

    # ---- simple ALU, generated from (name, expression) tables ---------------------------------
    def _vop2u(self, ops, expr):
        a, b = self.src(ops[1]), self.src(ops[2])
        self.emit("%s = %s;" % (self.dst(ops[0]), expr.format(a=a, b=b)))

    def _vop2f(self, ops, expr):
        a, b = self.src(ops[1], True), self.src(ops[2], True)
        self.emit("%s = asuint(%s);" % (self.dst(ops[0]), expr.format(a=a, b=b)))

    def _vop1f(self, ops, expr):
        self.emit("%s = asuint(%s);" % (self.dst(ops[0]), expr.format(a=self.src(ops[1], True))))

    def _sop2(self, ops, expr):
        a, b = self.src(ops[1]), self.src(ops[2])
        self.sprov[reg_range(ops[0])[1]] = ("unknown",)
        self.emit("%s = %s;" % (self.dst(ops[0]), expr.format(a=a, b=b)))

    def i_v_lshlrev_b32_e32(self, ops, line):
        self._vop2u(ops, '({b} << ({a} & 31u))')

    def i_v_lshlrev_b32_e64(self, ops, line):
        self._vop2u(ops, '({b} << ({a} & 31u))')

    def i_v_lshlrev_b32(self, ops, line):
        self._vop2u(ops, '({b} << ({a} & 31u))')

    def i_v_lshrrev_b32_e32(self, ops, line):
        self._vop2u(ops, '({b} >> ({a} & 31u))')

    def i_v_lshrrev_b32_e64(self, ops, line):
        self._vop2u(ops, '({b} >> ({a} & 31u))')

    def i_v_lshrrev_b32(self, ops, line):
        self._vop2u(ops, '({b} >> ({a} & 31u))')

    def i_v_ashrrev_i32_e32(self, ops, line):
        self._vop2u(ops, '(uint)((int){b} >> ({a} & 31u))')

    def i_v_ashrrev_i32_e64(self, ops, line):
        self._vop2u(ops, '(uint)((int){b} >> ({a} & 31u))')

    def i_v_ashrrev_i32(self, ops, line):
        self._vop2u(ops, '(uint)((int){b} >> ({a} & 31u))')

    def i_v_and_b32_e32(self, ops, line):
        self._vop2u(ops, '({a} & {b})')

    def i_v_and_b32_e64(self, ops, line):
        self._vop2u(ops, '({a} & {b})')

    def i_v_and_b32(self, ops, line):
        self._vop2u(ops, '({a} & {b})')

    def i_v_or_b32_e32(self, ops, line):
        self._vop2u(ops, '({a} | {b})')

    def i_v_or_b32_e64(self, ops, line):
        self._vop2u(ops, '({a} | {b})')

    def i_v_or_b32(self, ops, line):
        self._vop2u(ops, '({a} | {b})')

    def i_v_xor_b32_e32(self, ops, line):
        self._vop2u(ops, '({a} ^ {b})')

    def i_v_xor_b32_e64(self, ops, line):
        self._vop2u(ops, '({a} ^ {b})')

    def i_v_xor_b32(self, ops, line):
        self._vop2u(ops, '({a} ^ {b})')

    def i_v_sub_nc_u32_e32(self, ops, line):
        self._vop2u(ops, '({a} - {b})')

    def i_v_sub_nc_u32_e64(self, ops, line):
        self._vop2u(ops, '({a} - {b})')

    def i_v_sub_nc_u32(self, ops, line):
        self._vop2u(ops, '({a} - {b})')

    def i_v_subrev_nc_u32_e32(self, ops, line):
        self._vop2u(ops, '({b} - {a})')

    def i_v_subrev_nc_u32_e64(self, ops, line):
        self._vop2u(ops, '({b} - {a})')

    def i_v_subrev_nc_u32(self, ops, line):
        self._vop2u(ops, '({b} - {a})')

    def i_v_mul_u32_u24_e32(self, ops, line):
        self._vop2u(ops, '(({a} & 0xffffffu) * ({b} & 0xffffffu))')

    def i_v_mul_u32_u24_e64(self, ops, line):
        self._vop2u(ops, '(({a} & 0xffffffu) * ({b} & 0xffffffu))')

    def i_v_mul_u32_u24(self, ops, line):
        self._vop2u(ops, '(({a} & 0xffffffu) * ({b} & 0xffffffu))')

    def i_v_min_u32_e32(self, ops, line):
        self._vop2u(ops, 'min({a}, {b})')

    def i_v_min_u32_e64(self, ops, line):
        self._vop2u(ops, 'min({a}, {b})')

    def i_v_min_u32(self, ops, line):
        self._vop2u(ops, 'min({a}, {b})')

    def i_v_max_u32_e32(self, ops, line):
        self._vop2u(ops, 'max({a}, {b})')

    def i_v_max_u32_e64(self, ops, line):
        self._vop2u(ops, 'max({a}, {b})')

    def i_v_max_u32(self, ops, line):
        self._vop2u(ops, 'max({a}, {b})')

    def i_v_mul_lo_u32_e32(self, ops, line):
        self._vop2u(ops, '({a} * {b})')

    def i_v_mul_lo_u32_e64(self, ops, line):
        self._vop2u(ops, '({a} * {b})')

    def i_v_mul_lo_u32(self, ops, line):
        self._vop2u(ops, '({a} * {b})')

    def i_v_mul_hi_u32_e32(self, ops, line):
        self._vop2u(ops, '(uint)(((uint64_t){a} * (uint64_t){b}) >> 32)')

    def i_v_mul_hi_u32_e64(self, ops, line):
        self._vop2u(ops, '(uint)(((uint64_t){a} * (uint64_t){b}) >> 32)')

    def i_v_mul_hi_u32(self, ops, line):
        self._vop2u(ops, '(uint)(((uint64_t){a} * (uint64_t){b}) >> 32)')

    def i_v_max_f32_e64(self, ops, line):
        self._vop2f(ops, 'max({a}, {b})')

    def i_v_min_f32_e64(self, ops, line):
        self._vop2f(ops, 'min({a}, {b})')

    def i_v_sub_f32_e64(self, ops, line):
        self._vop2f(ops, '({a} - {b})')

    def i_v_subrev_f32_e32(self, ops, line):
        self._vop2f(ops, '({b} - {a})')

    def i_v_subrev_f32_e64(self, ops, line):
        self._vop2f(ops, '({b} - {a})')

    def i_v_rcp_f32_e32(self, ops, line):
        self._vop1f(ops, '(1.0f / {a})')

    def i_v_rcp_f32_e64(self, ops, line):
        self._vop1f(ops, '(1.0f / {a})')

    def i_v_rsq_f32_e32(self, ops, line):
        self._vop1f(ops, 'rsqrt({a})')

    def i_v_rsq_f32_e64(self, ops, line):
        self._vop1f(ops, 'rsqrt({a})')

    def i_v_sqrt_f32_e32(self, ops, line):
        self._vop1f(ops, 'sqrt({a})')

    def i_v_sqrt_f32_e64(self, ops, line):
        self._vop1f(ops, 'sqrt({a})')

    def i_v_floor_f32_e32(self, ops, line):
        self._vop1f(ops, 'floor({a})')

    def i_v_floor_f32_e64(self, ops, line):
        self._vop1f(ops, 'floor({a})')

    def i_v_fract_f32_e32(self, ops, line):
        self._vop1f(ops, 'frac({a})')

    def i_v_fract_f32_e64(self, ops, line):
        self._vop1f(ops, 'frac({a})')

    def i_v_exp_f32_e32(self, ops, line):
        self._vop1f(ops, 'exp2({a})')

    def i_v_exp_f32_e64(self, ops, line):
        self._vop1f(ops, 'exp2({a})')

    def i_v_log_f32_e32(self, ops, line):
        self._vop1f(ops, 'log2({a})')

    def i_v_log_f32_e64(self, ops, line):
        self._vop1f(ops, 'log2({a})')

    def i_v_trunc_f32_e32(self, ops, line):
        self._vop1f(ops, 'trunc({a})')

    def i_v_trunc_f32_e64(self, ops, line):
        self._vop1f(ops, 'trunc({a})')

    def i_v_rndne_f32_e32(self, ops, line):
        self._vop1f(ops, 'round({a})')

    def i_v_rndne_f32_e64(self, ops, line):
        self._vop1f(ops, 'round({a})')

    def i_v_ceil_f32_e32(self, ops, line):
        self._vop1f(ops, 'ceil({a})')

    def i_v_ceil_f32_e64(self, ops, line):
        self._vop1f(ops, 'ceil({a})')

    def i_v_cvt_f32_u32_e32(self, ops, line):
        self._vop1f(ops, '(float)asuint({a})')

    def i_v_cvt_f32_u32_e64(self, ops, line):
        self._vop1f(ops, '(float)asuint({a})')

    def i_v_cvt_f32_i32_e32(self, ops, line):
        self._vop1f(ops, '(float)asint({a})')

    def i_v_cvt_f32_i32_e64(self, ops, line):
        self._vop1f(ops, '(float)asint({a})')

    def i_v_sin_f32_e32(self, ops, line):
        self._vop1f(ops, 'sin({a} * 6.2831853f)')

    def i_v_sin_f32_e64(self, ops, line):
        self._vop1f(ops, 'sin({a} * 6.2831853f)')

    def i_v_cos_f32_e32(self, ops, line):
        self._vop1f(ops, 'cos({a} * 6.2831853f)')

    def i_v_cos_f32_e64(self, ops, line):
        self._vop1f(ops, 'cos({a} * 6.2831853f)')

    def i_s_or_b32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, '({a} | {b})')

    def i_s_and_b32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, '({a} & {b})')

    def i_s_xor_b32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, '({a} ^ {b})')

    def i_s_mul_i32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, '({a} * {b})')

    def i_s_add_u32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, '({a} + {b})')

    def i_s_sub_u32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, '({a} - {b})')

    def i_s_lshr_b32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, '({a} >> ({b} & 31u))')

    def i_s_min_u32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, 'min({a}, {b})')

    def i_s_max_u32(self, ops, line):
        if ops[0].startswith('exec'):
            raise Unsupported(line)
        self._sop2(ops, 'max({a}, {b})')

    def i_s_brev_b32(self, ops, line):
        self.sprov[reg_range(ops[0])[1]] = ("unknown",)
        self.emit("%s = reversebits(%s);" % (self.dst(ops[0]), self.src(ops[1])))

    def i_s_setreg_imm32_b32(self, ops, line):
        pass   # mode register (rounding, denormals): the host defaults are used

    def i_v_cvt_i32_f32_e32(self, ops, line):
        self.emit("%s = (uint)(int)%s;" % (self.dst(ops[0]), self.src(ops[1], True)))

    def i_v_med3_f32(self, ops, line):
        a, b, c = (self.src(o, True) for o in ops[1:4])
        self.emit("%s = asuint(max(min(%s, %s), min(max(%s, %s), %s)));" % (self.dst(ops[0]), a, b, a, b, c))

    def i_v_mul_legacy_f32_e32(self, ops, line):
        a, b = self.src(ops[1], True), self.src(ops[2], True)
        self.emit("%s = asuint((%s == 0.0f || %s == 0.0f) ? 0.0f : %s * %s);" % (self.dst(ops[0]), a, b, a, b))

    i_v_mul_legacy_f32_e64 = i_v_mul_legacy_f32_e32

    def i_v_cvt_pkrtz_f16_f32_e32(self, ops, line):
        a, b = self.src(ops[1], True), self.src(ops[2], True)
        self.emit("%s = f32tof16(%s) | (f32tof16(%s) << 16);" % (self.dst(ops[0]), a, b))

    i_v_cvt_pkrtz_f16_f32_e64 = i_v_cvt_pkrtz_f16_f32_e32

    def i_v_interp_mov_f32_e32(self, ops, line):
        m = re.fullmatch(r"attr(\d+)\.([xyzw])", ops[2])
        if not m:
            raise Unsupported(line)
        n = int(m.group(1))
        self.attrs.add(n)
        self.emit("%s = asuint(attr%d.%s);" % (self.dst(ops[0]), n, m.group(2)))

    def i_v_fma_f32(self, ops, line):
        self.emit("%s = asuint(mad(%s, %s, %s));" % (self.dst(ops[0]), self.src(ops[1], True),
                                                      self.src(ops[2], True), self.src(ops[3], True)))

    def i_v_mov_b32_e32(self, ops, line):
        self.emit("%s = %s;" % (self.dst(ops[0]), self.src(ops[1])))

    def i_v_add_nc_u32_e32(self, ops, line):
        # only the vertex-index computation uses it here; the index itself is the IA's job
        if self.stage == "vs":
            return
        self.emit("%s = %s + %s;" % (self.dst(ops[0]), self.src(ops[1]), self.src(ops[2])))

    def fma_mix(self, ops, line, hi):
        m = re.search(r"op_sel_hi:\[(\d),(\d),(\d)\]", line)
        if "op_sel:" in line or not m:
            raise Unsupported(line)
        srcs = []
        for i, sel in enumerate(m.groups()):
            o = ops[1 + i].split()[0]
            neg = False
            mm = re.fullmatch(r"neg\((.+)\)", o)
            if mm:
                neg, o = True, mm.group(1)
            e = self.src(o)
            f = "f16tof32(%s & 0xffffu)" % e if sel == "1" else "asfloat(%s)" % e
            srcs.append("(-%s)" % f if neg else f)
        d = self.dst(ops[0])
        val = "f32tof16(mad(%s, %s, %s))" % tuple(srcs)
        if hi:
            self.emit("%s = (%s & 0xffffu) | (%s << 16);" % (d, d, val))
        else:
            self.emit("%s = (%s & 0xffff0000u) | %s;" % (d, d, val))

    def i_v_fma_mixlo_f16(self, ops, line):
        self.fma_mix(ops, line, False)

    def i_v_fma_mixhi_f16(self, ops, line):
        self.fma_mix(ops, line, True)

    # PS interpolation
    def i_v_interp_p1_f32_e32(self, ops, line):
        pass

    def i_v_interp_p2_f32_e32(self, ops, line):
        m = re.fullmatch(r"attr(\d+)\.([xyzw])", ops[2])
        if not m:
            raise Unsupported(line)
        n = int(m.group(1))
        self.attrs.add(n)
        self.emit("%s = asuint(attr%d.%s);" % (self.dst(ops[0]), n, m.group(2)))

    def i_image_sample(self, ops, line):
        d = reg_range(ops[0])
        c = reg_range(ops[1])
        t = self.sprov.get(reg_range(ops[2])[1])
        m = re.search(r"dmask:(0x[0-9a-f]+)", line)
        if not t or t[0] != "tex" or "dim:SQ_RSRC_IMG_2D" not in line or not m:
            raise Unsupported(line)
        mask = int(m.group(1), 16)
        comps = [c_ for i, c_ in enumerate("xyzw") if mask & (1 << i)]
        if len(comps) != d[2] - d[1] + 1:
            raise Unsupported("dmask and destination size differ: " + line)
        self.textures.add(t[1])
        self.used_v.update([c[1], c[1] + 1])
        fn = "SampleLevel(smp0, float2(asfloat(v%d), asfloat(v%d)), 0)" if line.startswith("image_sample_lz") else \
             "Sample(smp0, float2(asfloat(v%d), asfloat(v%d)))"
        self.emit("{ float4 r = tex%d.%s;" % (t[1], fn % (c[1], c[1] + 1)))
        for i, comp in enumerate(comps):
            self.emit("  v%d = asuint(r.%s);" % (d[1] + i, comp))
            self.used_v.add(d[1] + i)
        self.emit("}")

    i_image_sample_lz = i_image_sample

    def i_exp(self, ops, line):
        target = ops[0]
        vals = [o.split()[0] for o in ops[1:5]]
        compr = " compr" in line
        if compr:
            a, b = self.src(vals[0]), self.src(vals[2])
            ex = ["f16tof32(%s & 0xffffu)" % a, "f16tof32(%s >> 16)" % a,
                  "f16tof32(%s & 0xffffu)" % b, "f16tof32(%s >> 16)" % b]
        else:
            ex = ["0.0f" if v == "off" else self.src(v, True) for v in vals]
        # registers are reused after an export: take the values now
        name = "exp%d_%s" % (self.nexp, target)
        self.nexp += 1
        self.emit("float4 %s = float4(%s);" % (name, ", ".join(ex)))
        self.exports[target] = ["%s.%s" % (name, c) for c in "xyzw"]

    # ---- output -----------------------------------------------------------------
    def resources(self):
        out = []
        for cb in sorted(self.cbs):
            out.append("cbuffer CB%d : register(b%d, space100) { uint4 cb%d[4096]; };" % (cb, cb, cb))
            out.append("uint cb%d_word(uint w) { return cb%d[w >> 2][w & 3]; }" % (cb, cb))
        for t in sorted(self.textures):
            out.append("Texture2D<float4> tex%d : register(t%d, space100);" % (t, t))
        if self.textures:
            out.append("SamplerState smp0 : register(s0, space100);")
        return out

    def regs(self):
        decl = []
        for n in sorted(self.used_v):
            k = (n - 4) // 4
            if self.fetch_call and n >= 4 and k in self.fetch_attrs:
                decl.append("uint v%d = asuint(a%d.%s);" % (n, k, "xyzw"[(n - 4) % 4]))
            else:
                decl.append("uint v%d = 0;" % n)
        decl += ["uint s%d = 0;" % n for n in sorted(self.used_s)]
        for n, count in self.tmps:
            decl += ["uint t%d_%d = 0;" % (n, i) for i in range(count)]
        return ["    " + d for d in decl]


def build_vs(t):
    ins = ["float4 a%d : ATTR%d" % (k, k) for k in sorted(t.fetch_attrs)]
    for sem, fmt, slot, off, n, kind in t.inputs:
        ty = ("float%d" if kind == "float" else "uint%d") % n if n > 1 else ("float" if kind == "float" else "uint")
        ins.append("%s in%d : ATTR%d" % (ty, sem, sem))
    params = sorted(k for k in t.exports if k.startswith("param"))
    outs = ["float4 pos : SV_Position"] + ["float4 %s : PARAM%s" % (p, p[5:]) for p in params]
    src = t.resources()
    src.append("struct VSOut { %s; };" % "; ".join(outs))
    src.append("VSOut main(%s) {" % ", ".join(ins))
    src += t.regs() + t.lines
    src.append("    VSOut o;")
    pos = t.exports.get("pos0")
    if not pos:
        raise Unsupported("VS exports no position")
    src.append("    o.pos = float4(%s);" % ", ".join(pos))
    for p in params:
        src.append("    o.%s = float4(%s);" % (p, ", ".join(t.exports[p])))
    src.append("    return o;\n}")
    return "\n".join(src) + "\n", params


def build_ps(t, vs_params):
    for a in t.attrs:
        if "param%d" % a not in vs_params:
            raise Unsupported("PS reads attr%d that the VS does not export" % a)
    ins = ["float4 pos : SV_Position"] + ["float4 attr%s : PARAM%s" % (p[5:], p[5:]) for p in vs_params]
    if "mrt0" not in t.exports:
        raise Unsupported("PS exports no mrt0")
    src = t.resources()
    src.append("float4 main(%s) : SV_Target0 {" % ", ".join(ins))
    src += t.regs() + t.lines
    src.append("    return float4(%s);\n}" % ", ".join(t.exports["mrt0"]))
    return "\n".join(src) + "\n"


def fnv1a(data):
    h = 1469598103934665603
    for b in data:
        h = ((h ^ b) * 1099511628211) & 0xFFFFFFFFFFFFFFFF
    return "%016x" % h


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("vs")
    ap.add_argument("ps")
    ap.add_argument("--out", required=True)
    ap.add_argument("--dxc", help="command prefix that runs a Windows dxc.exe (e.g. a wine wrapper)")
    a = ap.parse_args()
    vsb, psb = open(a.vs, "rb").read(), open(a.ps, "rb").read()
    key = "%s_%s" % (fnv1a(vsb), fnv1a(psb))
    vt, pt = Translator("vs"), Translator("ps")
    vt.run(disassemble(vsb))
    pt.run(disassemble(psb))
    vs_src, params = build_vs(vt)
    ps_src = build_ps(pt, params)
    os.makedirs(a.out, exist_ok=True)
    base = os.path.join(a.out, key)
    open(base + ".vs.hlsl", "w").write(vs_src)
    open(base + ".ps.hlsl", "w").write(ps_src)
    with open(base + ".il", "w") as f:
        if vt.fetch_call:
            f.write("FETCH %d\n" % (max(vt.fetch_attrs) + 1 if vt.fetch_attrs else 0))
        for sem, fmt, slot, off, n, kind in vt.inputs:
            f.write("ATTR %d %d %d %d\n" % (sem, DXGI[fmt], slot, off))
        for cb in sorted(vt.cbs | pt.cbs):
            f.write("USE CB %d\n" % cb)
        for tex in sorted(vt.textures | pt.textures):
            f.write("USE TEX %d\n" % tex)
    if a.dxc:
        for st, prof in (("vs", "vs_6_0"), ("ps", "ps_6_0")):
            cmd = a.dxc.split() + ["-T", prof, "-E", "main", "-Fo", base + ".%s.dxil" % st, base + ".%s.hlsl" % st]
            r = subprocess.run(cmd, capture_output=True, text=True)
            err = "\n".join(l for l in (r.stdout + r.stderr).splitlines() if "fixme" not in l)
            if r.returncode or not os.path.exists(base + ".%s.dxil" % st):
                sys.exit("dxc failed for %s:\n%s" % (st, err))
    print(key)


if __name__ == "__main__":
    try:
        main()
    except Unsupported as e:
        sys.exit("unsupported: %s" % e)
