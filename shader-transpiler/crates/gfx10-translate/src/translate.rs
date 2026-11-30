//! GFX10.3 vertex and pixel shaders to HLSL, one rule per instruction.
//!
//! A port of the prototype `scripts/console-shader/translate.py`, which stays as the reference:
//! for the same input this module emits the same HLSL. Model (inferences from the console
//! compiler's listings for BetterXen's own HLSL and from the target build; AGENTS.md section 6):
//!
//! * VS user data: s[0:1] = vertex-buffer descriptor table (16-byte V#s), s2 = base vertex.
//!   Both stages: s8 = 32-bit pointer to root parameter 0's descriptor table (32-byte entries).
//! * A buffer V# loaded from the root table is a constant buffer; an 8-dword T# is a texture.
//! * A VS that starts with `s_swappc_b64 s[4:5], s[4:5]` calls the vertex-fetch subroutine the
//!   console runtime builds from the input layout: input element k arrives in v[4+4k : 7+4k].
//! * PS v0:v1 are barycentrics; `v_interp_p2 ... attrN.c` is attribute N, component c.
//! * VS `exp paramN` pairs with PS `attrN`; `exp pos0` is the position.
//!
//! HLSL resources use register space 100; the shim widens each title root signature with
//! overlapping ranges in that space so table entry k is register k. Only straight-line code with
//! the instructions below is accepted; anything else is refused with the reason.
//!
//! Adding an instruction: an entry in one of the family tables ([`VOP2_UINT`], [`VOP2_FLOAT`],
//! [`VOP1_FLOAT`], [`SOP2_UINT`]) when it fits one, otherwise an arm in [`Translator::step`].
//! Each needs a test in tests/translate.rs.

use crate::decode::{Format, Inst, Operand};
use crate::opcodes::BUF_FORMATS;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsupported(pub String);

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unsupported {}

fn refuse<T>(why: impl Into<String>) -> Result<T, Unsupported> {
    Err(Unsupported(why.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Pixel,
}

/// Where a scalar register's value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Prov {
    Sgpr(u16),
    Imm(u32),
    Unknown,
    /// Loaded through a descriptor whose own origin is not modelled (sampler tables).
    Smp(String),
    VertexBuffer(u32),
    ConstantBuffer(u32),
    Texture(u32),
    CbWord(u32, u32),
}

/// A vertex input element the host input layout provides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputElement {
    pub semantic: usize,
    pub format: &'static str,
    pub slot: u32,
    pub offset: u32,
    pub components: usize,
    pub float: bool,
}

/// DXGI format numbers of the input-element formats.
pub fn dxgi(format: &str) -> u32 {
    match format {
        "R32_UINT" => 42,
        "R32G32_UINT" => 17,
        "R32G32B32_UINT" => 7,
        "R32G32B32A32_UINT" => 3,
        "R8G8B8A8_UNORM" => 28,
        "R16G16_FLOAT" => 34,
        "R16G16B16A16_FLOAT" => 10,
        "R32G32_FLOAT" => 16,
        _ => 0,
    }
}

/// tbuffer formats with a host input format: (buffer format, DXGI name, components, float).
const TBUF_FORMATS: &[(&str, &str, usize, bool)] = &[
    ("BUF_FMT_8_8_8_8_UNORM", "R8G8B8A8_UNORM", 4, true),
    ("BUF_FMT_16_16_FLOAT", "R16G16_FLOAT", 2, true),
    ("BUF_FMT_16_16_16_16_FLOAT", "R16G16B16A16_FLOAT", 4, true),
    ("BUF_FMT_32_32_FLOAT", "R32G32_FLOAT", 2, true),
];

/// Two-source integer operations: `{a}`, `{b}` are uint expressions. The names cover the VOP2
/// (`_e32`), VOP3 (`_e64`) and VOP3-only (no suffix) forms.
pub const VOP2_UINT: &[(&str, &str)] = &[
    ("v_lshlrev_b32", "({b} << ({a} & 31u))"),
    ("v_lshrrev_b32", "({b} >> ({a} & 31u))"),
    ("v_ashrrev_i32", "(uint)((int){b} >> ({a} & 31u))"),
    ("v_and_b32", "({a} & {b})"),
    ("v_or_b32", "({a} | {b})"),
    ("v_xor_b32", "({a} ^ {b})"),
    ("v_sub_nc_u32", "({a} - {b})"),
    ("v_subrev_nc_u32", "({b} - {a})"),
    ("v_mul_u32_u24", "(({a} & 0xffffffu) * ({b} & 0xffffffu))"),
    ("v_min_u32", "min({a}, {b})"),
    ("v_max_u32", "max({a}, {b})"),
    ("v_mul_lo_u32", "({a} * {b})"),
    (
        "v_mul_hi_u32",
        "(uint)(((uint64_t){a} * (uint64_t){b}) >> 32)",
    ),
];

/// Two-source float operations: `{a}`, `{b}` are float expressions. `(name, e32 form, e64 form)`:
/// the prototype printed some VOP3 forms with extra parentheses, kept for identical output.
pub const VOP2_FLOAT: &[(&str, &str, &str)] = &[
    ("v_mul_f32", "{a} * {b}", "{a} * {b}"),
    ("v_add_f32", "{a} + {b}", "{a} + {b}"),
    ("v_sub_f32", "{a} - {b}", "({a} - {b})"),
    ("v_subrev_f32", "({b} - {a})", "({b} - {a})"),
    ("v_max_f32", "max({a}, {b})", "max({a}, {b})"),
    ("v_min_f32", "min({a}, {b})", "min({a}, {b})"),
];

/// One-source float operations: `{a}` is a float expression. v_sin/v_cos take turns (x 2pi).
pub const VOP1_FLOAT: &[(&str, &str)] = &[
    ("v_rcp_f32", "(1.0f / {a})"),
    ("v_rsq_f32", "rsqrt({a})"),
    ("v_sqrt_f32", "sqrt({a})"),
    ("v_floor_f32", "floor({a})"),
    ("v_fract_f32", "frac({a})"),
    ("v_exp_f32", "exp2({a})"),
    ("v_log_f32", "log2({a})"),
    ("v_trunc_f32", "trunc({a})"),
    ("v_rndne_f32", "round({a})"),
    ("v_ceil_f32", "ceil({a})"),
    ("v_cvt_f32_u32", "(float)asuint({a})"),
    ("v_cvt_f32_i32", "(float)asint({a})"),
    ("v_sin_f32", "sin({a} * 6.2831853f)"),
    ("v_cos_f32", "cos({a} * 6.2831853f)"),
];

/// Two-source scalar operations on uint expressions; the destination's provenance is unknown.
pub const SOP2_UINT: &[(&str, &str)] = &[
    ("s_or_b32", "({a} | {b})"),
    ("s_and_b32", "({a} & {b})"),
    ("s_xor_b32", "({a} ^ {b})"),
    ("s_mul_i32", "({a} * {b})"),
    ("s_add_u32", "({a} + {b})"),
    ("s_sub_u32", "({a} - {b})"),
    ("s_lshr_b32", "({a} >> ({b} & 31u))"),
    ("s_min_u32", "min({a}, {b})"),
    ("s_max_u32", "max({a}, {b})"),
];

/// Instructions with no HLSL counterpart (scheduling, waits, helper-lane bookkeeping).
const IGNORED: &[&str] = &[
    "s_waitcnt",
    "s_clause",
    "s_inst_prefetch",
    "s_setprio",
    "s_nop",
    "s_wqm_b64",
    "s_wqm_b32",
    "s_endpgm",
    "v_nop",
];

/// The execution mask register of a 64-lane (`exec`) or 32-lane (`exec_lo`) wave.
fn is_exec(op: &Operand) -> bool {
    matches!(op, Operand::Special("exec" | "exec_lo"))
}

fn base_name(name: &str) -> (&str, &str) {
    if let Some(b) = name.strip_suffix("_e32") {
        (b, "_e32")
    } else if let Some(b) = name.strip_suffix("_e64") {
        (b, "_e64")
    } else {
        (name, "")
    }
}

fn fill(template: &str, a: &str, b: &str) -> String {
    template.replace("{a}", a).replace("{b}", b)
}

pub struct Translator {
    pub stage: Stage,
    lines: Vec<String>,
    sprov: HashMap<u16, Prov>,
    pub cbs: BTreeSet<u32>,
    pub textures: BTreeSet<u32>,
    pub inputs: Vec<InputElement>,
    pub attrs: BTreeSet<u32>,
    exports: BTreeMap<String, Vec<String>>,
    used_v: BTreeSet<u16>,
    used_s: BTreeSet<u16>,
    written_v: BTreeSet<u16>,
    pub fetch_call: bool,
    pub fetch_attrs: BTreeSet<u16>,
    nexp: usize,
    ntmp: usize,
    tmps: Vec<(usize, usize)>,
}

impl Translator {
    pub fn new(stage: Stage) -> Self {
        Translator {
            stage,
            lines: Vec::new(),
            sprov: HashMap::new(),
            cbs: BTreeSet::new(),
            textures: BTreeSet::new(),
            inputs: Vec::new(),
            attrs: BTreeSet::new(),
            exports: BTreeMap::new(),
            used_v: BTreeSet::new(),
            used_s: BTreeSet::new(),
            written_v: BTreeSet::new(),
            fetch_call: false,
            fetch_attrs: BTreeSet::new(),
            nexp: 0,
            ntmp: 0,
            tmps: Vec::new(),
        }
    }

    fn emit(&mut self, s: impl AsRef<str>) {
        self.lines.push(format!("    {}", s.as_ref()));
    }

    /// HLSL uint expression for a 32-bit source operand; `float` wraps it in asfloat.
    fn src(&mut self, op: &Operand, neg: bool, float: bool) -> Result<String, Unsupported> {
        let e = match *op {
            Operand::Sgpr { n, count: 1 } => {
                self.used_s.insert(n);
                format!("s{n}")
            }
            Operand::Vgpr { n, count: 1 } => {
                self.used_v.insert(n);
                if self.fetch_call && n >= 4 && !self.written_v.contains(&n) {
                    self.fetch_attrs.insert((n - 4) / 4);
                }
                format!("v{n}")
            }
            Operand::Float(text, _) => format!("asuint({text}f)"),
            Operand::Literal(v) => format!("0x{v:x}u"),
            Operand::Int(v) => format!("{}u", v as u32),
            _ => return refuse(format!("operand {op}")),
        };
        let e = if neg {
            format!("(asuint(-asfloat({e})))")
        } else {
            e
        };
        Ok(if float { format!("asfloat({e})") } else { e })
    }

    /// Source `i` (counting from the instruction's first source) with its VOP3 neg bit.
    fn source(&mut self, inst: &Inst, i: usize, float: bool) -> Result<String, Unsupported> {
        let at = if matches!(inst.format, Format::Vop3 | Format::Vop3p) {
            inst.first_src + i
        } else {
            1 + i
        };
        let neg = inst.format == Format::Vop3 && inst.mods.neg & (1 << i) != 0;
        let op = inst
            .ops
            .get(at)
            .ok_or_else(|| Unsupported(format!("missing source in '{inst}'")))?
            .clone();
        self.src(&op, neg, float)
    }

    fn dst(&mut self, op: &Operand) -> Result<String, Unsupported> {
        match *op {
            Operand::Sgpr { n, count: 1 } => {
                self.used_s.insert(n);
                Ok(format!("s{n}"))
            }
            Operand::Vgpr { n, count: 1 } => {
                self.used_v.insert(n);
                self.written_v.insert(n);
                Ok(format!("v{n}"))
            }
            _ => refuse(format!("destination {op}")),
        }
    }

    pub fn run(&mut self, insts: &[Inst]) -> Result<(), Unsupported> {
        for inst in insts {
            if IGNORED.contains(&inst.name) {
                continue;
            }
            if inst.ext.is_some() {
                let shown = inst.to_string();
                let name = shown.split(' ').next().unwrap_or(inst.name);
                return refuse(format!(
                    "instruction '{name}' (SDWA/DPP forms are not translated yet)"
                ));
            }
            if inst.format == Format::Vop3 {
                let m = &inst.mods;
                if m.clamp || m.omod != 0 || m.op_sel != 0 || m.abs != 0 {
                    return refuse(format!("modifier in '{inst}'"));
                }
            }
            self.step(inst)?;
        }
        Ok(())
    }

    fn table_of(&self, base: &Operand) -> Result<&'static str, Unsupported> {
        let Some((n, _)) = base.sgpr() else {
            return refuse(format!("descriptor load from {base}"));
        };
        let p = self.sprov.get(&n).cloned().unwrap_or(Prov::Sgpr(n));
        if p == Prov::Sgpr(0) && self.stage == Stage::Vertex {
            return Ok("vbtable");
        }
        if p == Prov::Sgpr(8) {
            return Ok("root0");
        }
        refuse(format!("descriptor load from '{base}' (provenance {p:?})"))
    }

    fn smem_load(&mut self, inst: &Inst, ndw: u16) -> Result<(), Unsupported> {
        let (d, _) = inst.ops[0]
            .sgpr()
            .ok_or_else(|| Unsupported(format!("destination in '{inst}'")))?;
        let table = match self.table_of(&inst.ops[1]) {
            Ok(t) => t,
            Err(e) => {
                if ndw != 4 {
                    return Err(e);
                }
                for i in 0..ndw {
                    self.sprov.insert(d + i, Prov::Smp(inst.ops[1].to_string()));
                }
                return Ok(());
            }
        };
        let off = match inst.ops[2] {
            Operand::Imm(off) => off as u32,
            Operand::Special("null") => 0, // no offset
            _ => return refuse(format!("register offset in '{inst}'")),
        };
        let prov = if table == "vbtable" {
            Prov::VertexBuffer(off / 16)
        } else if ndw == 4 {
            Prov::ConstantBuffer(off / 32)
        } else if ndw == 8 {
            Prov::Texture(off / 32)
        } else {
            return refuse(format!("'{inst}'"));
        };
        for i in 0..ndw {
            self.sprov.insert(d + i, prov.clone());
        }
        Ok(())
    }

    fn s_buffer_load(&mut self, inst: &Inst, ndw: u32) -> Result<(), Unsupported> {
        let (d, _) = inst.ops[0]
            .sgpr()
            .ok_or_else(|| Unsupported(format!("destination in '{inst}'")))?;
        let (desc, _) = inst.ops[1]
            .sgpr()
            .ok_or_else(|| Unsupported(format!("descriptor in '{inst}'")))?;
        let cb = match self.sprov.get(&desc) {
            Some(Prov::ConstantBuffer(cb)) => *cb,
            p => return refuse(format!("s_buffer_load from {p:?}")),
        };
        self.cbs.insert(cb);
        let off = match inst.ops[2] {
            Operand::Imm(off) => off,
            Operand::Special("null") => 0, // no offset
            _ => return refuse(format!("register offset in '{inst}'")),
        };
        for i in 0..ndw {
            let word = off as u32 / 4 + i;
            let reg = d + i as u16;
            self.sprov.insert(reg, Prov::CbWord(cb, word));
            self.emit(format!("s{reg} = cb{cb}_word({word});"));
            self.used_s.insert(reg);
        }
        Ok(())
    }

    fn fetch(&mut self, inst: &Inst, format: &'static str, float: bool) -> Result<(), Unsupported> {
        if !inst.mods.idxen || inst.mods.offen {
            return refuse(format!("'{inst}'"));
        }
        let (d, count) = inst.ops[0]
            .vgpr()
            .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
        let rsrc = inst.ops[2].sgpr().map(|(n, _)| n).unwrap_or(u16::MAX);
        if let Some(Prov::ConstantBuffer(cb)) = self.sprov.get(&rsrc).cloned()
            && inst.mods.offset == 0
        {
            // An indexed load from a buffer bound through the root table: element i is 16 bytes.
            self.cbs.insert(cb);
            let idx = self.src(&inst.ops[1].clone(), false, false)?;
            let t = self.ntmp;
            for i in 0..usize::from(count) {
                self.emit(format!(
                    "t{t}_{i} = cb{cb}[{idx}].{};",
                    ["x", "y", "z", "w"][i]
                ));
            }
            for i in 0..usize::from(count) {
                let dst = self.dst(&Operand::Vgpr {
                    n: d + i as u16,
                    count: 1,
                })?;
                self.emit(format!("{dst} = t{t}_{i};"));
            }
            self.tmps.push((t, usize::from(count)));
            self.ntmp += 1;
            return Ok(());
        }
        let slot = match self.sprov.get(&rsrc) {
            Some(Prov::VertexBuffer(slot)) => *slot,
            p => return refuse(format!("vertex fetch through {p:?}")),
        };
        let semantic = self.inputs.len();
        let components = usize::from(count);
        self.inputs.push(InputElement {
            semantic,
            format,
            slot,
            offset: inst.mods.offset,
            components,
            float,
        });
        for i in 0..components {
            let src = format!("in{semantic}.{}", ["x", "y", "z", "w"][i]);
            let reg = d + i as u16;
            self.emit(format!(
                "v{reg} = {};",
                if float { format!("asuint({src})") } else { src }
            ));
            self.used_v.insert(reg);
        }
        Ok(())
    }

    fn sop2(&mut self, inst: &Inst, template: &str) -> Result<(), Unsupported> {
        if matches!(inst.ops[0], Operand::Special(s) if s.starts_with("exec")) {
            return refuse(format!("'{inst}'"));
        }
        let a = self.source(inst, 0, false)?;
        let b = self.source(inst, 1, false)?;
        if let Some((n, _)) = inst.ops[0].sgpr() {
            self.sprov.insert(n, Prov::Unknown);
        }
        let d = self.dst(&inst.ops[0])?;
        self.emit(format!("{d} = {};", fill(template, &a, &b)));
        Ok(())
    }

    fn step(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        let name = inst.name;
        let (base, suffix) = base_name(name);
        let ops = &inst.ops;

        if let Some(&(_, t)) = VOP2_UINT.iter().find(|(n, _)| *n == base) {
            let a = self.source(inst, 0, false)?;
            let b = self.source(inst, 1, false)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!("{d} = {};", fill(t, &a, &b)));
            return Ok(());
        }
        if let Some(&(_, t32, t64)) = VOP2_FLOAT.iter().find(|(n, _, _)| *n == base)
            && !suffix.is_empty()
        {
            let a = self.source(inst, 0, true)?;
            let b = self.source(inst, 1, true)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!(
                "{d} = asuint({});",
                fill(if suffix == "_e64" { t64 } else { t32 }, &a, &b)
            ));
            return Ok(());
        }
        if let Some(&(_, t)) = VOP1_FLOAT.iter().find(|(n, _)| *n == base)
            && !suffix.is_empty()
        {
            let a = self.source(inst, 0, true)?;
            let d = self.dst(&ops[0])?;
            self.emit(format!("{d} = asuint({});", fill(t, &a, "")));
            return Ok(());
        }
        // `s_and_b32 exec_lo, exec_lo, sN`: the 32-lane form of the mask restore below.
        if name == "s_and_b32" && is_exec(&ops[0]) && is_exec(&ops[1]) {
            return Ok(());
        }
        if let Some(&(_, t)) = SOP2_UINT.iter().find(|(n, _)| *n == name) {
            return self.sop2(inst, t);
        }

        match name {
            "s_mov_b32" => {
                if ops[0] == Operand::Special("m0") {
                    return Ok(());
                }
                // Saving the 32-lane execution mask before s_wqm_b32 (as s_mov_b64 does for exec).
                if is_exec(&ops[1]) {
                    if let Some((n, _)) = ops[0].sgpr() {
                        self.sprov.insert(n, Prov::Unknown);
                    }
                    return Ok(());
                }
                let r = ops[0]
                    .sgpr()
                    .map(|(n, _)| n)
                    .ok_or_else(|| Unsupported(format!("destination in '{inst}'")))?;
                let p = match ops[1] {
                    Operand::Sgpr { n, .. } => self.sprov.get(&n).cloned().unwrap_or(Prov::Sgpr(n)),
                    Operand::Int(v) => Prov::Imm(v as u32),
                    Operand::Literal(v) => Prov::Imm(v),
                    _ => Prov::Unknown,
                };
                self.sprov.insert(r, p);
                let s = self.source(inst, 0, false)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = {s};"));
            }
            "s_swappc_b64" => {
                // The call to the vertex-fetch subroutine: on return, input element k is in
                // v[4+4k : 7+4k]. The host input assembler does the fetch.
                let pair = Operand::Sgpr { n: 4, count: 2 };
                if self.stage != Stage::Vertex
                    || !self.lines.is_empty()
                    || ops[0] != pair
                    || ops[1] != pair
                {
                    return refuse(format!("'{inst}'"));
                }
                self.fetch_call = true;
            }
            "s_mov_b64" => {
                if matches!(ops[0], Operand::Special("exec"))
                    || matches!(ops[1], Operand::Special("exec"))
                {
                    return Ok(());
                }
                let (d, _) = ops[0]
                    .sgpr()
                    .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
                match ops[1] {
                    Operand::Sgpr { n, .. } => {
                        for i in 0..2 {
                            let p = self
                                .sprov
                                .get(&(n + i))
                                .cloned()
                                .unwrap_or(Prov::Sgpr(n + i));
                            self.sprov.insert(d + i, p);
                        }
                    }
                    Operand::Int(v) => {
                        let v = i64::from(v) as u64;
                        self.sprov.insert(d, Prov::Imm(v as u32));
                        self.sprov.insert(d + 1, Prov::Imm((v >> 32) as u32));
                    }
                    Operand::Literal(v) => {
                        self.sprov.insert(d, Prov::Imm(v));
                        self.sprov.insert(d + 1, Prov::Imm(0));
                    }
                    _ => return refuse(format!("'{inst}'")),
                }
            }
            "s_and_b64" => {
                // `s_and_b64 exec, exec, s[n:n+1]` restores the execution mask saved before
                // s_wqm_b64 (helper-pixel bookkeeping); it has no HLSL counterpart.
                if !matches!(ops[0], Operand::Special("exec"))
                    || !matches!(ops[1], Operand::Special("exec"))
                {
                    return refuse(format!("'{inst}'"));
                }
            }
            "s_movk_i32" => {
                // SIMM16 is sign-extended (the prototype read it unsigned).
                let Operand::Imm(v) = ops[1] else {
                    return refuse(format!("'{inst}'"));
                };
                let v = i32::from(v as u16 as i16) as u32;
                if let Some((n, _)) = ops[0].sgpr() {
                    self.sprov.insert(n, Prov::Imm(v));
                }
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = {v}u;"));
            }
            "s_lshl_b32" => {
                if let Some((n, _)) = ops[0].sgpr() {
                    self.sprov.insert(n, Prov::Unknown);
                }
                let a = self.source(inst, 0, false)?;
                let b = self.source(inst, 1, false)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = {a} << ({b} & 31u);"));
            }
            "s_bfe_u32" => {} // masks the high half of a copied table pointer; provenance is unchanged
            "s_load_dwordx4" => self.smem_load(inst, 4)?,
            "s_load_dwordx8" => self.smem_load(inst, 8)?,
            "s_buffer_load_dword" => self.s_buffer_load(inst, 1)?,
            "s_buffer_load_dwordx2" => self.s_buffer_load(inst, 2)?,
            "s_buffer_load_dwordx4" => self.s_buffer_load(inst, 4)?,
            "s_buffer_load_dwordx8" => self.s_buffer_load(inst, 8)?,
            "s_buffer_load_dwordx16" => self.s_buffer_load(inst, 16)?,
            "buffer_load_dword" => self.fetch(inst, "R32_UINT", false)?,
            "buffer_load_dwordx2" => self.fetch(inst, "R32G32_UINT", false)?,
            "buffer_load_dwordx3" => self.fetch(inst, "R32G32B32_UINT", false)?,
            "buffer_load_dwordx4" => self.fetch(inst, "R32G32B32A32_UINT", false)?,
            "tbuffer_load_format_xyzw" => {
                let buf = BUF_FORMATS
                    .iter()
                    .find(|(v, _)| *v == u16::from(inst.mods.buf_format))
                    .map(|(_, n)| *n);
                let Some(&(_, format, _, float)) =
                    TBUF_FORMATS.iter().find(|(b, ..)| Some(*b) == buf)
                else {
                    return refuse(format!("'{inst}'"));
                };
                self.fetch(inst, format, float)?;
            }
            "v_fmac_f32_e32" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                self.emit(format!("{d} = asuint(mad({a}, {b}, asfloat({d})));"));
            }
            "s_brev_b32" => {
                if let Some((n, _)) = ops[0].sgpr() {
                    self.sprov.insert(n, Prov::Unknown);
                }
                let a = self.source(inst, 0, false)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = reversebits({a});"));
            }
            "s_setreg_imm32_b32" => {} // mode register (rounding, denormals): the host defaults are used
            "v_cvt_i32_f32_e32" => {
                let a = self.source(inst, 0, true)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = (uint)(int){a};"));
            }
            "v_med3_f32" => {
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let c = self.source(inst, 2, true)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!(
                    "{d} = asuint(max(min({a}, {b}), min(max({a}, {b}), {c})));"
                ));
            }
            "v_mul_legacy_f32_e32" | "v_mul_legacy_f32_e64" => {
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!(
                    "{d} = asuint(({a} == 0.0f || {b} == 0.0f) ? 0.0f : {a} * {b});"
                ));
            }
            "v_cvt_pkrtz_f16_f32_e32" | "v_cvt_pkrtz_f16_f32_e64" => {
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let d = self.dst(&ops[0])?;
                self.emit(format!("{d} = f32tof16({a}) | (f32tof16({b}) << 16);"));
            }
            "v_interp_mov_f32_e32" | "v_interp_p2_f32_e32" => {
                let Operand::Attr { n, chan } = ops[2] else {
                    return refuse(format!("'{inst}'"));
                };
                self.attrs.insert(u32::from(n));
                let d = self.dst(&ops[0])?;
                self.emit(format!(
                    "{d} = asuint(attr{n}.{});",
                    ["x", "y", "z", "w"][usize::from(chan)]
                ));
            }
            "v_interp_p1_f32_e32" => {}
            // Multiply-add. v_mac/v_mad (GFX10.1 forms the console compiler still emits) are
            // unfused and v_fma* fused; HLSL `mad` lets the compiler choose, as for v_fma_f32.
            "v_mac_f32_e32" | "v_mac_f32_e64" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                self.emit(format!("{d} = asuint(mad({a}, {b}, asfloat({d})));"));
            }
            // D = S0 * S1 + K (madak/fmaak) and D = S0 * K + S1 (madmk/fmamk): the operands are
            // already in that order (the literal K printed where it is used).
            "v_mad_f32" | "v_madak_f32" | "v_madmk_f32" | "v_fmaak_f32" | "v_fmamk_f32" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let c = self.source(inst, 2, true)?;
                self.emit(format!("{d} = asuint(mad({a}, {b}, {c}));"));
            }
            "v_fma_f32" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, true)?;
                let b = self.source(inst, 1, true)?;
                let c = self.source(inst, 2, true)?;
                self.emit(format!("{d} = asuint(mad({a}, {b}, {c}));"));
            }
            "v_mov_b32_e32" => {
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, false)?;
                self.emit(format!("{d} = {a};"));
            }
            "v_add_nc_u32_e32" => {
                // In a VS only the vertex-index computation uses it; the index is the IA's job.
                if self.stage == Stage::Vertex {
                    return Ok(());
                }
                let d = self.dst(&ops[0])?;
                let a = self.source(inst, 0, false)?;
                let b = self.source(inst, 1, false)?;
                self.emit(format!("{d} = {a} + {b};"));
            }
            "v_fma_mixlo_f16" | "v_fma_mixhi_f16" => {
                self.fma_mix(inst, name == "v_fma_mixhi_f16")?
            }
            "image_sample" | "image_sample_lz" => self.image_sample(inst)?,
            "exp" => self.export(inst)?,
            _ => return refuse(format!("instruction '{inst}'")),
        }
        Ok(())
    }

    fn fma_mix(&mut self, inst: &Inst, hi: bool) -> Result<(), Unsupported> {
        if inst.mods.op_sel != 0 || inst.mods.neg_hi != 0 || inst.mods.clamp {
            return refuse(format!("'{inst}'"));
        }
        let mut srcs = Vec::new();
        for i in 0..3 {
            let e = self.source(inst, i, false)?;
            let f = if inst.mods.op_sel_hi & (1 << i) != 0 {
                format!("f16tof32({e} & 0xffffu)")
            } else {
                format!("asfloat({e})")
            };
            srcs.push(if inst.mods.neg & (1 << i) != 0 {
                format!("(-{f})")
            } else {
                f
            });
        }
        let d = self.dst(&inst.ops[0])?;
        let val = format!("f32tof16(mad({}, {}, {}))", srcs[0], srcs[1], srcs[2]);
        if hi {
            self.emit(format!("{d} = ({d} & 0xffffu) | ({val} << 16);"));
        } else {
            self.emit(format!("{d} = ({d} & 0xffff0000u) | {val};"));
        }
        Ok(())
    }

    fn image_sample(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        let (d, count) = inst.ops[0]
            .vgpr()
            .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
        let (c, _) = inst.ops[1]
            .vgpr()
            .ok_or_else(|| Unsupported(format!("'{inst}'")))?;
        let rsrc = inst.ops[2].sgpr().map(|(n, _)| n).unwrap_or(u16::MAX);
        let tex = match self.sprov.get(&rsrc) {
            Some(Prov::Texture(t)) if inst.mods.dim == 1 && inst.mods.dmask != 0 => *t,
            _ => return refuse(format!("'{inst}'")),
        };
        let comps: Vec<&str> = (0..4)
            .filter(|i| inst.mods.dmask & (1 << i) != 0)
            .map(|i| ["x", "y", "z", "w"][i])
            .collect();
        if comps.len() != usize::from(count) {
            return refuse(format!("dmask and destination size differ: '{inst}'"));
        }
        self.textures.insert(tex);
        self.used_v.insert(c);
        self.used_v.insert(c + 1);
        let coords = format!("float2(asfloat(v{c}), asfloat(v{}))", c + 1);
        let call = if inst.name == "image_sample_lz" {
            format!("SampleLevel(smp0, {coords}, 0)")
        } else {
            format!("Sample(smp0, {coords})")
        };
        self.emit(format!("{{ float4 r = tex{tex}.{call};"));
        for (i, comp) in comps.iter().enumerate() {
            let reg = d + i as u16;
            self.emit(format!("  v{reg} = asuint(r.{comp});"));
            self.used_v.insert(reg);
        }
        self.emit("}");
        Ok(())
    }

    fn export(&mut self, inst: &Inst) -> Result<(), Unsupported> {
        let target = inst.ops[0].to_string();
        let vals: Vec<Operand> = inst.ops[1..5].to_vec();
        let ex: Vec<String> = if inst.mods.compr {
            // Each enabled half exports two 16-bit values; a disabled half exports zeros.
            let mut ex = Vec::new();
            for half in [&vals[0], &vals[2]] {
                if *half == Operand::Off {
                    ex.extend(["0.0f".to_string(), "0.0f".to_string()]);
                } else {
                    let h = self.src(half, false, false)?;
                    ex.push(format!("f16tof32({h} & 0xffffu)"));
                    ex.push(format!("f16tof32({h} >> 16)"));
                }
            }
            ex
        } else {
            let mut ex = Vec::new();
            for v in &vals {
                ex.push(if *v == Operand::Off {
                    "0.0f".to_string()
                } else {
                    self.src(v, false, true)?
                });
            }
            ex
        };
        // Registers are reused after an export: take the values now.
        let name = format!("exp{}_{target}", self.nexp);
        self.nexp += 1;
        self.emit(format!("float4 {name} = float4({});", ex.join(", ")));
        self.exports.insert(
            target,
            ["x", "y", "z", "w"]
                .iter()
                .map(|c| format!("{name}.{c}"))
                .collect(),
        );
        Ok(())
    }

    fn resources(&self) -> Vec<String> {
        let mut out = Vec::new();
        for cb in &self.cbs {
            out.push(format!(
                "cbuffer CB{cb} : register(b{cb}, space100) {{ uint4 cb{cb}[4096]; }};"
            ));
            out.push(format!(
                "uint cb{cb}_word(uint w) {{ return cb{cb}[w >> 2][w & 3]; }}"
            ));
        }
        for t in &self.textures {
            out.push(format!(
                "Texture2D<float4> tex{t} : register(t{t}, space100);"
            ));
        }
        if !self.textures.is_empty() {
            out.push("SamplerState smp0 : register(s0, space100);".into());
        }
        out
    }

    fn regs(&self) -> Vec<String> {
        let mut decl = Vec::new();
        for &n in &self.used_v {
            if self.fetch_call && n >= 4 && self.fetch_attrs.contains(&((n - 4) / 4)) {
                decl.push(format!(
                    "uint v{n} = asuint(a{}.{});",
                    (n - 4) / 4,
                    ["x", "y", "z", "w"][usize::from((n - 4) % 4)]
                ));
            } else {
                decl.push(format!("uint v{n} = 0;"));
            }
        }
        decl.extend(self.used_s.iter().map(|n| format!("uint s{n} = 0;")));
        for &(n, count) in &self.tmps {
            decl.extend((0..count).map(|i| format!("uint t{n}_{i} = 0;")));
        }
        decl.into_iter().map(|d| format!("    {d}")).collect()
    }
}

/// HLSL for a translated pair, and the host pipeline description the shim needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Translation {
    pub vs_hlsl: String,
    pub ps_hlsl: String,
    /// The `.il` text: FETCH, ATTR, USE CB and USE TEX lines.
    pub layout: String,
}

pub fn build_vs(t: &Translator) -> Result<(String, Vec<String>), Unsupported> {
    let mut ins: Vec<String> = t
        .fetch_attrs
        .iter()
        .map(|k| format!("float4 a{k} : ATTR{k}"))
        .collect();
    for e in &t.inputs {
        let ty = match (e.float, e.components) {
            (true, 1) => "float".to_string(),
            (false, 1) => "uint".to_string(),
            (true, n) => format!("float{n}"),
            (false, n) => format!("uint{n}"),
        };
        ins.push(format!("{ty} in{} : ATTR{}", e.semantic, e.semantic));
    }
    let params: Vec<String> = t
        .exports
        .keys()
        .filter(|k| k.starts_with("param"))
        .cloned()
        .collect();
    let mut params = params;
    params.sort();
    let mut outs = vec!["float4 pos : SV_Position".to_string()];
    outs.extend(
        params
            .iter()
            .map(|p| format!("float4 {p} : PARAM{}", &p[5..])),
    );
    let mut src = t.resources();
    src.push(format!("struct VSOut {{ {}; }};", outs.join("; ")));
    src.push(format!("VSOut main({}) {{", ins.join(", ")));
    src.extend(t.regs());
    src.extend(t.lines.iter().cloned());
    src.push("    VSOut o;".into());
    let Some(pos) = t.exports.get("pos0") else {
        return refuse("VS exports no position");
    };
    src.push(format!("    o.pos = float4({});", pos.join(", ")));
    for p in &params {
        src.push(format!("    o.{p} = float4({});", t.exports[p].join(", ")));
    }
    src.push("    return o;\n}".into());
    Ok((src.join("\n") + "\n", params))
}

pub fn build_ps(t: &Translator, vs_params: &[String]) -> Result<String, Unsupported> {
    for a in &t.attrs {
        if !vs_params.contains(&format!("param{a}")) {
            return refuse(format!("PS reads attr{a} that the VS does not export"));
        }
    }
    let mut ins = vec!["float4 pos : SV_Position".to_string()];
    ins.extend(
        vs_params
            .iter()
            .map(|p| format!("float4 attr{} : PARAM{}", &p[5..], &p[5..])),
    );
    let Some(mrt0) = t.exports.get("mrt0") else {
        return refuse("PS exports no mrt0");
    };
    let mut src = t.resources();
    src.push(format!("float4 main({}) : SV_Target0 {{", ins.join(", ")));
    src.extend(t.regs());
    src.extend(t.lines.iter().cloned());
    src.push(format!("    return float4({});\n}}", mrt0.join(", ")));
    Ok(src.join("\n") + "\n")
}

/// Translates a VS/PS pair of decoded instructions.
pub fn translate_pair(vs: &[Inst], ps: &[Inst]) -> Result<Translation, Unsupported> {
    let mut vt = Translator::new(Stage::Vertex);
    let mut pt = Translator::new(Stage::Pixel);
    vt.run(vs)?;
    pt.run(ps)?;
    let (vs_hlsl, params) = build_vs(&vt)?;
    let ps_hlsl = build_ps(&pt, &params)?;
    let mut layout = String::new();
    if vt.fetch_call {
        let count = vt.fetch_attrs.iter().max().map_or(0, |m| m + 1);
        layout.push_str(&format!("FETCH {count}\n"));
    }
    for e in &vt.inputs {
        layout.push_str(&format!(
            "ATTR {} {} {} {}\n",
            e.semantic,
            dxgi(e.format),
            e.slot,
            e.offset
        ));
    }
    for cb in vt.cbs.union(&pt.cbs) {
        layout.push_str(&format!("USE CB {cb}\n"));
    }
    for tex in vt.textures.union(&pt.textures) {
        layout.push_str(&format!("USE TEX {tex}\n"));
    }
    Ok(Translation {
        vs_hlsl,
        ps_hlsl,
        layout,
    })
}

/// FNV-1a of a blob, as 16 hex digits: the cache key of a shader.
pub fn fnv1a(data: &[u8]) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let h = data
        .iter()
        .fold(OFFSET, |h, b| (h ^ u64::from(*b)).wrapping_mul(PRIME));
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn fnv1a_matches_the_published_test_vectors() {
        // FNV-1a 64-bit reference values (the FNV authors' test suite).
        assert_eq!(super::fnv1a(b""), "cbf29ce484222325");
        assert_eq!(super::fnv1a(b"a"), "af63dc4c8601ec8c");
        assert_eq!(super::fnv1a(b"foobar"), "85944171f73967e8");
    }
}
