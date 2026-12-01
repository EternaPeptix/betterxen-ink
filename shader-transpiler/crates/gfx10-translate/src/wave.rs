//! Whole-wave sections: the **recognition** half of problem 1 in
//! `docs/research/wave64-lowering-design.md`.
//!
//! A console wave64 kernel that computes an HLSL wave reduction or prefix does it in a section that
//! runs in **every** lane, including the inactive ones: `s_or_saveexec -1`, a DPP /
//! `v_permlanex16` / `v_readlane` / `v_cndmask` sequence, then the saved mask restored. Lowered to
//! 32 lanes the same code computes a 32-lane result and the two halves never see each other, so
//! the console semantics have to be re-derived rather than emulated.
//!
//! This module **recognises**; it does not emit. It walks the decoded [`Inst`] stream, finds those
//! sections, simulates each one **symbolically over the console's 64 lanes**, and reports what the
//! section turned out to be — a reduction or a prefix of one associative operation — or refuses,
//! naming the first instruction the simulation could not model. That is the approach recorded for
//! the reference project's `crates/victory-shader/src/emit/wave.rs` in the VIctory/Halfwave audit:
//! simulation, not instruction matching, because one reduction compiles to many different
//! sequences and a pattern matcher either misses most of them or matches something that is not a
//! reduction.
//!
//! The emission half lives in [`crate::wave_emit`], and it is re-exported here for callers that
//! already hold a [`WholeWave`].
//!
//! [`crate::translate_compute_blobs`] runs this pass and replaces each recognised section with a
//! call to the helper [`crate::wave_emit`] emits (task-33 slice 3), so a compute shader with a
//! whole-wave reduction translates instead of refusing its DPP instructions.
//! [`crate::translate::translate_pair`] does **not** run it: no vertex or pixel shader translates
//! differently, and the shader gate is unchanged, so no pipeline passes that did not before.
//!
//! # What is modelled
//!
//! Per lane the simulation tracks one of three things ([`Elem`]): a concrete constant (which is
//! either lane-invariant or this lane's own value, as the lane index is), a fold of the section's
//! per-lane input under one associative operation, or `Unknown`. A value is a
//! *lane set*: a fold records which input lanes it has accumulated, so "lane 7 holds the sum of
//! lanes 0..=7" and "every lane holds the sum of lanes 0..=63" are the same representation. The
//! operations are [`Op`]: `AddU`, `AddF`, `MinU`, `MaxU`, `MinI`, `MaxI`, `MinF`, `MaxF`, `Or`,
//! `And`, `Xor` and `v_add_f16` on the low half. Predicates are a 64-bit mask.
//!
//! A step the simulation does not model leaves the values it writes `Unknown`, and the section is
//! then refused with that instruction's name — never guessed at.
//!
//! # What is refused
//!
//! * Two console waves selected: the section's mask is not statically the full 64-lane mask
//!   (`s_or_saveexec_b64 -1` or `s_nand_saveexec_b64 0` with a two-register save slot), or a
//!   second save-exec nests inside it.
//! * Reached more than once: a branch inside the section, a branch that jumps back over it, or a
//!   branch that enters it after its open.
//! * A write outside EXEC: EXEC is narrowed inside the section and a VGPR is then written, so the
//!   value the simulation would fold is not the value every lane receives.
//! * The saved mask is overwritten inside the section, or never restored.
//! * Any step the simulation does not model, by name.

use crate::decode::{Extension, Inst, Operand};
use std::collections::HashMap;
use std::fmt;

pub use crate::wave_emit::{EmitRefusal, emit_hlsl, try_emit_hlsl};

/// Lanes in a console wave.
pub const LANES: usize = 64;

/// Every lane of the console wave.
const ALL: u64 = u64::MAX;

/// One associative operation a whole-wave section can compute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    AddU,
    AddF,
    MinU,
    MaxU,
    MinI,
    MaxI,
    MinF,
    MaxF,
    Or,
    And,
    Xor,
    /// `v_add_f16` on the low half of each lane's dword.
    AddF16Lo,
}

impl Op {
    /// Every operation this pass recognises, in the order the design note lists them.
    pub const ALL: [Op; 12] = [
        Op::AddU,
        Op::AddF,
        Op::MinU,
        Op::MaxU,
        Op::MinI,
        Op::MaxI,
        Op::MinF,
        Op::MaxF,
        Op::Or,
        Op::And,
        Op::Xor,
        Op::AddF16Lo,
    ];

    /// The name a [`WholeWave`] report uses. It matches the operation a DXIL wave intrinsic
    /// would name, which is what a later emission slice will need.
    pub fn name(self) -> &'static str {
        match self {
            Op::AddU => "AddU",
            Op::AddF => "AddF",
            Op::MinU => "MinU",
            Op::MaxU => "MaxU",
            Op::MinI => "MinI",
            Op::MaxI => "MaxI",
            Op::MinF => "MinF",
            Op::MaxF => "MaxF",
            Op::Or => "Or",
            Op::And => "And",
            Op::Xor => "Xor",
            Op::AddF16Lo => "AddF16Lo",
        }
    }

    /// Bit pattern of the neutral element, which is what a DPP step that reads outside its row
    /// contributes and what an initialised accumulator holds.
    fn identity(self) -> u32 {
        match self {
            Op::AddU | Op::AddF | Op::Or | Op::Xor | Op::AddF16Lo | Op::MaxU => 0,
            Op::And | Op::MinU => u32::MAX,
            Op::MinI => i32::MAX as u32,
            Op::MaxI => i32::MIN as u32,
            Op::MinF => 0x7f80_0000, // +inf
            Op::MaxF => 0xff80_0000, // -inf
        }
    }

    /// The operation whose whole-wave result a `v_*` instruction of this name computes, if any.
    fn of_inst(base: &str) -> Option<Op> {
        Some(match base {
            "v_add_nc_u32" | "v_add_u32" => Op::AddU,
            "v_add_f32" => Op::AddF,
            "v_min_u32" => Op::MinU,
            "v_max_u32" => Op::MaxU,
            "v_min_i32" => Op::MinI,
            "v_max_i32" => Op::MaxI,
            "v_min_f32" => Op::MinF,
            "v_max_f32" => Op::MaxF,
            "v_or_b32" => Op::Or,
            "v_and_b32" => Op::And,
            "v_xor_b32" => Op::Xor,
            "v_add_f16" => Op::AddF16Lo,
            _ => return None,
        })
    }

    /// Folds two concrete values. `None` means this operation is not folded on constants, which
    /// leaves the result `Unknown` and so refuses the section rather than guessing.
    ///
    /// `AddF16Lo` is not folded: that needs a half-float implementation the crate does not carry,
    /// and only the low half of each dword participates. Its lane-set folds and its neutral element
    /// are modelled like every other operation.
    fn fold_const(self, a: u32, b: u32) -> Option<u32> {
        Some(match self {
            Op::AddU => a.wrapping_add(b),
            Op::AddF => (f32::from_bits(a) + f32::from_bits(b)).to_bits(),
            Op::MinU => a.min(b),
            Op::MaxU => a.max(b),
            Op::MinI => (a as i32).min(b as i32) as u32,
            Op::MaxI => (a as i32).max(b as i32) as u32,
            Op::MinF => f32::from_bits(a).min(f32::from_bits(b)).to_bits(),
            Op::MaxF => f32::from_bits(a).max(f32::from_bits(b)).to_bits(),
            Op::Or => a | b,
            Op::And => a & b,
            Op::Xor => a ^ b,
            Op::AddF16Lo => return None,
        })
    }
}

/// How the section's result is laid out across the wave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Every lane holds the whole-wave result.
    Reduction,
    /// Lane `i` holds the result of lanes `0..=i`.
    Prefix,
}

/// A recognised whole-wave section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WholeWave {
    pub op: Op,
    pub kind: Kind,
    /// Lanes the console wave computes this over — 64 for a wave64 kernel.
    pub lanes: u32,
    /// The VGPR holding the per-lane input the fold started from.
    pub input_vgpr: u16,
    /// The VGPR the section leaves the whole-wave result in. When more than one register ends up
    /// holding that result, this is the lowest-numbered one — the order the simulation reports
    /// registers in.
    pub result_vgpr: u16,
}

/// One recognised whole-wave value: which VGPR holds the per-lane input (the value the fold
/// started from) and which VGPR receives the result.
///
/// `section` is the section's ordinal in the program — its index in [`analyse`]'s result is the
/// natural choice. It is used **only** to keep emitted names distinct: two consecutive sections of
/// the same shape write the same registers, so a name derived from the registers alone would
/// declare the same `groupshared` array twice and not compile. A caller emitting several sections
/// into one shader must give each section its own ordinal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WholeWaveIo {
    pub input_vgpr: u16,
    pub result_vgpr: u16,
    pub section: usize,
}

impl WholeWave {
    /// Where this recognised value lives, for [`crate::wave_emit::emit_hlsl`].
    pub fn io(&self, section: usize) -> WholeWaveIo {
        WholeWaveIo {
            input_vgpr: self.input_vgpr,
            result_vgpr: self.result_vgpr,
            section,
        }
    }
}

impl fmt::Display for WholeWave {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?}({}) over {} lanes",
            self.kind,
            self.op.name(),
            self.lanes
        )
    }
}

/// Why a section was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The simulation reached a step it does not model.
    Unknown,
    /// The section selects more than one console wave (or a mask that is not statically the
    /// whole wave).
    TwoWaves,
    /// A loop can reach the section more than once per thread group.
    ReachedTwice,
    /// A VGPR write happens while EXEC is narrower than the whole wave.
    WriteOutsideExec,
    /// The saved mask is never restored before the program ends.
    Unterminated,
    /// The saved mask's save slot is written inside the section.
    MaskOverwritten,
    /// The region has no DPP / `v_permlanex16` / `v_readlane` / `v_cndmask` step in it.
    NotWholeWave,
    /// The values form neither a reduction nor a prefix of one operation.
    NotReduction,
}

/// A refusal: always names the instruction it is about, so a refusal is actionable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub kind: Reason,
    /// For [`Reason::Unknown`], the mnemonic of the step the simulation could not model. For the
    /// structural reasons, the whole instruction as the decoder prints it.
    pub inst: String,
    pub why: String,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Reason::Unknown => write!(f, "Unknown(\"{}\"): {}", self.inst, self.why),
            Reason::TwoWaves => {
                write!(
                    f,
                    "two console waves selected at \"{}\": {}",
                    self.inst, self.why
                )
            }
            Reason::ReachedTwice => {
                write!(
                    f,
                    "section reached more than once at \"{}\": {}",
                    self.inst, self.why
                )
            }
            Reason::WriteOutsideExec => {
                write!(f, "write outside EXEC at \"{}\": {}", self.inst, self.why)
            }
            Reason::Unterminated => {
                write!(f, "unterminated section at \"{}\": {}", self.inst, self.why)
            }
            Reason::MaskOverwritten => {
                write!(
                    f,
                    "saved mask overwritten at \"{}\": {}",
                    self.inst, self.why
                )
            }
            Reason::NotWholeWave => {
                write!(
                    f,
                    "not a whole-wave section at \"{}\": {}",
                    self.inst, self.why
                )
            }
            Reason::NotReduction => write!(f, "not a reduction or prefix: {}", self.why),
        }
    }
}

impl std::error::Error for Refusal {}

/// One region opened by an EXEC save and closed where the saved mask is restored.
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    /// Index in the decoded stream of the instruction that opens the section.
    pub open: usize,
    /// Index of the instruction that restores the saved mask, when one was found.
    pub close: Option<usize>,
    /// The whole-wave result, or why the section was refused.
    pub result: Result<WholeWave, Refusal>,
}

/// Finds every whole-wave section in a decoded program and reports what each one computes.
///
/// Sections are reported in instruction order. A region opened with a save-exec is always reported,
/// including one that turns out not to be a whole-wave section, so a refusal is never silent.
pub fn analyse(insts: &[Inst]) -> Vec<Section> {
    let mut sections = Vec::new();
    for (i, inst) in insts.iter().enumerate() {
        if saveexec(inst).is_some() {
            sections.push(analyse_section(insts, i));
        }
    }
    sections
}

fn analyse_section(insts: &[Inst], open: usize) -> Section {
    let refuse = |kind: Reason, inst: &Inst, why: String| Section {
        open,
        close: None,
        result: Err(Refusal {
            kind,
            inst: inst.to_string(),
            why,
        }),
    };
    let at = &insts[open];
    let Some(mask) = saveexec(at) else {
        return refuse(Reason::NotWholeWave, at, "not an EXEC save".to_string());
    };

    // The section must select the whole console wave. Anything else — a runtime mask, a 32-bit
    // save, an `s_and_saveexec` — could select fewer lanes, or more than one console wave.
    if !mask.full {
        return refuse(
            Reason::TwoWaves,
            at,
            "the section's mask is not statically all 64 lanes, so it may select more than one \
             console wave"
                .to_string(),
        );
    }
    let Some(saved) = mask.saved else {
        return refuse(
            Reason::Unterminated,
            at,
            "the saved mask is discarded, so it cannot be restored".to_string(),
        );
    };

    // Find where the saved mask is restored. An `exec_lo` half restored from `saved` followed by
    // the `exec_hi` half from `saved + 1` is the two-step form of the same restore.
    let mut close = None;
    let mut j = open + 1;
    while j < insts.len() {
        if saveexec(&insts[j]).is_some() {
            return refuse(
                Reason::TwoWaves,
                &insts[j],
                "a second whole-wave section opens before this one restores its mask".to_string(),
            );
        }
        match restore(&insts[j], saved) {
            Restore::Full => {
                close = Some(j);
                break;
            }
            Restore::Lo
                if insts
                    .get(j + 1)
                    .is_some_and(|n| restore(n, saved) == Restore::Hi) =>
            {
                close = Some(j + 1);
                break;
            }
            _ => {}
        }
        if insts[j].name == "s_endpgm" {
            break;
        }
        j += 1;
    }
    let Some(close) = close else {
        return Section {
            open,
            close: None,
            result: Err(Refusal {
                kind: Reason::Unterminated,
                inst: at.to_string(),
                why: format!(
                    "the mask saved in s[{}:{}] is never restored",
                    saved,
                    saved + 1
                ),
            }),
        };
    };

    let body = &insts[open + 1..close];
    if let Err(refusal) = check_flow(insts, open, close) {
        return Section {
            open,
            close: Some(close),
            result: Err(refusal),
        };
    }
    if !body.iter().any(is_wave_step) {
        return Section {
            open,
            close: Some(close),
            result: Err(Refusal {
                kind: Reason::NotWholeWave,
                inst: at.to_string(),
                why: "no DPP, v_permlanex16, v_readlane or v_cndmask step inside the region"
                    .to_string(),
            }),
        };
    }
    if let Some(inst) = body.iter().find(|i| writes_sgpr(i, saved)) {
        return Section {
            open,
            close: Some(close),
            result: Err(Refusal {
                kind: Reason::MaskOverwritten,
                inst: inst.to_string(),
                why: format!(
                    "the save slot s[{}:{}] is written inside the section",
                    saved,
                    saved + 1
                ),
            }),
        };
    }

    let mut sim = Sim::default();
    for inst in body {
        if let Err(kind) = sim.step(inst) {
            let refusal = match kind {
                StepError::Unmodelled => Refusal {
                    kind: Reason::Unknown,
                    inst: mnemonic(inst),
                    why: "the simulation does not model this instruction, so the values it writes \
                          are unknown"
                        .to_string(),
                },
                StepError::WriteOutsideExec => Refusal {
                    kind: Reason::WriteOutsideExec,
                    inst: inst.to_string(),
                    why: format!(
                        "EXEC was narrowed{} and this writes a VGPR, so the lanes it excludes \
                         would receive a value the wave-wide fold does not describe",
                        sim.narrowed
                            .as_ref()
                            .map(|n| format!(" by '{n}'"))
                            .unwrap_or_default()
                    ),
                },
            };
            return Section {
                open,
                close: Some(close),
                result: Err(refusal),
            };
        }
    }

    let result = sim.recognise(&insts[close]);
    Section {
        open,
        close: Some(close),
        result,
    }
}

/// The EXEC save that opens a candidate section.
#[derive(Debug, Clone, Copy)]
struct SaveMask {
    /// The SGPR pair the incoming mask is written to, if it is written anywhere.
    saved: Option<u16>,
    /// Whether the section selects every lane of one console wave, statically.
    full: bool,
}

fn saveexec(inst: &Inst) -> Option<SaveMask> {
    let base = base_name(inst.name);
    if !base.ends_with("saveexec_b64") && !base.ends_with("saveexec_b32") {
        return None;
    }
    let saved = match inst.ops.first() {
        Some(Operand::Sgpr { n, count: 2 }) => Some(*n),
        _ => None,
    };
    let full = base.ends_with("saveexec_b64")
        && matches!(
            (base, inst.ops.get(1)),
            ("s_or_saveexec_b64", Some(Operand::Int(-1)))
                | ("s_nand_saveexec_b64", Some(Operand::Int(0)))
        );
    Some(SaveMask { saved, full })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restore {
    None,
    /// `s_mov_b64 exec, s[saved:saved+1]`
    Full,
    /// `s_mov_b32 exec_lo, s[saved]`
    Lo,
    /// `s_mov_b32 exec_hi, s[saved+1]`
    Hi,
}

fn restore(inst: &Inst, saved: u16) -> Restore {
    let base = base_name(inst.name);
    let src = match inst.ops.get(1) {
        Some(Operand::Sgpr { n, count }) => (*n, *count),
        _ => return Restore::None,
    };
    match (base, inst.ops.first(), src) {
        ("s_mov_b64", Some(Operand::Special("exec")), (n, 2)) if n == saved => Restore::Full,
        ("s_mov_b32", Some(Operand::Special("exec_lo")), (n, 1)) if n == saved => Restore::Lo,
        ("s_mov_b32", Some(Operand::Special("exec_hi")), (n, 1)) if n == saved + 1 => Restore::Hi,
        _ => Restore::None,
    }
}

/// Whether this instruction writes EXEC (and so narrows the wave the section is modelling).
fn exec_write(inst: &Inst) -> bool {
    if inst.name.starts_with("v_cmpx") {
        return true;
    }
    matches!(
        inst.ops.first(),
        Some(Operand::Special("exec" | "exec_lo" | "exec_hi"))
    )
}

fn writes_sgpr(inst: &Inst, n: u16) -> bool {
    match inst.ops.first() {
        Some(Operand::Sgpr { n: m, count }) => (*m..m.saturating_add(*count as u16)).contains(&n),
        _ => false,
    }
}

fn is_wave_step(inst: &Inst) -> bool {
    matches!(inst.ext, Some(Extension::Dpp(_)))
        || matches!(
            base_name(inst.name),
            "v_permlanex16_b32" | "v_readlane_b32" | "v_cndmask_b32"
        )
}

/// Refuses a section that can be reached more than once per thread group: the whole-wave
/// simulation is only valid if the section runs once.
fn check_flow(insts: &[Inst], open: usize, close: usize) -> Result<(), Refusal> {
    let reached = |inst: &Inst, why: &str| Refusal {
        kind: Reason::ReachedTwice,
        inst: inst.to_string(),
        why: why.to_string(),
    };
    for (i, inst) in insts.iter().enumerate() {
        let Some(target) = branch_target(insts, i) else {
            continue;
        };
        if i >= open && i <= close {
            return Err(reached(
                inst,
                if target <= open {
                    "a branch inside the section jumps back to or before its open"
                } else {
                    "the section contains a branch, so it does not run as one straight-line pass"
                },
            ));
        }
        if i > close && target <= close {
            return Err(reached(
                inst,
                if target <= open {
                    "a loop after the section jumps back over it, so it runs more than once"
                } else {
                    "a branch after the section jumps into it, so the section is entered at a \
                     point where its mask is not established"
                },
            ));
        }
        if i < open && target > open && target <= close {
            return Err(reached(
                inst,
                "a branch enters the section after its open, so its mask is not established",
            ));
        }
    }
    Ok(())
}

/// The instruction index a branch targets, for the SOPP branches the decoder gives an immediate.
fn branch_target(insts: &[Inst], i: usize) -> Option<usize> {
    let inst = &insts[i];
    let base = base_name(inst.name);
    if !(base == "s_branch" || base.starts_with("s_cbranch_")) {
        return None;
    }
    let Some(Operand::Int(simm)) = inst.ops.first() else {
        return None;
    };
    let word = inst.at as i64 + inst.words.len() as i64 + i64::from(*simm);
    let word = usize::try_from(word).ok()?;
    insts.iter().position(|x| x.at == word)
}

fn base_name(name: &str) -> &str {
    name.trim_end_matches("_e32").trim_end_matches("_e64")
}

/// The mnemonic as the decoder prints it, so a refusal names the DPP or SDWA form too.
fn mnemonic(inst: &Inst) -> String {
    match inst.ext {
        Some(Extension::Dpp(_)) => format!("{}_dpp", base_name(inst.name)),
        Some(Extension::Sdwa(_)) => format!("{}_sdwa", base_name(inst.name)),
        None => inst.name.to_string(),
    }
}

/// One lane's value: a constant, a fold of the per-lane input under one operation, or unknown.
///
/// A [`Elem::Fold`] with `op: None` and a single lane is that lane's own input value; with `Some`
/// it is the operation applied over the input lanes in `lanes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Elem {
    Unknown,
    Const(u32),
    Fold {
        op: Option<Op>,
        reg: u16,
        lanes: u64,
    },
}

impl Elem {
    fn input(lane: usize, reg: u16) -> Elem {
        Elem::Fold {
            op: None,
            reg,
            lanes: 1u64 << lane,
        }
    }

    fn describe(self) -> String {
        match self {
            Elem::Unknown => "unknown".to_string(),
            Elem::Const(v) => format!("0x{v:08x}"),
            Elem::Fold {
                op: None,
                reg,
                lanes,
            } => format!("v{reg}[lane {}]", lanes.trailing_zeros()),
            Elem::Fold {
                op: Some(op),
                reg,
                lanes,
            } => format!("{}(v{reg} lanes {})", op.name(), span(lanes)),
        }
    }
}

fn span(lanes: u64) -> String {
    let lo = lanes.trailing_zeros();
    let hi = 63 - lanes.leading_zeros();
    if lanes.count_ones() == hi - lo + 1 {
        format!("{lo}..={hi}")
    } else {
        format!("{} of 0..={hi}", lanes.count_ones())
    }
}

/// Folds `b` into `a` under `op`, keeping the lane set only when the result is still one fold of
/// that operation over this section's per-lane input. Everything else is `Unknown`: a section that
/// adds a constant to a reduction, doubles a lane's value, or mixes two input registers is not a
/// reduction of one operation, and is refused rather than approximated.
fn combine(op: Op, a: Elem, b: Elem) -> Elem {
    match (a, b) {
        (Elem::Const(x), Elem::Const(y)) => match op.fold_const(x, y) {
            Some(v) => Elem::Const(v),
            None => Elem::Unknown,
        },
        (Elem::Const(x), other) | (other, Elem::Const(x)) if x == op.identity() => other,
        (
            Elem::Fold {
                op: ao,
                reg: ar,
                lanes: al,
            },
            Elem::Fold {
                op: bo,
                reg: br,
                lanes: bl,
            },
        ) if ar == br
            && al & bl == 0
            && (ao.is_none() || ao == Some(op))
            && (bo.is_none() || bo == Some(op)) =>
        {
            Elem::Fold {
                op: Some(op),
                reg: ar,
                lanes: al | bl,
            }
        }
        _ => Elem::Unknown,
    }
}

#[derive(Debug, Clone, Copy)]
enum Pred {
    Known(u64),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepError {
    Unmodelled,
    WriteOutsideExec,
}

#[derive(Default)]
struct Sim {
    vgpr: HashMap<u16, [Elem; LANES]>,
    sgpr: HashMap<u16, Elem>,
    pred: Option<Pred>,
    /// The first instruction that made EXEC narrower than the whole wave, if any.
    narrowed: Option<String>,
}

impl Sim {
    fn vgpr_value(&self, n: u16, lane: usize) -> Elem {
        match self.vgpr.get(&n) {
            Some(vec) => vec[lane],
            None => Elem::input(lane, n),
        }
    }

    fn at(&self, op: &Operand, lane: usize) -> Elem {
        match op {
            Operand::Vgpr { n, .. } => self.vgpr_value(*n, lane),
            Operand::Sgpr { n, .. } => self.sgpr.get(n).copied().unwrap_or(Elem::Unknown),
            Operand::Int(v) => Elem::Const(*v as u32),
            Operand::Float(_, f) => Elem::Const(f.to_bits()),
            Operand::Literal(v) => Elem::Const(*v),
            Operand::Imm(v) => Elem::Const(*v as u32),
            _ => Elem::Unknown,
        }
    }

    /// The value of a source that must be the same in every lane — a scalar operand, or a vector
    /// whose lanes all hold the same constant. A vector that differs between lanes is not a
    /// selector this pass can read, so it returns `None` rather than lane 0's value.
    fn uniform(&self, op: &Operand) -> Option<u32> {
        if let Operand::Vgpr { n, .. } = op {
            let lanes = self.vgpr.get(n)?;
            return match lanes[0] {
                Elem::Const(v) if lanes.iter().all(|e| *e == Elem::Const(v)) => Some(v),
                _ => None,
            };
        }
        match self.at(op, 0) {
            Elem::Const(v) => Some(v),
            _ => None,
        }
    }

    fn step(&mut self, inst: &Inst) -> Result<(), StepError> {
        let base = base_name(inst.name);
        // A VGPR write while EXEC is narrower than the whole wave happens only for the selected
        // lanes; the fold this simulation builds would not be what every lane receives.
        if self.narrowed.is_some() && matches!(inst.ops.first(), Some(Operand::Vgpr { .. })) {
            return Err(StepError::WriteOutsideExec);
        }
        if exec_write(inst) {
            self.narrowed = Some(inst.to_string());
            return Ok(());
        }
        match base {
            "s_mov_b32" | "s_movk_i32" => self.scalar_move(inst, base),
            "s_and_b32" => self.scalar_fold(inst, Op::And),
            "s_or_b32" => self.scalar_fold(inst, Op::Or),
            "s_xor_b32" => self.scalar_fold(inst, Op::Xor),
            "s_add_u32" | "s_add_i32" => self.scalar_fold(inst, Op::AddU),
            "s_nop" => Ok(()),
            b if b.starts_with("s_waitcnt") => Ok(()),
            "v_mov_b32" => self.copy(inst),
            "v_readlane_b32" => self.readlane(inst),
            "v_readfirstlane_b32" => self.readfirstlane(inst),
            "v_permlanex16_b32" => self.permlanex16(inst),
            "v_cndmask_b32" => self.cndmask(inst),
            "v_mbcnt_lo_u32_b32" => self.mbcnt(inst, true),
            "v_mbcnt_hi_u32_b32" => self.mbcnt(inst, false),
            b if Cmp::of_inst(b).is_some() => self.compare(inst, Cmp::of_inst(b).unwrap()),
            b if Op::of_inst(b).is_some() => self.valu(inst, Op::of_inst(b).unwrap()),
            _ => Err(StepError::Unmodelled),
        }
    }

    fn scalar_move(&mut self, inst: &Inst, base: &str) -> Result<(), StepError> {
        let Some(n) = sgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        let value = if base == "s_movk_i32" {
            // `s_movk_i32` writes the sign-extended low 16 bits of its immediate.
            match inst.ops.get(1) {
                Some(Operand::Imm(v)) => Elem::Const(((*v as u16 as i16) as i32) as u32),
                _ => return Err(StepError::Unmodelled),
            }
        } else {
            match inst.ops.get(1) {
                Some(op) => self.at(op, 0),
                None => return Err(StepError::Unmodelled),
            }
        };
        self.sgpr.insert(n, value);
        Ok(())
    }

    fn scalar_fold(&mut self, inst: &Inst, op: Op) -> Result<(), StepError> {
        let Some(n) = sgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        let (Some(a), Some(b)) = (inst.ops.get(1), inst.ops.get(2)) else {
            return Err(StepError::Unmodelled);
        };
        let v = combine(op, self.at(a, 0), self.at(b, 0));
        self.sgpr.insert(n, v);
        Ok(())
    }

    fn copy(&mut self, inst: &Inst) -> Result<(), StepError> {
        let Some(dst) = vgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        let mut out = [Elem::Unknown; LANES];
        match inst.ext {
            Some(Extension::Dpp(ext)) => {
                let dpp = Dpp::parse(ext);
                let src0 = Operand::Vgpr {
                    n: dpp.src0,
                    count: 1,
                };
                for (lane, slot) in out.iter_mut().enumerate() {
                    *slot = match dpp.read(lane)? {
                        DppRead::Own => self.at(&src0, lane),
                        DppRead::Zero => Elem::Const(0),
                        DppRead::Lane(j) => self.at(&src0, j),
                    };
                }
            }
            Some(Extension::Sdwa(_)) => return Err(StepError::Unmodelled),
            None => {
                let Some(src) = inst.ops.get(1) else {
                    return Err(StepError::Unmodelled);
                };
                for (lane, slot) in out.iter_mut().enumerate() {
                    *slot = self.at(src, lane);
                }
            }
        }
        self.vgpr.insert(dst, out);
        Ok(())
    }

    fn valu(&mut self, inst: &Inst, op: Op) -> Result<(), StepError> {
        let Some(dst) = vgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        let mut out = [Elem::Unknown; LANES];
        match inst.ext {
            Some(Extension::Dpp(ext)) => {
                // gfx10's DPP extension word holds the source that is permuted in its low byte; the
                // instruction word's own src1 field is used as it stands.
                let dpp = Dpp::parse(ext);
                let src0 = Operand::Vgpr {
                    n: dpp.src0,
                    count: 1,
                };
                let src1 = inst.ops.get(2);
                for (lane, slot) in out.iter_mut().enumerate() {
                    let a = match dpp.read(lane)? {
                        DppRead::Own => self.at(&src0, lane),
                        DppRead::Zero => Elem::Const(0),
                        DppRead::Lane(j) => self.at(&src0, j),
                    };
                    *slot = match src1 {
                        Some(s) => combine(op, a, self.at(s, lane)),
                        None => a,
                    };
                }
            }
            Some(Extension::Sdwa(_)) => return Err(StepError::Unmodelled),
            None => {
                let (Some(a), Some(b)) = (inst.ops.get(1), inst.ops.get(2)) else {
                    return Err(StepError::Unmodelled);
                };
                for (lane, slot) in out.iter_mut().enumerate() {
                    *slot = combine(op, self.at(a, lane), self.at(b, lane));
                }
            }
        }
        self.vgpr.insert(dst, out);
        Ok(())
    }

    fn readlane(&mut self, inst: &Inst) -> Result<(), StepError> {
        let Some(dst) = sgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        let (Some(src), Some(lane)) = (inst.ops.get(1), inst.ops.get(2)) else {
            return Err(StepError::Unmodelled);
        };
        let lane = match lane {
            Operand::Int(v) if (0..LANES as i32).contains(v) => *v as usize,
            Operand::Literal(v) if (*v as usize) < LANES => *v as usize,
            _ => return Err(StepError::Unmodelled),
        };
        let value = self.at(src, lane);
        self.sgpr.insert(dst, value);
        Ok(())
    }

    /// With EXEC at the whole wave the first active lane is lane 0, so this is a lane-0 read.
    fn readfirstlane(&mut self, inst: &Inst) -> Result<(), StepError> {
        let Some(dst) = sgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        let Some(src) = inst.ops.get(1) else {
            return Err(StepError::Unmodelled);
        };
        let value = self.at(src, 0);
        self.sgpr.insert(dst, value);
        Ok(())
    }

    fn permlanex16(&mut self, inst: &Inst) -> Result<(), StepError> {
        let Some(dst) = vgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        let (Some(src), Some(sel_lo), Some(sel_hi)) =
            (inst.ops.get(1), inst.ops.get(2), inst.ops.get(3))
        else {
            return Err(StepError::Unmodelled);
        };
        let (Some(lo), Some(hi)) = (self.uniform(sel_lo), self.uniform(sel_hi)) else {
            // A runtime selector is a permute this pass cannot describe; refuse by name.
            return Err(StepError::Unmodelled);
        };
        let mut out = [Elem::Unknown; LANES];
        for (lane, slot) in out.iter_mut().enumerate() {
            *slot = self.at(src, permlanex16_lane(lane, lo, hi));
        }
        self.vgpr.insert(dst, out);
        Ok(())
    }

    fn cndmask(&mut self, inst: &Inst) -> Result<(), StepError> {
        let Some(dst) = vgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        let (Some(a), Some(b)) = (inst.ops.get(1), inst.ops.get(2)) else {
            return Err(StepError::Unmodelled);
        };
        let mut out = [Elem::Unknown; LANES];
        match self.pred {
            Some(Pred::Known(mask)) => {
                for (lane, slot) in out.iter_mut().enumerate() {
                    *slot = if mask & (1u64 << lane) != 0 {
                        self.at(b, lane)
                    } else {
                        self.at(a, lane)
                    };
                }
            }
            _ => {
                for (lane, slot) in out.iter_mut().enumerate() {
                    let x = self.at(a, lane);
                    let y = self.at(b, lane);
                    *slot = if x == y { x } else { Elem::Unknown };
                }
            }
        }
        self.vgpr.insert(dst, out);
        Ok(())
    }

    /// `v_mbcnt_lo/hi_u32_b32`: `base + the number of active lanes below this lane`, counted only
    /// for the lanes in this instruction's half of the wave — a lane in the other half keeps
    /// `base`. EXEC is the whole wave inside a section, so the count is the lane's own index: the
    /// pair `v_mbcnt_lo_u32_b32 v, -1, 0` / `v_mbcnt_hi_u32_b32 v, -1, v` is the wave64 lane-id
    /// idiom, and it only produces the lane index because the other half passes `base` through.
    fn mbcnt(&mut self, inst: &Inst, low: bool) -> Result<(), StepError> {
        let Some(dst) = vgpr_dst(inst) else {
            return Err(StepError::Unmodelled);
        };
        // The base is a source like any other, so it is read per lane.
        let mut out = [Elem::Unknown; LANES];
        for (lane, slot) in out.iter_mut().enumerate() {
            let base = inst
                .ops
                .get(2)
                .map(|op| self.at(op, lane))
                .unwrap_or(Elem::Const(0));
            let inside = if low { lane < 32 } else { lane >= 32 };
            *slot = if inside {
                combine(Op::AddU, Elem::Const(lane as u32), base)
            } else {
                base
            };
        }
        self.vgpr.insert(dst, out);
        Ok(())
    }

    fn compare(&mut self, inst: &Inst, cmp: Cmp) -> Result<(), StepError> {
        if !matches!(inst.ops.first(), Some(Operand::Special("vcc_lo"))) {
            return Err(StepError::Unmodelled);
        }
        let (Some(a), Some(b)) = (inst.ops.get(1), inst.ops.get(2)) else {
            return Err(StepError::Unmodelled);
        };
        let mut mask = 0u64;
        for lane in 0..LANES {
            let (Elem::Const(x), Elem::Const(y)) = (self.at(a, lane), self.at(b, lane)) else {
                self.pred = Some(Pred::Unknown);
                return Ok(());
            };
            if cmp.test(x, y) {
                mask |= 1u64 << lane;
            }
        }
        self.pred = Some(Pred::Known(mask));
        Ok(())
    }

    /// Looks for a whole-wave result in the registers the section wrote.
    fn recognise(&self, last: &Inst) -> Result<WholeWave, Refusal> {
        // (kind, op, input VGPR, result VGPR)
        let mut found: Vec<(Kind, Op, u16, u16)> = Vec::new();
        let mut regs: Vec<(&u16, &[Elem; LANES])> = self.vgpr.iter().collect();
        regs.sort_by_key(|(n, _)| **n);
        for (n, vector) in regs {
            let hit = reduction_op(vector)
                .map(|op| (Kind::Reduction, op))
                .or_else(|| prefix_op(vector).map(|op| (Kind::Prefix, op)));
            let Some((kind, op)) = hit else {
                continue;
            };
            let Some(input) = input_vgpr(vector, kind) else {
                continue;
            };
            // Two registers can end up holding the same whole-wave result (a fold in place and its
            // broadcast). The semantic result is reported once, against the lowest-numbered
            // register that holds it.
            if !found.iter().any(|hit| (hit.0, hit.1) == (kind, op)) {
                found.push((kind, op, input, *n));
            }
        }
        match found.as_slice() {
            [] => Err(Refusal {
                kind: Reason::NotReduction,
                inst: last.to_string(),
                why: format!(
                    "the section's last values are {} (lane 0), {} (lane 1) and {} (lane 63)",
                    self.lane_summary(0),
                    self.lane_summary(1),
                    self.lane_summary(LANES - 1)
                ),
            }),
            [hit] => Ok(WholeWave {
                op: hit.1,
                kind: hit.0,
                lanes: LANES as u32,
                input_vgpr: hit.2,
                result_vgpr: hit.3,
            }),
            hits => Err(Refusal {
                kind: Reason::NotReduction,
                inst: last.to_string(),
                why: format!(
                    "the section computes more than one whole-wave result: {}",
                    hits.iter()
                        .map(|(kind, op, _, _)| format!("{kind:?}({})", op.name()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }),
        }
    }

    fn lane_summary(&self, lane: usize) -> String {
        let mut regs: Vec<(&u16, &[Elem; LANES])> = self.vgpr.iter().collect();
        regs.sort_by_key(|(n, _)| **n);
        match regs.first() {
            Some((n, vector)) => format!("v{n} = {}", vector[lane].describe()),
            None => "unknown".to_string(),
        }
    }
}

fn vgpr_dst(inst: &Inst) -> Option<u16> {
    match inst.ops.first() {
        Some(Operand::Vgpr { n, .. }) => Some(*n),
        _ => None,
    }
}

fn sgpr_dst(inst: &Inst) -> Option<u16> {
    match inst.ops.first() {
        Some(Operand::Sgpr { n, .. }) => Some(*n),
        _ => None,
    }
}

fn reduction_op(v: &[Elem; LANES]) -> Option<Op> {
    let Elem::Fold {
        op: Some(op),
        reg,
        lanes: ALL,
    } = v[0]
    else {
        return None;
    };
    v.iter()
        .all(|e| {
            *e == Elem::Fold {
                op: Some(op),
                reg,
                lanes: ALL,
            }
        })
        .then_some(op)
}

fn prefix_op(v: &[Elem; LANES]) -> Option<Op> {
    // Lane 1 is the first lane whose prefix is a fold of more than one input, so it pins the
    // operation and the input register. Lane 0's prefix is that lane's input on its own, which the
    // simulation still carries with no operation attached, and which is consistent with any.
    let Elem::Fold {
        op: Some(op), reg, ..
    } = v[1]
    else {
        return None;
    };
    for (lane, e) in v.iter().enumerate() {
        let want = Elem::Fold {
            op: Some(op),
            reg,
            lanes: u64::MAX >> (LANES - 1 - lane),
        };
        let bare_input = Elem::Fold {
            op: None,
            reg,
            lanes: 1,
        };
        if *e != want && !(lane == 0 && *e == bare_input) {
            return None;
        }
    }
    Some(op)
}

/// The register a recognised value folded: lane 0 of a reduction, lane 1 of a prefix (whose lane 0
/// is the bare input). Both helpers above already pinned the register, so this is only a read.
fn input_vgpr(v: &[Elem; LANES], kind: Kind) -> Option<u16> {
    let e = match kind {
        Kind::Reduction => v[0],
        Kind::Prefix => v[1],
    };
    match e {
        Elem::Fold {
            op: Some(_), reg, ..
        } => Some(reg),
        _ => None,
    }
}

/// Where a DPP step reads its permuted source for one lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DppRead {
    /// This lane keeps its own source; the row or bank mask switched the permute off.
    Own,
    /// A permuted source lane.
    Lane(usize),
    /// The read falls outside the 16-lane row, which reads zero when `bound_ctrl` is zero.
    Zero,
}

/// The gfx10 DPP extension word.
///
/// Layout, measured from `llvm-mc -arch=amdgcn -mcpu=gfx1030 -show-encoding`:
/// `[7:0]` the permuted source (VGPR only), `[16:8]` the control, `[19]` `bound_ctrl`,
/// `[27:24]` `row_mask`, `[31:28]` `bank_mask`. The control is `0x100 | n` for `row_shl:n`,
/// `0x110 | n` for `row_shr:n`, `0x120 | n` for `row_ror:n`, `0x150 | n` for `row_share:n`,
/// `0x160 | n` for `row_xmask:n`, and the four packed 2-bit selectors for `quad_perm`.
#[derive(Debug, Clone, Copy)]
struct Dpp {
    control: u32,
    row_mask: u8,
    bank_mask: u8,
    bound_ctrl: bool,
    src0: u16,
}

impl Dpp {
    fn parse(ext: u32) -> Dpp {
        Dpp {
            control: (ext >> 8) & 0x1ff,
            row_mask: ((ext >> 24) & 0xf) as u8,
            bank_mask: ((ext >> 28) & 0xf) as u8,
            bound_ctrl: (ext >> 19) & 1 != 0,
            src0: (ext & 0xff) as u16,
        }
    }

    fn read(&self, lane: usize) -> Result<DppRead, StepError> {
        if self.bound_ctrl {
            // `bound_ctrl:1` makes an out-of-row read keep some other value; the design note's rule
            // is to refuse a step rather than guess, so this is unmodelled rather than assumed.
            return Err(StepError::Unmodelled);
        }
        let row = lane / 16;
        let offset = lane % 16;
        let bank = offset / 4;
        if self.row_mask & (1 << row) == 0 || self.bank_mask & (1 << bank) == 0 {
            return Ok(DppRead::Own);
        }
        let base = row * 16;
        let n = (self.control & 0xf) as usize;
        if self.control < 0x100 {
            // quad_perm packs one 2-bit selector per lane of the quad in its low byte.
            let pick = (self.control >> (2 * (offset & 3))) & 3;
            return Ok(DppRead::Lane(base + (offset & !3) + pick as usize));
        }
        match self.control & 0x1f0 {
            0x100 => Ok(if offset + n < 16 {
                DppRead::Lane(base + offset + n)
            } else {
                DppRead::Zero
            }),
            0x110 => Ok(if offset >= n {
                DppRead::Lane(base + offset - n)
            } else {
                DppRead::Zero
            }),
            0x120 => Ok(DppRead::Lane(base + (offset + 16 - n) % 16)),
            _ => Err(StepError::Unmodelled),
        }
    }
}

/// The lane `v_permlanex16_b32` reads for `lane`.
///
/// Each lane reads the *opposite* 16-lane row inside its own 32-lane half. The selectors are one
/// 16-entry nibble table: entry `k` (0..15) is nibble `k & 7` of `src1` for entries 0..7 and of
/// `src2` for entries 8..15, and it names the lane inside the other row that lane `k` reads. An
/// all-ones selector therefore broadcasts the other row's last lane; the identity permutation is
/// the 64-bit table `0xfedcba98_76543210` (lane `i` reads `i ^ 16`).
fn permlanex16_lane(lane: usize, sel_lo: u32, sel_hi: u32) -> usize {
    let half = lane & !31;
    let other = ((lane >> 4) & 1) ^ 1;
    let offset = lane & 15;
    let selector = if offset < 8 { sel_lo } else { sel_hi };
    let pick = (selector >> ((offset & 7) * 4)) & 0xf;
    half | (other << 4) | pick as usize
}

#[derive(Debug, Clone, Copy)]
enum Cmp {
    GtU,
    GeU,
    LtU,
    LeU,
    EqU,
    NeU,
    GtI,
    GeI,
    LtI,
    LeI,
    EqI,
    NeI,
}

impl Cmp {
    fn of_inst(base: &str) -> Option<Cmp> {
        Some(match base {
            "v_cmp_gt_u32" => Cmp::GtU,
            "v_cmp_ge_u32" => Cmp::GeU,
            "v_cmp_lt_u32" => Cmp::LtU,
            "v_cmp_le_u32" => Cmp::LeU,
            "v_cmp_eq_u32" => Cmp::EqU,
            "v_cmp_ne_u32" => Cmp::NeU,
            "v_cmp_gt_i32" => Cmp::GtI,
            "v_cmp_ge_i32" => Cmp::GeI,
            "v_cmp_lt_i32" => Cmp::LtI,
            "v_cmp_le_i32" => Cmp::LeI,
            "v_cmp_eq_i32" => Cmp::EqI,
            "v_cmp_ne_i32" => Cmp::NeI,
            _ => return None,
        })
    }

    fn test(self, a: u32, b: u32) -> bool {
        use std::cmp::Ordering;
        let ord = match self {
            Cmp::GtU | Cmp::GeU | Cmp::LtU | Cmp::LeU => a.cmp(&b),
            _ => (a as i32).cmp(&(b as i32)),
        };
        match self {
            Cmp::GtU | Cmp::GtI => ord == Ordering::Greater,
            Cmp::GeU | Cmp::GeI => ord != Ordering::Less,
            Cmp::LtU | Cmp::LtI => ord == Ordering::Less,
            Cmp::LeU | Cmp::LeI => ord != Ordering::Greater,
            Cmp::EqU | Cmp::EqI => ord == Ordering::Equal,
            Cmp::NeU | Cmp::NeI => ord != Ordering::Equal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpp_control_layout_matches_llvm() {
        // v_mov_b32_dpp v1, v2 row_shr:1, as llvm-mc encodes it for gfx1030.
        let dpp = Dpp::parse(0xff01_1102);
        assert_eq!(dpp.src0, 2);
        assert_eq!(dpp.row_mask, 0xf);
        assert_eq!(dpp.bank_mask, 0xf);
        assert!(!dpp.bound_ctrl);
        assert_eq!(dpp.read(5), Ok(DppRead::Lane(4)));
        assert_eq!(dpp.read(0), Ok(DppRead::Zero));
        // The same step shifted by two, so the control field really is the shift.
        assert_eq!(Dpp::parse(0xff01_1202).read(5), Ok(DppRead::Lane(3)));
        // row_shl moves the other way and falls off the top of the row.
        assert_eq!(Dpp::parse(0xff01_0102).read(5), Ok(DppRead::Lane(6)));
        assert_eq!(Dpp::parse(0xff01_0102).read(15), Ok(DppRead::Zero));
        // quad_perm:[1,0,3,2].
        let quad = Dpp::parse(0xff00_b102);
        assert_eq!(quad.read(0), Ok(DppRead::Lane(1)));
        assert_eq!(quad.read(1), Ok(DppRead::Lane(0)));
        assert_eq!(quad.read(2), Ok(DppRead::Lane(3)));
        assert_eq!(quad.read(3), Ok(DppRead::Lane(2)));
        // A masked-off row keeps its own source.
        assert_eq!(
            Dpp::parse(0xff01_1102 & !0x0f00_0000).read(0),
            Ok(DppRead::Own)
        );
        // bound_ctrl:1 is not modelled.
        assert!(Dpp::parse(0xff09_1102).read(5).is_err());
        // row_share / row_xmask are not modelled.
        assert!(Dpp::parse(0xff01_5102).read(5).is_err());
    }

    #[test]
    fn permlane_selectors_are_read_per_lane() {
        // All nibbles 0xf: every lane reads the other row's lane 15.
        assert_eq!(permlanex16_lane(0, u32::MAX, u32::MAX), 31);
        assert_eq!(permlanex16_lane(3, u32::MAX, u32::MAX), 31);
        assert_eq!(permlanex16_lane(16, u32::MAX, u32::MAX), 15);
        assert_eq!(permlanex16_lane(63, u32::MAX, u32::MAX), 47);
        // The identity table is one 64-bit nibble table, so lane i reads lane i ^ 16.
        for lane in 0..LANES {
            assert_eq!(permlanex16_lane(lane, 0x7654_3210, 0xfedc_ba98), lane ^ 16);
        }
        // Entries 8..15 of a row come from src2, not src1.
        assert_eq!(permlanex16_lane(9, 0x7654_3210, 0), 16);
        assert_eq!(permlanex16_lane(9, 0, 0xfedc_ba98), 16 | 9);
        assert_eq!(permlanex16_lane(1, 0x7654_3210, 0), 16 | 1);
    }

    #[test]
    fn a_fold_only_combines_disjoint_lanes_of_one_register() {
        let a = Elem::input(3, 0);
        let b = Elem::input(5, 0);
        let sum = combine(Op::AddU, a, b);
        assert_eq!(
            sum,
            Elem::Fold {
                op: Some(Op::AddU),
                reg: 0,
                lanes: (1 << 3) | (1 << 5)
            }
        );
        // The same lane twice is a doubling, which is not one fold.
        assert_eq!(combine(Op::AddU, a, a), Elem::Unknown);
        // Two input registers are two different inputs.
        assert_eq!(combine(Op::AddU, a, Elem::input(5, 1)), Elem::Unknown);
        // Adding the neutral element changes nothing; adding anything else is not a pure fold.
        assert_eq!(combine(Op::AddU, a, Elem::Const(0)), a);
        assert_eq!(combine(Op::AddU, a, Elem::Const(1)), Elem::Unknown);
        // ... and the neutral element depends on the operation.
        assert_eq!(combine(Op::MinU, a, Elem::Const(u32::MAX)), a);
        assert_eq!(combine(Op::MinU, a, Elem::Const(0)), Elem::Unknown);
        // Folding a different operation into a fold is not this fold.
        let min = combine(Op::MinU, a, b);
        assert_eq!(combine(Op::AddU, min, Elem::input(7, 0)), Elem::Unknown);
    }

    #[test]
    fn constant_folding_uses_the_operation() {
        assert_eq!(
            combine(Op::AddU, Elem::Const(2), Elem::Const(3)),
            Elem::Const(5)
        );
        assert_eq!(
            combine(Op::MinI, Elem::Const(0xffff_ffff), Elem::Const(7)),
            Elem::Const(0xffff_ffff)
        );
        assert_eq!(
            combine(
                Op::AddF,
                Elem::Const(1.5f32.to_bits()),
                Elem::Const(2.0f32.to_bits())
            ),
            Elem::Const(3.5f32.to_bits())
        );
        // `v_add_f16` is not folded on constants: that needs half-float arithmetic.
        assert_eq!(
            combine(Op::AddF16Lo, Elem::Const(1), Elem::Const(2)),
            Elem::Unknown
        );
    }

    #[test]
    fn mbcnt_builds_the_lane_index_from_the_two_halves() {
        // `v_mbcnt_lo_u32_b32 v4, -1, 0` then `v_mbcnt_hi_u32_b32 v4, -1, v4`, the wave64 lane-id
        // idiom: the low instruction fills lanes 0..31 and passes its base (0) through above, and
        // the high instruction adds the lane index above 31 while passing the low half through.
        let lo = |lane: usize| Elem::Const(lane as u32);
        let mut sim = Sim::default();
        let insts = crate::decode::decode(&[
            0xd765_0004,
            0x0001_00c1, // v_mbcnt_lo_u32_b32 v4, -1, 0
            0xd766_0004,
            0x0002_08c1, // v_mbcnt_hi_u32_b32 v4, -1, v4
            0xbf81_0000,
        ])
        .unwrap();
        sim.step(&insts[0]).unwrap();
        for lane in 0..LANES {
            let want = if lane < 32 { lo(lane) } else { Elem::Const(0) };
            assert_eq!(sim.vgpr_value(4, lane), want, "lo lane {lane}");
        }
        sim.step(&insts[1]).unwrap();
        for lane in 0..LANES {
            assert_eq!(sim.vgpr_value(4, lane), lo(lane), "lane {lane}");
        }
    }

    #[test]
    fn a_per_lane_permlane_selector_is_not_read_as_lane_zero() {
        let mut sim = Sim::default();
        // v4 = the lane's own index, from the mbcnt pair.
        let mbcnt = crate::decode::decode(&[
            0xd765_0004,
            0x0001_00c1, // v_mbcnt_lo_u32_b32 v4, -1, 0
            0xd766_0004,
            0x0002_08c1, // v_mbcnt_hi_u32_b32 v4, -1, v4
            0xbf81_0000,
        ])
        .unwrap();
        sim.step(&mbcnt[0]).unwrap();
        sim.step(&mbcnt[1]).unwrap();
        let per_lane = Operand::Vgpr { n: 4, count: 1 };
        assert_eq!(sim.uniform(&per_lane), None);

        // A vector that is the same constant in every lane is a selector.
        sim.vgpr.insert(5, [Elem::Const(0x7654_3210); LANES]);
        assert_eq!(
            sim.uniform(&Operand::Vgpr { n: 5, count: 1 }),
            Some(0x7654_3210)
        );

        // So a permute whose selector is per-lane is refused rather than read as lane 0's value.
        let mut inst = crate::decode::decode(&[
            0xd778_0003,
            0x0008_0501, // v_permlanex16_b32 v3, v1, s2, s2
            0xbf81_0000,
        ])
        .unwrap();
        inst[0].ops[2] = per_lane.clone();
        inst[0].ops[3] = per_lane;
        assert_eq!(sim.step(&inst[0]), Err(StepError::Unmodelled));
    }

    #[test]
    fn every_operation_has_a_name_and_an_identity() {
        for op in Op::ALL {
            assert!(!op.name().is_empty());
            // The identity folds away for its own operation...
            let input = Elem::input(2, 4);
            assert_eq!(combine(op, input, Elem::Const(op.identity())), input);
            // ... and folding it with itself yields itself.
            assert_eq!(
                combine(op, Elem::Const(op.identity()), Elem::Const(op.identity())),
                match op {
                    Op::AddF16Lo => Elem::Unknown,
                    _ => Elem::Const(op.identity()),
                }
            );
        }
    }

    #[test]
    fn recognised_layouts_are_reduction_or_prefix() {
        let all: [Elem; LANES] = std::array::from_fn(|_| Elem::Fold {
            op: Some(Op::AddU),
            reg: 7,
            lanes: ALL,
        });
        assert_eq!(reduction_op(&all), Some(Op::AddU));
        assert_eq!(prefix_op(&all), None);

        let prefix: [Elem; LANES] = std::array::from_fn(|lane| Elem::Fold {
            op: Some(Op::AddU),
            reg: 7,
            lanes: u64::MAX >> (LANES - 1 - lane),
        });
        assert_eq!(prefix_op(&prefix), Some(Op::AddU));
        assert_eq!(reduction_op(&prefix), None);

        // A row-local prefix is neither: the 64-lane result is what a lowering has to produce.
        let row: [Elem; LANES] = std::array::from_fn(|lane| Elem::Fold {
            op: Some(Op::AddU),
            reg: 7,
            lanes: (u64::MAX >> (LANES - 1 - lane)) & !((1u64 << (lane & !15)) - 1),
        });
        assert_eq!(prefix_op(&row), None);
        assert_eq!(reduction_op(&row), None);
    }
}
