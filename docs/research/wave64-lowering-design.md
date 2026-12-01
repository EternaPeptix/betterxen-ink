# Lowering `[WaveSize(64)]` to 32 lanes: design note

Status: **design only, nothing implemented beyond subset S0.** Written 1 Dec 2026 to scope
task-33, the highest-value compatibility item in the
[VIctory/Halfwave audit](victory-halfwave-adaptation-audit.md).

## Why this matters

D3DMetal creates `[WaveSize(64)]` pipelines and never runs them, so
`shims/d3d12_xs/shader_gate.cpp` refuses them with `E_NOTIMPL` (`wave_wider_than_32`, PR #591). A
title that ships console wave64 kernels therefore loses those pipelines **entirely** — not slowly,
not wrongly: they never execute. Console code is wave64 by default, so this is the largest single
class of console shader we cannot run.

## What BetterXen does today

`shader-transpiler/crates/dxil-wave32` implements **subset S0 only**: a kernel that uses *no* wave
operation is lowered by rewriting `PSV0`'s `WaveLanesMin`/`WaveLanesMax` from 64/64 to 32/32; the
bitcode is byte-identical. Any wave intrinsic (`dx.op.wave*`, `WaveReadLaneAt`, `WaveActiveSum`, a
64-bit lane mask, a cross-half permute, a group barrier whose reach changes) is **refused by name**
with the list of operations found, and the gate keeps returning `E_NOTIMPL`.

That refusal is honest and it is a dead end for titles: S0 covers shaders that do not care about
wave width, which are exactly the shaders that would have worked anyway.

## What a real lowering has to do

Three distinct problems, in increasing difficulty:

### 1. A whole-wave section that computes a reduction or prefix

The compiler expands an HLSL wave reduction (or prefix sum) into a section that runs in **every**
lane of the console's wave, including the inactive ones: `s_or_saveexec -1` … DPP / `v_permlanex16`
/ `v_readlane` steps … restore the saved mask. On 32 lanes the same code computes a 32-lane result,
and the two halves never see each other.

**Approach (the one adopted by the reference project):** simulate the section symbolically over the
console's 64 lanes and recognise what it *turned out to be* — an associative reduction or prefix of
one operation (`AddU`, `AddF`, `MinU`, `MaxU`, `MinI`, `MaxI`, `MinF`, `MaxF`, `Or`, `And`, `Xor`,
and `v_add_f16` on the low halves) — then emit the corresponding **DXIL wave intrinsic** and combine
the two 32-lane halves through `groupshared` memory with `GroupMemoryBarrierWithGroupSync()`.

Simulation, not instruction matching, is what makes this tractable: the compiler emits many
different sequences for the same reduction, and a pattern matcher either misses most of them or
matches something that is not a reduction. A step the simulation does not model leaves the values
it writes **unknown**, which must then be refused rather than guessed.

### 2. A single-wave region whose loop branches on wave-wide data

Some compute shaders partition a thread group by wave (`[128,1,1]` with `if (tid < 64) { while(…) }`
then `if (tid >= 64) { while(…) }`) and do 64-lane ballots, `v_readlane(…, 63)` or intra-wave LDS
inside the loop. Each console wave64 runs as two 32-lane host waves, so the loop exit — which
depends on wave-local data — is decided by half the console wave.

**Approach:** for a region that selects at most **one** console wave and is reached once by every
thread of the group, run its spine in **lockstep by all threads**; reduce each wave-local branch
decision across the whole thread group through a small shared-memory reduction so every thread
branches together and loop counters advance together; insert group barriers at spine joins that
carry intra-wave LDS. This is the reference project's `emit/lockstep.rs`.

Its preconditions are the safety property: *at most one console wave selected*, *reached once per
thread group*, *lanes outside the region's EXEC perform no memory/LDS/live-VGPR writes*. Each is
checkable statically from the decoded program, and each failing check must fall back to the refusal
we have today.

### 3. Everything else

Lane indices, 64-bit lane masks used as data, cross-lane permutes with a runtime lane, `s_barrier`
inside divergent flow, and any wave operation whose result feeds a loop condition in a way neither
section above covers. **Refuse, by name.** A lowering that is right for some kernels and wrong for
others, with no way to tell which, is worse than a refusal.

## Where the code goes

- Recognition + HLSL/DXIL emission for problem 1: a new module beside
  `shader-transpiler/crates/gfx10-translate/src/translate.rs` operating on decoded `Inst` (our
  decoder already produces the 127-vector-verified instruction stream, so no new decode work).
- Lockstep for problem 2: the same module, driven by the translator's basic-block state machine,
  emitting `groupshared` reductions and `GroupMemoryBarrierWithGroupSync()` at joins.
- The gate keeps `wave_wider_than_32` as the **fallback**, and only a program the lowering reports
  as handled may pass. `shims/d3d12_xs/shader_gate.cpp` needs a way to say "lowered, admissible"
  versus "refused", and the telemetry must show which (a new decision string, not a silent change
  to `pass_dxil`).

## How it would be evidenced

1. **Decode/recognition tests** in the crate: synthetic console instruction sequences for each
   supported operation, asserting the recognised operation and its identity, plus sequences that
   must be **refused** (an unsupported step, two waves selected, a write outside EXEC).
2. **End-to-end conformance** with a synthetic `ACCC`/`FSPX` wave64 compute kernel whose expected
   result is computable on the CPU: a 64-lane sum must equal the sum over both halves; a prefix sum
   must match a CPU model element by element; the `lock64`-style loop must produce the same buffer
   as a scalar model. Run it through `accept-*` on a CrossOver host, so the receipt shows a pipeline
   that used to be `E_NOTIMPL` now passing.
3. **Regression**: the existing `test_shader_gate` `reject_wave_wide` case and `test_wave_lanes`'
   carried-64 assertions must keep meaning what they say. If a lowered program may now pass, add a
   fixture for that path rather than weakening the refusal assertion.

## Honest risks

- **D3DMetal does not run wave64 at all.** A lowered kernel runs as wave32, so every wave semantic
  must be re-derived for 32 lanes rather than assumed — that is the whole content of problems 1
  and 2, and it is where a subtle bug would produce wrong pixels rather than a refusal.
- **Simulation cost and coverage.** Every unmodelled instruction narrows what can be lowered. The
  value is in the measured coverage number (how many of a title's wave64 kernels translate), not in
  the elegance of the algorithm.
- **No title access here.** BetterXen tests with synthetic workloads, so coverage must be reported
  against synthetic kernels until an authorized target build is measured.
