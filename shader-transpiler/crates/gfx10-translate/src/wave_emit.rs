//! Whole-wave **emission**: the HLSL half of problem 1 in
//! `docs/research/wave64-lowering-design.md`.
//!
//! [`crate::wave::analyse`] recognises a section as a reduction or a prefix of one associative
//! operation over the console's 64 lanes. This module turns that recognition into HLSL that
//! computes the same value when the console wave runs as a **host wave of 32 lanes**, i.e. as the
//! pair of 32-lane host waves the console's 64 lanes become. The idea is the reference project's
//! (`crates/victory-shader/src/emit/wave.rs` in VIctory/Halfwave, per
//! `docs/research/victory-halfwave-adaptation-audit.md`); the cross-half `groupshared` exchange is
//! the shape `docs/research/wave64-lowering-design.md` describes.
//!
//! [`crate::translate_compute_blobs`] is the only caller: it emits one snippet per recognised
//! whole-wave section of a compute shader and replaces the section with
//! [`call_text_with`]'s call (task-33 slice 3). [`crate::translate::translate_pair`] does not use
//! it, the shader gate is unchanged, and the emitted HLSL is **not compiled** on this host — so no
//! pipeline passes that did not before.
//!
//! # What a host wave32 program needs
//!
//! The console's lanes 0..31 and 32..63 are two consecutive host waves. A DXIL/HLSL wave
//! intrinsic sees only one of them, so:
//!
//! * a **reduction** is the fold of the two halves' partial results. Every lane computes its own
//!   half's partial with `WaveActive*`, lane 0 of each host wave writes that partial to a
//!   `groupshared` slot, `GroupMemoryBarrierWithGroupSync()` makes it visible, and every lane
//!   folds its own partial with its partner wave's (`bx_wave ^ 1`).
//! * a **prefix** is the inclusive prefix inside the half, plus the low half's total for every lane
//!   in the high half. Each host wave computes `WavePrefixSum` (exclusive) plus its own value; the
//!   high half adds the low half's `WaveActiveSum` read from the same `groupshared` exchange.
//!
//! # `Op` to intrinsic
//!
//! | `Op` | `Reduction` | `Prefix` | half-combine |
//! | --- | --- | --- | --- |
//! | `AddU` | `WaveActiveSum(uint)` | `WavePrefixSum(uint) + value` | `+` |
//! | `AddF` | `WaveActiveSum(float)` | `WavePrefixSum(float) + value` | `+` |
//! | `MinU` | `WaveActiveMin(uint)` | refused | `min` |
//! | `MaxU` | `WaveActiveMax(uint)` | refused | `max` |
//! | `MinI` | `WaveActiveMin(int)` | refused | `min` |
//! | `MaxI` | `WaveActiveMax(int)` | refused | `max` |
//! | `MinF` | `WaveActiveMin(float)` | refused | `min` |
//! | `MaxF` | `WaveActiveMax(float)` | refused | `max` |
//! | `Or` | `WaveActiveBitOr(uint)` | refused | `\|` |
//! | `And` | `WaveActiveBitAnd(uint)` | refused | `&` |
//! | `Xor` | `WaveActiveBitXor(uint)` | refused | `^` |
//! | `AddF16Lo` | refused | refused | — |
//!
//! The translator's registers are `uint vN`, so signed and float values are reinterpreted with
//! `asint` / `asfloat` and the result is written back with `asuint`, bit-exactly.
//!
//! # What is emitted
//!
//! One self-contained global-scope snippet per section: a `groupshared` array, named
//! `bx_wave64_s{section}`, and a function that takes the host group index and the input register by
//! value and writes the result register through an `out` parameter. The function is called by
//! every thread of the thread group:
//!
//! ```hlsl
//! bx_wave64_s0_reduction_add_u(SV_GroupIndex, v0, v1);
//! ```
//!
//! The names are prefixed `bx_` and carry the section's ordinal, so two consecutive sections that
//! write the same register from the same input still declare distinct globals. `WholeWaveIo`
//! documents that ordinal.
//!
//! # Assumptions the emission makes
//!
//! * The section is in a **compute shader** whose thread group is at most 1024 threads (the D3D12
//!   limit), so `groupshared ... [32]` has a slot for every host wave.
//! * Every 64-lane console wave that contains a section is fully resident in the group: the group
//!   size is a multiple of 64 (and at least 64), so the partner host wave has written its slot
//!   before the barrier. A group of 32 threads, or a partial console wave at the end of a group,
//!   would read a slot no thread wrote.
//! * Host waves are consecutive 32-thread slices of `SV_GroupIndex`: the console's lane `i` is
//!   `SV_GroupIndex == base + i`, and the console wave is `base / 64 * 64 ..+ 64`. The caller reads
//!   `SV_GroupIndex` in the entry point and passes it; `SV_GroupIndex` is not a valid semantic on a
//!   helper function's parameter.
//! * Every thread of the group reaches the call, so `WaveActiveSum`/`WaveActiveMin`/... see all 32
//!   lanes of the host wave and every thread participates in the barrier. The recognition already
//!   requires the console section to select the full 64-lane wave; this is the host-side half of
//!   the same precondition.
//! * The target is SM 6.0 or newer (the wave intrinsics), compiled by DXC.
//!
//! # Limitations
//!
//! * **Floating-point reductions and prefixes are not bit-identical to the console's expansion.**
//!   The console adds in its own tree order, one `v_add_f32` at a time; `WaveActiveSum` and the
//!   cross-half combine add in a different order, so the result can differ in the last bits, and a
//!   NaN can propagate differently through `min`/`max`. Integer and bitwise operations are exact.
//! * The host wave is assumed to contain 32 consecutive `SV_GroupIndex` values. A host that formed
//!   waves differently would compute a wrong result rather than refuse; that behaviour has not
//!   been measured here.
//! * Only a 32-lane host is lowered. [`emit_hlsl`] refuses a 64-lane host (`wave32 == false`)
//!   rather than emitting a second code path nobody exercises.
//! * Only compute shaders are covered: the cross-half exchange needs `groupshared`, which vertex
//!   and pixel shaders do not have. The signature carries no stage, so a caller must not use this
//!   for a VS/PS section; a different exchange (there is no `groupshared` there) would be needed.
//! * No half-precision operation is emitted: [`crate::wave::Op::AddF16Lo`] is refused because the
//!   console rounds each `v_add_f16` step in half precision while an HLSL float wave sum rounds
//!   once, and only the low 16 bits of each lane participate.
//! * The emitted HLSL has **not been compiled** in this slice: no DXC run and no GPU run was made.
//!   It is checked by exact-text unit tests, which pin the intrinsic and the cross-half exchange,
//!   not by a shader compiler.

use crate::wave::{Kind, Op, WholeWave, WholeWaveIo};
use std::fmt;

/// `groupshared` slots the emitted array declares: one per possible host wave in a 1024-thread
/// group.
pub const SCRATCH_SLOTS: usize = 32;

/// Why a recognised section was not emitted.
///
/// Refusal is a first-class output: [`try_emit_hlsl`] returns this instead of a string, and
/// [`emit_hlsl`] returns `None` for the same cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmitRefusal(pub &'static str);

impl fmt::Display for EmitRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for EmitRefusal {}

const REFUSE_WAVE64_HOST: &str = "the host wave is 64 lanes, so the console's wave already is \
                                  the host wave; this emitter produces only the 32-lane \
                                  cross-half lowering";
const REFUSE_NOT_64: &str = "the recognised value is not over the console's 64 lanes; only a \
                             64-lane wave is lowered";
const REFUSE_F16: &str = "AddF16Lo: no HLSL wave intrinsic reproduces v_add_f16 on the low 16 \
                          bits of each lane — the console rounds every half-precision step in its \
                          own order, so a float wave sum would round differently; refused rather \
                          than emitted approximately";
const REFUSE_PREFIX: &str = "a wave prefix of an operation other than a sum has no HLSL wave \
                             intrinsic (WavePrefixSum is the only prefix DXIL provides)";

/// HLSL for one recognised whole-wave value, or `None` if it cannot be emitted exactly.
///
/// This is [`try_emit_hlsl`] with the refusal discarded. Use `try_emit_hlsl` when the reason
/// matters, which for a refusal is always.
pub fn emit_hlsl(ww: &WholeWave, io: &WholeWaveIo, wave32: bool) -> Option<String> {
    try_emit_hlsl(ww, io, wave32).ok()
}

/// HLSL for one recognised whole-wave value, or the reason it is refused.
///
/// The returned snippet is one self-contained global-scope unit for the section described by `ww`
/// and `io`: a `groupshared` array plus a function taking the host group index, the input register
/// and an `out` result register. The function must be called by every thread of the thread group,
/// as `bx_wave64_s{section}_...` (the emitted comment names the exact call). See the module
/// documentation for the assumptions and limitations.
///
/// Refused, with a reason: a 64-lane host (`!wave32`), a value recognised over a width other than
/// 64, `AddF16Lo`, and any prefix other than `AddU`/`AddF`.
pub fn try_emit_hlsl(
    ww: &WholeWave,
    io: &WholeWaveIo,
    wave32: bool,
) -> Result<String, EmitRefusal> {
    if !wave32 {
        return Err(EmitRefusal(REFUSE_WAVE64_HOST));
    }
    if ww.lanes != 64 {
        return Err(EmitRefusal(REFUSE_NOT_64));
    }
    if ww.op == Op::AddF16Lo {
        return Err(EmitRefusal(REFUSE_F16));
    }
    match ww.kind {
        Kind::Reduction => Ok(emit_reduction(ww, io)),
        Kind::Prefix => match ww.op {
            Op::AddU | Op::AddF => Ok(emit_prefix(ww, io)),
            _ => Err(EmitRefusal(REFUSE_PREFIX)),
        },
    }
}

/// The call a translated section must make, e.g.
/// `bx_wave64_s0_reduction_add_u(SV_GroupIndex, v5, v6);`.
///
/// The emitted snippet carries the same text in a comment, so a caller can use this instead of
/// re-deriving the function name. Registers are `uint` in the caller, which is what the helper's
/// `uint` parameters are; the float operations do the `asfloat` inside the helper.
pub fn call_text(ww: &WholeWave, io: &WholeWaveIo) -> String {
    call_text_with(ww, io, "SV_GroupIndex")
}

/// [`call_text`] with the group-index expression the caller has in scope. The call must name the
/// caller's own parameter: `SV_GroupIndex` is an HLSL **parameter semantic**, not an identifier a
/// function body can name, so the generic form [`call_text`] renders appears only inside the
/// emitted snippet's comment — a caller that emits the call passes its parameter name, e.g.
/// `bx_group` for the compute entry point `uint bx_group : SV_GroupIndex`.
pub fn call_text_with(ww: &WholeWave, io: &WholeWaveIo, group_index: &str) -> String {
    format!(
        "{}({group_index}, v{}, v{});",
        function_name(ww, io),
        io.input_vgpr,
        io.result_vgpr
    )
}

fn scratch_name(section: usize) -> String {
    format!("bx_wave64_s{section}")
}

fn function_name(ww: &WholeWave, io: &WholeWaveIo) -> String {
    format!(
        "bx_wave64_s{}_{}_{}",
        io.section,
        kind_key(ww.kind),
        op_key(ww.op)
    )
}

fn kind_key(kind: Kind) -> &'static str {
    match kind {
        Kind::Reduction => "reduction",
        Kind::Prefix => "prefix",
    }
}

fn op_key(op: Op) -> &'static str {
    match op {
        Op::AddU => "add_u",
        Op::AddF => "add_f",
        Op::MinU => "min_u",
        Op::MaxU => "max_u",
        Op::MinI => "min_i",
        Op::MaxI => "max_i",
        Op::MinF => "min_f",
        Op::MaxF => "max_f",
        Op::Or => "or",
        Op::And => "and",
        Op::Xor => "xor",
        Op::AddF16Lo => "add_f16_lo",
    }
}

/// The `groupshared` element type for the operation: the type the wave intrinsic and the combine
/// work in. The registers themselves are always `uint`.
fn scratch_type(op: Op) -> &'static str {
    match op {
        Op::AddU | Op::MinU | Op::MaxU | Op::Or | Op::And | Op::Xor | Op::AddF16Lo => "uint",
        Op::MinI | Op::MaxI => "int",
        Op::AddF | Op::MinF | Op::MaxF => "float",
    }
}

fn emit_reduction(ww: &WholeWave, io: &WholeWaveIo) -> String {
    let section = io.section;
    let scratch = scratch_name(section);
    let function = function_name(ww, io);
    let input = format!("bx_in_v{}", io.input_vgpr);
    let output = format!("bx_out_v{}", io.result_vgpr);
    let ty = scratch_type(ww.op);

    // The partial value in the intrinsic's own type, and the fold of the two halves' partials.
    let (partial, combine) = match ww.op {
        Op::AddU => (
            format!("    uint bx_partial = WaveActiveSum({input});"),
            format!("bx_partial + {scratch}[bx_wave ^ 1]"),
        ),
        Op::AddF => (
            format!("    float bx_partial = WaveActiveSum(asfloat({input}));"),
            format!("asuint(bx_partial + {scratch}[bx_wave ^ 1])"),
        ),
        Op::MinU => (
            format!("    uint bx_partial = WaveActiveMin({input});"),
            format!("min(bx_partial, {scratch}[bx_wave ^ 1])"),
        ),
        Op::MaxU => (
            format!("    uint bx_partial = WaveActiveMax({input});"),
            format!("max(bx_partial, {scratch}[bx_wave ^ 1])"),
        ),
        Op::MinI => (
            format!("    int bx_partial = WaveActiveMin(asint({input}));"),
            format!("asuint(min(bx_partial, {scratch}[bx_wave ^ 1]))"),
        ),
        Op::MaxI => (
            format!("    int bx_partial = WaveActiveMax(asint({input}));"),
            format!("asuint(max(bx_partial, {scratch}[bx_wave ^ 1]))"),
        ),
        Op::MinF => (
            format!("    float bx_partial = WaveActiveMin(asfloat({input}));"),
            format!("asuint(min(bx_partial, {scratch}[bx_wave ^ 1]))"),
        ),
        Op::MaxF => (
            format!("    float bx_partial = WaveActiveMax(asfloat({input}));"),
            format!("asuint(max(bx_partial, {scratch}[bx_wave ^ 1]))"),
        ),
        Op::Or => (
            format!("    uint bx_partial = WaveActiveBitOr({input});"),
            format!("bx_partial | {scratch}[bx_wave ^ 1]"),
        ),
        Op::And => (
            format!("    uint bx_partial = WaveActiveBitAnd({input});"),
            format!("bx_partial & {scratch}[bx_wave ^ 1]"),
        ),
        Op::Xor => (
            format!("    uint bx_partial = WaveActiveBitXor({input});"),
            format!("bx_partial ^ {scratch}[bx_wave ^ 1]"),
        ),
        Op::AddF16Lo => unreachable!("try_emit_hlsl refuses AddF16Lo"),
    };

    let mut out = String::new();
    use std::fmt::Write;
    writeln!(
        out,
        "// bx_wave64 section {section}: Reduction({}) v{} -> v{}, 64 console lanes as two host \
         waves of 32.",
        ww.op.name(),
        io.input_vgpr,
        io.result_vgpr
    )
    .expect("write to String");
    writeln!(out, "// call from the section: {}", call_text(ww, io)).expect("write to String");
    writeln!(out, "groupshared {ty} {scratch}[{SCRATCH_SLOTS}];").expect("write to String");
    writeln!(out).expect("write to String");
    writeln!(
        out,
        "void {function}(uint bx_group_index, uint {input}, out uint {output}) {{"
    )
    .expect("write to String");
    writeln!(out, "    uint bx_wave = bx_group_index >> 5;").expect("write to String");
    writeln!(out, "{partial}").expect("write to String");
    writeln!(
        out,
        "    if (WaveGetLaneIndex() == 0) {{ {scratch}[bx_wave] = bx_partial; }}"
    )
    .expect("write to String");
    writeln!(out, "    GroupMemoryBarrierWithGroupSync();").expect("write to String");
    writeln!(out, "    {output} = {combine};").expect("write to String");
    writeln!(out, "}}").expect("write to String");
    out
}

fn emit_prefix(ww: &WholeWave, io: &WholeWaveIo) -> String {
    let section = io.section;
    let scratch = scratch_name(section);
    let function = function_name(ww, io);
    let input = format!("bx_in_v{}", io.input_vgpr);
    let output = format!("bx_out_v{}", io.result_vgpr);
    let ty = scratch_type(ww.op);

    // `WavePrefixSum` is exclusive, the console's prefix is inclusive, so add the lane's own value.
    // The total is computed unconditionally: a wave intrinsic inside the `lane == 0` branch would
    // see only that lane as active.
    let (compute, combine) = match ww.op {
        Op::AddU => (
            format!(
                "    uint bx_total = WaveActiveSum({input});\n    \
                 uint bx_prefix = WavePrefixSum({input}) + {input};"
            ),
            format!("bx_prefix + (((bx_wave & 1) != 0) ? {scratch}[bx_wave ^ 1] : 0u)"),
        ),
        Op::AddF => (
            format!(
                "    float bx_x = asfloat({input});\n    \
                 float bx_total = WaveActiveSum(bx_x);\n    \
                 float bx_prefix = WavePrefixSum(bx_x) + bx_x;"
            ),
            format!("asuint(bx_prefix + (((bx_wave & 1) != 0) ? {scratch}[bx_wave ^ 1] : 0.0f))"),
        ),
        _ => unreachable!("try_emit_hlsl refuses a prefix of this operation"),
    };

    let mut out = String::new();
    use std::fmt::Write;
    writeln!(
        out,
        "// bx_wave64 section {section}: Prefix({}) v{} -> v{}, 64 console lanes as two host waves \
         of 32.",
        ww.op.name(),
        io.input_vgpr,
        io.result_vgpr
    )
    .expect("write to String");
    writeln!(out, "// call from the section: {}", call_text(ww, io)).expect("write to String");
    writeln!(out, "groupshared {ty} {scratch}[{SCRATCH_SLOTS}];").expect("write to String");
    writeln!(out).expect("write to String");
    writeln!(
        out,
        "void {function}(uint bx_group_index, uint {input}, out uint {output}) {{"
    )
    .expect("write to String");
    writeln!(out, "    uint bx_wave = bx_group_index >> 5;").expect("write to String");
    writeln!(out, "{compute}").expect("write to String");
    writeln!(
        out,
        "    if (WaveGetLaneIndex() == 0) {{ {scratch}[bx_wave] = bx_total; }}"
    )
    .expect("write to String");
    writeln!(out, "    GroupMemoryBarrierWithGroupSync();").expect("write to String");
    writeln!(out, "    {output} = {combine};").expect("write to String");
    writeln!(out, "}}").expect("write to String");
    out
}
