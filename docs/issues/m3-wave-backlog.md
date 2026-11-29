# M3 Parallel Contributor Backlog (M2 → M3)

Milestone **M3 — Full Shaders, Streaming & Texture Correctness**. Every lane below has a
**disjoint file scope** and can be claimed at the same time. Each uses
`.github/ISSUE_TEMPLATE/track-handoff.yml` and follows `AGENTS.md` §7 (claim in plain text,
branch `track-<a..f>/<issue>-<slug>`, DCO sign-off).

The shader direction is decided: **ADR 0008 selects Branch D1** — pass DXIL through and spend
M3 on the two *measured* D3DMetal gaps, within
[the measured GPU limits](../research/d3dmetal-gpu-limits.md#measured-constraints). Branch D2
(ACCC/FSPX → DXIL) stays deferred until a lawfully available description of the console
container exists (`CLAIM-XBOX-ISA-ABI`).

## What "done" means for M3

The roadmap exit gate is: *synthetic textured/swizzled, compute, multi-queue, and compressed
DirectStorage conformance suites pass*. A suite that only **logs** a constraint does not pass
it — the lowered or refused behaviour has to be observable from the caller.

Two rules apply to every lane here:

1. **A logged gap is not a handled gap.** If D3DMetal creates a pipeline it will not run, the
   caller must find out at creation, not from a missing draw.
2. **Re-derive expectations from public sources, never from the code under test**
   (`AGENTS.md` §5). Most of these lanes are numeric or bit-level, where it is easy to make the
   test agree with a wrong implementation.

---

## Track D — Shader pipeline (Branch D1)

### `[M3-D1]` dxbc-accc: read the DXIL bitcode to detect 64-bit atomics SFI0 cannot express
- **Scope:** `shader-transpiler/crates/dxbc-accc/**`, `CHANGELOG.md`
- **Why:** 64-bit atomics on **raw buffers** set only `INT64_OPS` (`0x8000`), the same bit as
  any other 64-bit integer use, so the gate cannot flag them (`shader_gate.cpp:28-29`). ADR
  0008 names reading the bitcode as the fix.
- **Contract:** a bounded LLVM-bitstream reader that answers "does this module contain a
  64-bit integer atomic", returning `Present` / `Absent` / `Unknown`. An unsupported
  construct must report `Unknown`, never fail an ordinary module. No new export; `abi/` frozen
  at 3 bridge exports.
- **Test:** real clang-emitted fixtures (`atomicrmw i64`, `atomicrmw i32`, no atomics) plus a
  truncated stream. The fixtures must be committed so the test does not need clang at build
  time.
- **Risk:** this is the largest lane. A partially correct bitstream reader that silently
  mis-decodes is worse than one that says `Unknown`; make the `Unknown` path honest and
  well-tested.

### `[M3-D2]` WaveSize(64) → 32-lane lowering
- **Scope:** new `shader-transpiler/crates/dxil-wave32/**`, `CHANGELOG.md`
- **Why:** `[WaveSize(64)]` pipelines are created and never run. Until they are lowered, the
  gate should **refuse** them (see `[M3-D3]`), which is honest but incomplete.
- **Contract:** lower a documented subset of kernels, and *name the subset*. Reductions, lane
  indices, 64-bit lane masks, cross-half permutes and group barriers all change meaning, so a
  transform that is wrong for some kernels and right for others must say which it handles.
- **Test:** transformed DXIL must show `PSV0` lanes 32/32 and preserve semantics for the
  documented subset. Runtime proof needs a CrossOver + D3DMetal host; say so if it was not run.
- **Depends on:** `[M3-D1]` for the bitcode API.

### `[M3-D3]` SM 6.6 64-bit atomics lowering (32-bit split or bounded lock)
- **Scope:** new `shader-transpiler/crates/dxil-atomic64/**`, `CHANGELOG.md`
- **Why:** typed and raw-buffer 64-bit atomic kernels are created and never run
  (`d3dmetal-gpu-limits.md:43-93`).
- **Contract:** prefer a real 32-bit split where it is exact; otherwise bounded lock
  emulation with a documented retry cap, acquire/release `DeviceMemoryBarrier`, and the
  critical section inside the retry loop. State the cap.
- **Test:** detect the atomic from bitcode (`[M3-D1]`), rewrite it, and assert the rewrite's
  structure. Runtime proof needs CrossOver; the `lock64.cap1024` fixture is the reference.
- **Depends on:** `[M3-D1]`.

## Track C — Graphics

### `[M3-C1]` xg_xs: `SW_64KB_S` tiled layout from public AddrLib + D3D12 standard swizzle
- **Scope:** `shims/xg_xs/**`, `tests/conformance/test_xg_xs/**`,
  `docs/research/rdna2.md`, `CHANGELOG.md`
- **Why:** when this lane was written every tiled mode returned `E_NOTIMPL`. `S` is the one mode whose bit pattern two
  independent public sources agree on (AMD AddrLib `GFX10_SW_64K_S_RBPLUS_PATINFO`, MIT; and
  Microsoft's `D3D12_TEXTURE_LAYOUT_64KB_STANDARD_SWIZZLE` 32-bpp masks).
- **Contract:** single-mip `TEXTURE2D`, `array_size == 1`, `sample_count == 1`, `z == 0`,
  32 bpp. **Landed:** `S` at 4/8/16-byte blocks and `D` at 32 bpp. `R`, 1D/3D, MSAA and multi-mip stay `E_NOTIMPL`. `XGSuggestSwizzleMode` keeps
  returning LINEAR.
- **Test:** byte offsets re-derived from the Microsoft masks with an independent `pdep`, not
  from the shim. Add a copy round trip.

### `[M3-C2]` A wave wider than 32 lanes is refused at PSO creation
- **Scope:** `shims/d3d12_xs/shader_gate.{h,cpp}`, `tests/conformance/test_shader_gate/**`,
  `CHANGELOG.md`
- **Why:** when this lane was written the gate detected the gap, logged `shader_d3dmetal_gap`, and returned `S_OK`, so the caller saw success for a pipeline that produces nothing. **Landed:** a wave wider than 32 lanes is now refused with `E_NOTIMPL`.
- **Contract:** `E_NOTIMPL` with `*ppv == nullptr` and a `reject_wave_wide` decision record.
  Keep 64-bit atomics warn-only until `[M3-D1]` lands, so the two gaps stay separable. `[M3-D1]` has landed, and the gate still **logs and passes** a 64-bit-atomic stage (`known_d3dmetal_gap` → `shader_d3dmetal_gap` → `S_OK`) while a wave wider than 32 lanes is refused with `E_NOTIMPL`. That asymmetry is deliberate for now: the shim cannot rewrite the bitcode at PSO-creation time, so refusing would need the caller to lower the shader first. Turning it into a refusal is a separate lane.
- **Test:** the fixture must assert the failure, not only read the log.

### `[M3-C3]` Stream PSOs through the gate
- **Scope:** `shims/d3d12_xs/proxy.{h,cpp}`, `tests/conformance/test_shader_gate/**`
- **Why:** `ID3D12Device2::CreatePipelineState` descriptors were forwarded unparsed
  (`pso_stream ... shaders_not_parsed=1`), bypassing classification, ACCC refusal and gap
  detection entirely.
- **Contract:** walk the public subobject stream, admit each shader stage, reject
  unknown/duplicate/overrunning subobjects with `E_INVALIDARG`.
- **Warning:** the record layout is **not** "payload at offset 8". `alignas(void*)` aligns the
  record, not the payload, so `BLEND`, `SAMPLE_MASK`, `RASTERIZER`, `RT_FORMAT_ARRAY` and
  others sit at **offset 4**. Derive both the offset and the record size from the compiler and
  pin them with `static_assert`; a hand-written table desyncs on a real graphics stream.

## Track A — Telemetry

### `[M3-A1]` `bx-cli trace`: group gaps by pipeline and stage
- **Scope:** `launcher/crates/bx-telemetry/src/lib.rs`, `launcher/crates/bx-cli/src/main.rs`
  (shader-gate formatting only), `CHANGELOG.md`
- **Why:** the trace summary counts gaps but discards *which* pipeline they affect, so it
  cannot drive the M3 lowering work it exists to prioritise.
- **Contract:** group by `(pso, stage)` in first-seen order, keeping each distinct
  `(wave_lanes_min, atomic64_flags)`. Additive; every existing summary line unchanged.
- **Test:** same pso with two stages must produce two groups — otherwise a pso-only key
  passes the test.

## Track F — Conformance

### `[M3-F1]` Conformance coverage for the lowerings and for raw-buffer atomics
- **Scope:** `tests/conformance/test_shader_gate/**`, `tests/conformance/test_dxil_normalize/**`,
  `docs/`, `CHANGELOG.md`
- **Why:** today `test_shader_gate` only requires the gate to **log** the #453 constraints; it
  does not require a lowered shader to run, and nothing covers raw-buffer 64-bit atomic
  detection.
- **Contract:** a suite that a lowering which does nothing cannot pass. Keep the honest
  "not executed under CrossOver" reporting.

## Sequencing

`[M3-D1]` (bitcode) unblocks `[M3-D2]`/`[M3-D3]`. `[M3-C1]` … `[M3-C3]` are independent.
`[M3-A1]` is host-only and can start immediately. `[M3-F1]` validates everything else and is
the natural last lane. Cross-track contract changes go through a small `[ABI]` PR to `abi/`
first, per `AGENTS.md` §2.
