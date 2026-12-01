//! GFX10.3 (gfx1030, RDNA 2) instruction decoder.
//!
//! Encoding layouts follow AMD's public "RDNA 2" instruction set reference; opcode names come
//! from the generated [`crate::opcodes`] tables (public LLVM disassembler). An instruction keeps
//! its operands in the order LLVM prints them, and `Display` prints LLVM-style text, so a decoded
//! stream can be compared with `llvm-mc --disassemble` line by line (see tests/llvm_vectors.rs).
//!
//! Register widths that depend on the instruction are derived from its name (dwordxN, _b64,
//! dmask, ...). Where that is not yet modelled, the width is 1; the translator relies only on the
//! widths of the instructions it supports, which the tests cover.

use crate::opcodes::{self, Table};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Sop2,
    Sopk,
    Sop1,
    Sopc,
    Sopp,
    Smem,
    Vop2,
    Vop1,
    Vopc,
    Vop3,
    Vop3p,
    Vintrp,
    Ds,
    Mubuf,
    Mtbuf,
    Mimg,
    Exp,
    Flat,
    Global,
    Scratch,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Operand {
    Sgpr {
        n: u16,
        count: u8,
    },
    Vgpr {
        n: u16,
        count: u8,
    },
    Ttmp {
        n: u16,
        count: u8,
    },
    /// vcc, vcc_lo, exec, exec_lo, m0, null, scc, vccz, execz, ...
    Special(&'static str),
    /// Inline integer constant.
    Int(i32),
    /// Inline float constant, with LLVM's text for it.
    Float(&'static str, f32),
    /// 32-bit literal that follows the instruction.
    Literal(u32),
    /// SOPP/SOPK/SMEM/... immediate fields.
    Imm(i64),
    /// Interpolation attribute `attrN.c`.
    Attr {
        n: u8,
        chan: u8,
    },
    /// `v_interp_mov_f32` source: p10, p20, p0.
    InterpParam(&'static str),
    /// Export target (mrt0, pos0, param3, ...).
    ExpTarget(u8),
    /// Disabled export or address slot.
    Off,
}

impl Operand {
    /// The first register number and count of an SGPR or VGPR operand.
    pub fn sgpr(&self) -> Option<(u16, u8)> {
        match *self {
            Operand::Sgpr { n, count } => Some((n, count)),
            _ => None,
        }
    }
    pub fn vgpr(&self) -> Option<(u16, u8)> {
        match *self {
            Operand::Vgpr { n, count } => Some((n, count)),
            _ => None,
        }
    }
}

/// Instruction modifiers. Only the fields of the instruction's format are meaningful.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mods {
    pub offset: u32,
    pub idxen: bool,
    pub offen: bool,
    pub glc: bool,
    pub slc: bool,
    pub dlc: bool,
    pub dmask: u8,
    pub dim: u8,
    pub r128: bool,
    pub a16: bool,
    pub d16: bool,
    pub tfe: bool,
    pub buf_format: u8,
    pub compr: bool,
    pub done: bool,
    pub vm: bool,
    pub clamp: bool,
    pub omod: u8,
    /// Per source: bit i = source i.
    pub neg: u8,
    pub abs: u8,
    pub neg_hi: u8,
    pub op_sel: u8,
    pub op_sel_hi: u8,
    pub gds: bool,
}

/// Extension word of a VOP1/VOP2/VOPC instruction, named by its first source field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extension {
    /// Sub-dword addressing (src0 = 249): selects bytes or words of the operands.
    Sdwa(u32),
    /// Data-parallel primitives across lanes (src0 = 250: DPP16; 233/234: DPP8).
    Dpp(u32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Inst {
    pub name: &'static str,
    pub format: Format,
    pub opcode: u16,
    /// Index of the first word in the stream.
    pub at: usize,
    pub words: Vec<u32>,
    /// Destination(s) first, then sources, in LLVM's printing order.
    pub ops: Vec<Operand>,
    /// Index in `ops` of the first source (VOP3 and VOP3P; the neg/abs/op_sel bits count from it).
    pub first_src: usize,
    pub mods: Mods,
    /// SDWA or DPP extension word. Its real first source is in that word, not in `ops`.
    pub ext: Option<Extension>,
    /// MIMG in the NSA (non-sequential address) encoding: the address VGPRs after the first, one
    /// per byte of the extra words. Empty when the addresses are one contiguous range (`ops[1]`).
    /// Adopted from upstream #778 (`7433aa14`).
    pub nsa: Vec<u16>,
}

impl Inst {
    /// The VGPR holding address `k` of an image instruction: `ops[1]` and the ones after it, or,
    /// in the NSA encoding, the first address in `ops[1]` and the rest from the NSA words.
    pub fn address(&self, k: usize) -> Option<u16> {
        let (first, count) = self.ops.get(1)?.vgpr()?;
        if k == 0 {
            return Some(first);
        }
        if self.nsa.is_empty() {
            return (k < usize::from(count)).then(|| first + k as u16);
        }
        self.nsa.get(k - 1).copied()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    UnknownEncoding {
        at: usize,
        word: u32,
    },
    UnknownOpcode {
        at: usize,
        format: Format,
        opcode: u16,
    },
    Truncated {
        at: usize,
    },
    NoEndProgram,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownEncoding { at, word } => {
                write!(f, "unknown encoding 0x{word:08x} at word {at}")
            }
            Self::UnknownOpcode { at, format, opcode } => {
                write!(f, "unknown {format:?} opcode {opcode} at word {at}")
            }
            Self::Truncated { at } => write!(f, "instruction at word {at} runs past the end"),
            Self::NoEndProgram => write!(f, "no s_endpgm"),
        }
    }
}

impl std::error::Error for DecodeError {}

fn lookup(table: Table, op: u16) -> Option<&'static str> {
    table
        .binary_search_by_key(&op, |&(o, _)| o)
        .ok()
        .map(|i| table[i].1)
}

fn bits(w: u32, lo: u32, n: u32) -> u32 {
    (w >> lo) & ((1u32 << n) - 1)
}

const LITERAL: u32 = 255;

/// A scalar or vector source operand (8- or 9-bit encoding).
fn source(v: u32, count: u8, literal: Option<u32>) -> Operand {
    match v {
        0..=105 => Operand::Sgpr { n: v as u16, count },
        106 => Operand::Special(if count == 2 { "vcc" } else { "vcc_lo" }),
        107 => Operand::Special("vcc_hi"),
        108..=123 => Operand::Ttmp {
            n: (v - 108) as u16,
            count,
        },
        124 => Operand::Special("m0"),
        125 => Operand::Special("null"),
        126 => Operand::Special(if count == 2 { "exec" } else { "exec_lo" }),
        127 => Operand::Special("exec_hi"),
        128..=192 => Operand::Int(v as i32 - 128),
        193..=208 => Operand::Int(192 - v as i32),
        235 => Operand::Special("src_shared_base"),
        236 => Operand::Special("src_shared_limit"),
        237 => Operand::Special("src_private_base"),
        238 => Operand::Special("src_private_limit"),
        239 => Operand::Special("src_pops_exiting_wave_id"),
        240 => Operand::Float("0.5", 0.5),
        241 => Operand::Float("-0.5", -0.5),
        242 => Operand::Float("1.0", 1.0),
        243 => Operand::Float("-1.0", -1.0),
        244 => Operand::Float("2.0", 2.0),
        245 => Operand::Float("-2.0", -2.0),
        246 => Operand::Float("4.0", 4.0),
        247 => Operand::Float("-4.0", -4.0),
        248 => Operand::Float("0.15915494", 0.159_154_94),
        251 => Operand::Special("vccz"),
        252 => Operand::Special("execz"),
        253 => Operand::Special("scc"),
        254 => Operand::Special("lds_direct"),
        LITERAL => Operand::Literal(literal.unwrap_or(0)),
        256..=511 => Operand::Vgpr {
            n: (v - 256) as u16,
            count,
        },
        _ => Operand::Special("reserved"),
    }
}

fn vgpr(n: u32, count: u8) -> Operand {
    Operand::Vgpr { n: n as u16, count }
}

fn sgpr(n: u32, count: u8) -> Operand {
    source(n, count, None)
}

fn is_64(name: &str) -> bool {
    ["_b64", "_u64", "_i64", "_f64"]
        .iter()
        .any(|s| name.contains(s))
}

/// Count of 32-bit registers a memory instruction transfers, from its name.
fn data_count(name: &str) -> u8 {
    for (suffix, n) in [
        ("dwordx16", 16),
        ("dwordx8", 8),
        ("dwordx4", 4),
        ("dwordx3", 3),
        ("dwordx2", 2),
        ("xyzw", 4),
        ("xyz", 3),
        ("_xy", 2),
    ] {
        if name.contains(suffix) {
            return n;
        }
    }
    1
}

/// Native VOP3 / VOP3P instructions with three sources (the others have two).
fn three_sources(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "v_fma",
        "v_mad",
        "v_med3",
        "v_min3",
        "v_max3",
        "v_bfe",
        "v_bfi",
        "v_alignbit",
        "v_alignbyte",
        "v_perm",
        "v_lerp",
        "v_sad",
        "v_msad",
        "v_qsad",
        "v_mqsad",
        "v_cube",
        "v_div_fixup",
        "v_div_fmas",
        "v_add3",
        "v_lshl_add",
        "v_add_lshl",
        "v_and_or",
        "v_or3",
        "v_xad",
        "v_xor3",
        "v_lshl_or",
        "v_cndmask",
        "v_mullit",
        "v_dot",
        "v_pk_fma",
        "v_pk_mad",
        "v_div_scale",
        "v_permlane",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

fn count_of(name: &str) -> u8 {
    if is_64(name) { 2 } else { 1 }
}

/// Decodes a shader until (and including) `s_endpgm`.
pub fn decode(words: &[u32]) -> Result<Vec<Inst>, DecodeError> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < words.len() {
        let inst = decode_one(words, at)?;
        at += inst.words.len();
        let end = inst.name == "s_endpgm";
        out.push(inst);
        if end {
            return Ok(out);
        }
    }
    Err(DecodeError::NoEndProgram)
}

/// Decodes the instruction at word `at`.
pub fn decode_one(words: &[u32], at: usize) -> Result<Inst, DecodeError> {
    let w = words[at];
    let word = |i: usize| {
        words
            .get(at + i)
            .copied()
            .ok_or(DecodeError::Truncated { at })
    };
    let mut mods = Mods::default();
    let mut ops = Vec::new();
    let mut nsa_addresses: Vec<u16> = Vec::new();
    let mut first_src = 0;
    let named = |table: Table, format: Format, op: u32| {
        lookup(table, op as u16).ok_or(DecodeError::UnknownOpcode {
            at,
            format,
            opcode: op as u16,
        })
    };
    // Number of words before any literal, and the source fields that may name the literal.
    let (format, opcode, name, mut len, literal_fields): (
        Format,
        u32,
        &'static str,
        usize,
        Vec<u32>,
    );

    if w >> 23 == 0x17F {
        let op = bits(w, 16, 7);
        (format, opcode, name, len, literal_fields) = (
            Format::Sopp,
            op,
            named(opcodes::SOPP, Format::Sopp, op)?,
            1,
            vec![],
        );
        let no_operand = matches!(
            name,
            "s_endpgm"
                | "s_endpgm_saved"
                | "s_endpgm_ordered_ps_done"
                | "s_barrier"
                | "s_icache_inv"
                | "s_wakeup"
                | "s_ttracedata"
                | "s_code_end"
        );
        if !no_operand {
            ops.push(Operand::Int(i32::from(bits(w, 0, 16) as u16 as i16)));
        }
    } else if w >> 23 == 0x17E {
        let op = bits(w, 16, 7);
        name = named(opcodes::SOPC, Format::Sopc, op)?;
        let c = count_of(name);
        (format, opcode, len, literal_fields) =
            (Format::Sopc, op, 1, vec![bits(w, 0, 8), bits(w, 8, 8)]);
        ops.push(source(bits(w, 0, 8), c, None));
        ops.push(source(bits(w, 8, 8), c, None));
    } else if w >> 23 == 0x17D {
        let op = bits(w, 8, 8);
        name = named(opcodes::SOP1, Format::Sop1, op)?;
        let c = count_of(name);
        (format, opcode, len, literal_fields) = (Format::Sop1, op, 1, vec![bits(w, 0, 8)]);
        let no_dst = matches!(
            name,
            "s_setpc_b64" | "s_rfe_b64" | "s_cbranch_join" | "s_set_gpr_idx_idx"
        );
        let no_src = matches!(name, "s_getpc_b64");
        if !no_dst {
            ops.push(sgpr(bits(w, 16, 7), c));
        }
        if !no_src {
            ops.push(source(bits(w, 0, 8), c, None));
        }
    } else if w >> 28 == 0xB {
        let op = bits(w, 23, 5);
        name = named(opcodes::SOPK, Format::Sopk, op)?;
        (format, opcode, literal_fields) = (Format::Sopk, op, vec![]);
        len = if name == "s_setreg_imm32_b32" { 2 } else { 1 };
        let simm = bits(w, 0, 16);
        if name == "s_setreg_imm32_b32" {
            ops.push(Operand::Imm(i64::from(simm)));
            ops.push(Operand::Literal(word(1)?));
        } else if name.starts_with("s_setreg") {
            ops.push(Operand::Imm(i64::from(simm)));
            ops.push(sgpr(bits(w, 16, 7), 1));
        } else {
            ops.push(sgpr(bits(w, 16, 7), 1));
            ops.push(Operand::Imm(i64::from(simm)));
        }
    } else if w >> 30 == 0b10 {
        let op = bits(w, 23, 7);
        name = named(opcodes::SOP2, Format::Sop2, op)?;
        let c = count_of(name);
        let c1 = if name.starts_with("s_lshl")
            || name.starts_with("s_lshr")
            || name.starts_with("s_ashr")
            || name.starts_with("s_bfe")
        {
            1
        } else {
            c
        };
        let cd = if name.starts_with("s_bfm_b64") { 2 } else { c };
        (format, opcode, len, literal_fields) =
            (Format::Sop2, op, 1, vec![bits(w, 0, 8), bits(w, 8, 8)]);
        ops.push(sgpr(bits(w, 16, 7), cd));
        ops.push(source(
            bits(w, 0, 8),
            if name.starts_with("s_bfm") { 1 } else { c },
            None,
        ));
        ops.push(source(
            bits(w, 8, 8),
            if name.starts_with("s_bfm") { 1 } else { c1 },
            None,
        ));
    } else if w >> 25 == 0x3F {
        let op = bits(w, 9, 8);
        name = named(opcodes::VOP1, Format::Vop1, op)?;
        (format, opcode, len, literal_fields) = (Format::Vop1, op, 1, vec![bits(w, 0, 9)]);
        if name != "v_nop_e32" && name != "v_nop" {
            let dst = bits(w, 17, 8);
            if name.starts_with("v_readfirstlane") {
                ops.push(sgpr(dst, 1));
            } else {
                ops.push(vgpr(
                    dst,
                    if name.starts_with("v_cvt_f64") || name.starts_with("v_rcp_f64") {
                        2
                    } else {
                        1
                    },
                ));
            }
            ops.push(source(bits(w, 0, 9), 1, None));
        }
    } else if w >> 25 == 0x3E {
        let op = bits(w, 17, 8);
        name = named(opcodes::VOPC, Format::Vopc, op)?;
        (format, opcode, len, literal_fields) = (Format::Vopc, op, 1, vec![bits(w, 0, 9)]);
        if !name.starts_with("v_cmpx") {
            ops.push(Operand::Special("vcc_lo"));
        }
        ops.push(source(bits(w, 0, 9), count_of(name), None));
        ops.push(vgpr(bits(w, 9, 8), count_of(name)));
    } else if w >> 31 == 0 {
        let op = bits(w, 25, 6);
        name = named(opcodes::VOP2, Format::Vop2, op)?;
        (format, opcode, len, literal_fields) = (Format::Vop2, op, 1, vec![bits(w, 0, 9)]);
        ops.push(vgpr(bits(w, 17, 8), 1));
        if name.starts_with("v_madmk") || name.starts_with("v_fmamk") {
            ops.push(source(bits(w, 0, 9), 1, None));
            ops.push(Operand::Literal(word(1)?));
            ops.push(vgpr(bits(w, 9, 8), 1));
            len = 2;
        } else {
            ops.push(source(bits(w, 0, 9), 1, None));
            ops.push(vgpr(bits(w, 9, 8), 1));
            if name.starts_with("v_madak") || name.starts_with("v_fmaak") {
                ops.push(Operand::Literal(word(1)?));
                len = 2;
            } else if name.starts_with("v_cndmask")
                || name.starts_with("v_add_co_ci")
                || name.starts_with("v_sub_co_ci")
                || name.starts_with("v_subrev_co_ci")
            {
                ops.push(Operand::Special("vcc_lo"));
            }
        }
    } else {
        match w >> 26 {
            0x35 => {
                let op = bits(w, 16, 10);
                name = named(opcodes::VOP3, Format::Vop3, op)?;
                let w1 = word(1)?;
                (format, opcode, len) = (Format::Vop3, op, 2);
                mods.abs = bits(w, 8, 3) as u8;
                mods.op_sel = bits(w, 11, 4) as u8;
                mods.clamp = bits(w, 15, 1) != 0;
                mods.omod = bits(w1, 27, 2) as u8;
                mods.neg = bits(w1, 29, 3) as u8;
                let nsrc = if op < 256 {
                    2
                } else if op < 320 {
                    if name.starts_with("v_cndmask") { 3 } else { 2 }
                } else if (384..512).contains(&op) {
                    1
                } else if three_sources(name) {
                    3
                } else {
                    2
                };
                let c = count_of(name);
                let srcs = [bits(w1, 0, 9), bits(w1, 9, 9), bits(w1, 18, 9)];
                literal_fields = srcs[..nsrc].to_vec();
                let vop3b = name.starts_with("v_add_co_u32")
                    || name.starts_with("v_sub_co_u32")
                    || name.starts_with("v_subrev_co_u32")
                    || name.starts_with("v_div_scale")
                    || name.starts_with("v_mad_u64")
                    || name.starts_with("v_mad_i64")
                    || name.starts_with("v_add_co_ci")
                    || name.starts_with("v_sub_co_ci")
                    || name.starts_with("v_subrev_co_ci");
                if op < 256 {
                    if !name.starts_with("v_cmpx") {
                        ops.push(sgpr(bits(w, 0, 8), 1));
                    }
                } else if name.starts_with("v_readlane") {
                    ops.push(sgpr(bits(w, 0, 8), 1));
                } else {
                    ops.push(vgpr(
                        bits(w, 0, 8),
                        if name.starts_with("v_mad_u64") || name.starts_with("v_mad_i64") {
                            2
                        } else {
                            c
                        },
                    ));
                    if vop3b {
                        ops.push(sgpr(bits(w, 8, 7), 1));
                    }
                }
                first_src = ops.len();
                for (i, &s) in srcs[..nsrc].iter().enumerate() {
                    let cs = if name.starts_with("v_cndmask") && i == 2 {
                        1
                    } else {
                        c
                    };
                    ops.push(source(s, cs, None));
                }
                if vop3b {
                    mods.abs = 0; // the sdst field overlaps abs/op_sel
                    mods.op_sel = 0;
                }
            }
            0x33 => {
                let op = bits(w, 16, 7);
                name = named(opcodes::VOP3P, Format::Vop3p, op)?;
                let w1 = word(1)?;
                (format, opcode, len) = (Format::Vop3p, op, 2);
                mods.neg_hi = bits(w, 8, 3) as u8;
                mods.op_sel = bits(w, 11, 3) as u8;
                mods.op_sel_hi = (bits(w1, 27, 2) | (bits(w, 14, 1) << 2)) as u8;
                mods.clamp = bits(w, 15, 1) != 0;
                mods.neg = bits(w1, 29, 3) as u8;
                let nsrc = if three_sources(name) { 3 } else { 2 };
                let srcs = [bits(w1, 0, 9), bits(w1, 9, 9), bits(w1, 18, 9)];
                literal_fields = srcs[..nsrc].to_vec();
                ops.push(vgpr(bits(w, 0, 8), 1));
                first_src = ops.len();
                for &s in &srcs[..nsrc] {
                    ops.push(source(s, 1, None));
                }
            }
            0x32 => {
                let op = bits(w, 16, 2);
                name = named(opcodes::VINTRP, Format::Vintrp, op)?;
                (format, opcode, len, literal_fields) = (Format::Vintrp, op, 1, vec![]);
                ops.push(vgpr(bits(w, 18, 8), 1));
                if name.starts_with("v_interp_mov") {
                    ops.push(Operand::InterpParam(match bits(w, 0, 8) {
                        0 => "p10",
                        1 => "p20",
                        _ => "p0",
                    }));
                } else {
                    ops.push(vgpr(bits(w, 0, 8), 1));
                }
                ops.push(Operand::Attr {
                    n: bits(w, 10, 6) as u8,
                    chan: bits(w, 8, 2) as u8,
                });
            }
            0x3D => {
                let op = bits(w, 18, 8);
                name = named(opcodes::SMEM, Format::Smem, op)?;
                let w1 = word(1)?;
                (format, opcode, len, literal_fields) = (Format::Smem, op, 2, vec![]);
                mods.dlc = bits(w, 14, 1) != 0;
                mods.glc = bits(w, 16, 1) != 0;
                let buffer = name.starts_with("s_buffer");
                if !matches!(
                    name,
                    "s_dcache_inv" | "s_dcache_wb" | "s_gl1_inv" | "s_memtime" | "s_memrealtime"
                ) {
                    ops.push(sgpr(bits(w, 6, 7), data_count(name)));
                    ops.push(Operand::Sgpr {
                        n: (bits(w, 0, 6) * 2) as u16,
                        count: if buffer { 4 } else { 2 },
                    });
                    let soffset = bits(w1, 25, 7);
                    let imm = (((bits(w1, 0, 21) << 11) as i32) >> 11) as i64;
                    if soffset == 125 && imm == 0 {
                        ops.push(Operand::Special("null"));
                    } else if soffset == 125 {
                        ops.push(Operand::Imm(imm));
                    } else {
                        ops.push(sgpr(soffset, 1));
                        mods.offset = imm as u32;
                    }
                } else if matches!(name, "s_memtime" | "s_memrealtime") {
                    ops.push(sgpr(bits(w, 6, 7), 2));
                }
            }
            0x38 | 0x3A => {
                let mtbuf = w >> 26 == 0x3A;
                let w1 = word(1)?;
                let op = if mtbuf {
                    bits(w, 16, 3) | (bits(w1, 21, 1) << 3)
                } else {
                    bits(w, 18, 7)
                };
                format = if mtbuf { Format::Mtbuf } else { Format::Mubuf };
                name = named(
                    if mtbuf {
                        opcodes::MTBUF
                    } else {
                        opcodes::MUBUF
                    },
                    format,
                    op,
                )?;
                (opcode, len, literal_fields) = (op, 2, vec![]);
                mods.offset = bits(w, 0, 12);
                mods.offen = bits(w, 12, 1) != 0;
                mods.idxen = bits(w, 13, 1) != 0;
                mods.glc = bits(w, 14, 1) != 0;
                mods.dlc = bits(w, 15, 1) != 0;
                mods.slc = bits(w1, 22, 1) != 0;
                mods.tfe = bits(w1, 23, 1) != 0;
                if mtbuf {
                    mods.buf_format = bits(w, 19, 7) as u8;
                }
                // A `tfe` access writes one extra data register (the bounds/cache status).
                ops.push(vgpr(bits(w1, 8, 8), data_count(name) + u8::from(mods.tfe)));
                let addresses = u8::from(mods.offen) + u8::from(mods.idxen);
                ops.push(if addresses == 0 {
                    Operand::Off
                } else {
                    vgpr(bits(w1, 0, 8), addresses)
                });
                ops.push(Operand::Sgpr {
                    n: (bits(w1, 16, 5) * 4) as u16,
                    count: 4,
                });
                ops.push(source(bits(w1, 24, 8), 1, None));
            }
            0x3C => {
                let w1 = word(1)?;
                let op = bits(w, 18, 7) | (bits(w, 0, 1) << 7);
                name = named(opcodes::MIMG, Format::Mimg, op)?;
                let nsa = bits(w, 1, 2) as usize;
                (format, opcode, len, literal_fields) = (Format::Mimg, op, 2 + nsa, vec![]);
                mods.dim = bits(w, 3, 3) as u8;
                mods.dlc = bits(w, 7, 1) != 0;
                mods.dmask = bits(w, 8, 4) as u8;
                mods.glc = bits(w, 13, 1) != 0;
                mods.r128 = bits(w, 15, 1) != 0;
                mods.tfe = bits(w, 16, 1) != 0;
                mods.slc = bits(w, 25, 1) != 0;
                mods.a16 = bits(w1, 30, 1) != 0;
                mods.d16 = bits(w1, 31, 1) != 0;
                let data = if name.contains("gather4") {
                    4
                } else {
                    mods.dmask.count_ones().max(1) as u8
                };
                ops.push(vgpr(bits(w1, 8, 8), data + u8::from(mods.tfe)));
                let addresses = address_count(name, mods.dim);
                ops.push(vgpr(bits(w1, 0, 8), addresses));
                if nsa > 0 {
                    // The addresses after the first are listed one per byte in the NSA words.
                    for k in 0..usize::from(addresses).saturating_sub(1) {
                        if k / 4 >= nsa {
                            return Err(DecodeError::Truncated { at });
                        }
                        nsa_addresses.push(bits(word(2 + k / 4)?, 8 * (k % 4) as u32, 8) as u16);
                    }
                }
                ops.push(Operand::Sgpr {
                    n: (bits(w1, 16, 5) * 4) as u16,
                    count: if mods.r128 { 4 } else { 8 },
                });
                if name.starts_with("image_sample")
                    || name.starts_with("image_gather4")
                    || name.starts_with("image_get_lod")
                {
                    ops.push(Operand::Sgpr {
                        n: (bits(w1, 21, 5) * 4) as u16,
                        count: 4,
                    });
                }
            }
            0x3E => {
                let w1 = word(1)?;
                (format, opcode, name, len, literal_fields) = (Format::Exp, 0, "exp", 2, vec![]);
                let en = bits(w, 0, 4);
                mods.compr = bits(w, 10, 1) != 0;
                mods.done = bits(w, 11, 1) != 0;
                mods.vm = bits(w, 12, 1) != 0;
                ops.push(Operand::ExpTarget(bits(w, 4, 6) as u8));
                let v = [
                    bits(w1, 0, 8),
                    bits(w1, 8, 8),
                    bits(w1, 16, 8),
                    bits(w1, 24, 8),
                ];
                // Compressed exports print each of the two sources twice (LLVM).
                let printed = if mods.compr {
                    [v[0], v[0], v[1], v[1]]
                } else {
                    v
                };
                for (i, &r) in printed.iter().enumerate() {
                    ops.push(if en & (1 << i) != 0 {
                        vgpr(r, 1)
                    } else {
                        Operand::Off
                    });
                }
            }
            0x36 => {
                let op = bits(w, 18, 8);
                name = named(opcodes::DS, Format::Ds, op)?;
                let w1 = word(1)?;
                (format, opcode, len, literal_fields) = (Format::Ds, op, 2, vec![]);
                mods.offset = bits(w, 0, 16);
                mods.gds = bits(w, 17, 1) != 0;
                if name.contains("read") || name.contains("rtn") || name.contains("load") {
                    ops.push(vgpr(bits(w1, 24, 8), data_count(name)));
                }
                ops.push(vgpr(bits(w1, 0, 8), 1));
                if name.contains("write")
                    || name.contains("store")
                    || (name.starts_with("ds_") && !name.contains("read") && !name.contains("load"))
                {
                    ops.push(vgpr(bits(w1, 8, 8), data_count(name)));
                }
            }
            0x37 => {
                let seg = bits(w, 14, 2);
                let op = bits(w, 18, 7);
                format = match seg {
                    0 => Format::Flat,
                    1 => Format::Scratch,
                    _ => Format::Global,
                };
                name = named(
                    if seg == 2 {
                        opcodes::GLOBAL
                    } else {
                        opcodes::FLAT
                    },
                    format,
                    op,
                )?;
                let w1 = word(1)?;
                (opcode, len, literal_fields) = (op, 2, vec![]);
                mods.offset = bits(w, 0, 12);
                mods.dlc = bits(w, 12, 1) != 0;
                mods.glc = bits(w, 16, 1) != 0;
                mods.slc = bits(w, 17, 1) != 0;
                if name.contains("load") || name.contains("atomic") && mods.glc {
                    ops.push(vgpr(bits(w1, 24, 8), data_count(name)));
                }
                ops.push(vgpr(
                    bits(w1, 0, 8),
                    if format == Format::Flat { 2 } else { 1 },
                ));
                if name.contains("store") || name.contains("atomic") {
                    ops.push(vgpr(bits(w1, 8, 8), data_count(name)));
                }
                if format != Format::Flat {
                    let saddr = bits(w1, 16, 7);
                    ops.push(if saddr == 125 || saddr == 127 {
                        Operand::Off
                    } else {
                        Operand::Sgpr {
                            n: saddr as u16,
                            count: 2,
                        }
                    });
                }
            }
            _ => return Err(DecodeError::UnknownEncoding { at, word: w }),
        }
    }

    // VOP1/VOP2/VOPC: a first source field of 249, 250, 233 or 234 announces an SDWA or DPP
    // extension word in place of a literal.
    let mut ext = None;
    if matches!(format, Format::Vop1 | Format::Vop2 | Format::Vopc) {
        let extra = word(len);
        ext = match bits(w, 0, 9) {
            249 => Some(Extension::Sdwa(extra?)),
            250 | 233 | 234 => Some(Extension::Dpp(extra?)),
            _ => None,
        };
        if ext.is_some() {
            len += 1;
        }
    }
    // A source field holding 255 names the 32-bit literal after the instruction.
    if literal_fields.contains(&LITERAL) {
        let literal = word(len)?;
        len += 1;
        for o in &mut ops {
            if let Operand::Literal(v) = o {
                *v = literal;
            }
        }
    }
    let words_used = words
        .get(at..at + len)
        .ok_or(DecodeError::Truncated { at })?
        .to_vec();
    Ok(Inst {
        name,
        format,
        opcode: opcode as u16,
        at,
        words: words_used,
        ops,
        first_src,
        mods,
        ext,
        nsa: nsa_addresses,
    })
}

/// Address registers an image instruction reads (non-NSA, 32-bit addresses).
fn address_count(name: &str, dim: u8) -> u8 {
    let coords: u8 = match dim {
        0 => 1,
        1 | 4 => 2,
        2 | 3 | 5 | 6 => 3,
        _ => 4,
    };
    let mut n = coords;
    let suffix = name
        .trim_start_matches("image_sample")
        .trim_start_matches("image_gather4");
    if name.starts_with("image_sample") || name.starts_with("image_gather4") {
        if suffix.contains("_c") {
            n += 1;
        }
        if suffix.contains("_o") {
            n += 1;
        }
        if suffix.contains("_b") || suffix.contains("_l") && !suffix.contains("_lz") {
            n += 1;
        }
        if suffix.contains("_cl") {
            n += 1;
        }
        if suffix.contains("_d") {
            let grad = match dim {
                0 | 4 => 1,
                2 => 3,
                _ => 2,
            };
            n += 2 * grad;
        }
    } else if name.contains("_mip") {
        n += 1;
    }
    n
}

const DIMS: [&str; 8] = [
    "1D",
    "2D",
    "3D",
    "CUBE",
    "1D_ARRAY",
    "2D_ARRAY",
    "2D_MSAA",
    "2D_MSAA_ARRAY",
];

fn exp_target(t: u8) -> String {
    match t {
        0..=7 => format!("mrt{t}"),
        8 => "mrtz".into(),
        9 => "null".into(),
        12..=16 => format!("pos{}", t - 12),
        20 => "prim".into(),
        32..=63 => format!("param{}", t - 32),
        _ => format!("invalid_target_{t}"),
    }
}

impl fmt::Display for Operand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let range = |f: &mut fmt::Formatter<'_>, prefix: &str, n: u16, count: u8| {
            if count <= 1 {
                write!(f, "{prefix}{n}")
            } else {
                write!(f, "{prefix}[{n}:{}]", n + u16::from(count) - 1)
            }
        };
        match self {
            Operand::Sgpr { n, count } => range(f, "s", *n, *count),
            Operand::Vgpr { n, count } => range(f, "v", *n, *count),
            Operand::Ttmp { n, count } => range(f, "ttmp", *n, *count),
            Operand::Special(s) => write!(f, "{s}"),
            Operand::Int(v) => write!(f, "{v}"),
            Operand::Float(text, _) => write!(f, "{text}"),
            Operand::Literal(v) => write!(f, "0x{v:x}"),
            Operand::Imm(v) => {
                if *v < 0 {
                    write!(f, "{v}")
                } else {
                    write!(f, "0x{v:x}")
                }
            }
            Operand::Attr { n, chan } => write!(
                f,
                "attr{n}.{}",
                ['x', 'y', 'z', 'w'][usize::from(*chan & 3)]
            ),
            Operand::InterpParam(p) => write!(f, "{p}"),
            Operand::ExpTarget(t) => write!(f, "{}", exp_target(*t)),
            Operand::Off => write!(f, "off"),
        }
    }
}

impl fmt::Display for Inst {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ext {
            Some(Extension::Sdwa(_)) => write!(f, "{}_sdwa", self.name.trim_end_matches("_e32"))?,
            Some(Extension::Dpp(_)) => write!(f, "{}_dpp", self.name.trim_end_matches("_e32"))?,
            None => write!(f, "{}", self.name)?,
        }
        let m = &self.mods;
        for (i, op) in self.ops.iter().enumerate() {
            f.write_str(if i == 0 { " " } else { ", " })?;
            let s = if i >= self.first_src {
                i - self.first_src
            } else {
                usize::MAX
            };
            let neg = matches!(self.format, Format::Vop3) && s < 3 && m.neg & (1 << s) != 0;
            let abs = matches!(self.format, Format::Vop3) && s < 3 && m.abs & (1 << s) != 0;
            if i == 1 && self.format == Format::Mimg && !self.nsa.is_empty() {
                // NSA addresses, as LLVM prints them: [v4, v7]
                write!(f, "[v{}", op.vgpr().map_or(0, |(n, _)| n))?;
                for v in &self.nsa {
                    write!(f, ", v{v}")?;
                }
                f.write_str("]")?;
                continue;
            }
            match (neg, abs) {
                (true, true) => write!(f, "-|{op}|")?,
                (true, false) => write!(f, "-{op}")?,
                (false, true) => write!(f, "|{op}|")?,
                (false, false) => write!(f, "{op}")?,
            }
        }
        match self.format {
            Format::Mubuf | Format::Mtbuf => {
                if self.format == Format::Mtbuf {
                    match crate::opcodes::BUF_FORMATS
                        .iter()
                        .find(|(v, _)| *v == u16::from(m.buf_format))
                    {
                        Some((_, n)) => write!(f, " format:[{n}]")?,
                        None => write!(f, " format:{}", m.buf_format)?,
                    }
                }
                if m.offen {
                    f.write_str(" offen")?;
                }
                if m.idxen {
                    f.write_str(" idxen")?;
                }
                if m.tfe {
                    f.write_str(" tfe")?;
                }
                if m.offset != 0 {
                    write!(f, " offset:{}", m.offset)?;
                }
            }
            Format::Mimg => write!(
                f,
                " dmask:0x{:x} dim:SQ_RSRC_IMG_{}",
                m.dmask,
                DIMS[usize::from(m.dim & 7)]
            )?,
            Format::Exp => {
                if m.done {
                    f.write_str(" done")?;
                }
                if m.compr {
                    f.write_str(" compr")?;
                }
                if m.vm {
                    f.write_str(" vm")?;
                }
            }
            Format::Vop3p => {
                let shown = (self.ops.len() - self.first_src).min(3);
                let list = |v: u8| {
                    (0..shown)
                        .map(|i| ((v >> i) & 1).to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                };
                if m.op_sel != 0 {
                    write!(f, " op_sel:[{}]", list(m.op_sel))?;
                }
                if m.op_sel_hi != 0 {
                    write!(f, " op_sel_hi:[{}]", list(m.op_sel_hi))?;
                }
            }
            Format::Vop3 => {
                if m.clamp {
                    f.write_str(" clamp")?;
                }
                match m.omod {
                    1 => f.write_str(" mul:2")?,
                    2 => f.write_str(" mul:4")?,
                    3 => f.write_str(" div:2")?,
                    _ => {}
                }
            }
            _ => {}
        }
        if m.glc {
            f.write_str(" glc")?;
        }
        if m.slc {
            f.write_str(" slc")?;
        }
        if m.dlc {
            f.write_str(" dlc")?;
        }
        Ok(())
    }
}
