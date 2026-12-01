# What BetterXen can adapt from VIctory / Halfwave

Audited: `0xjohnnydev/VIctory-macOS-halfwave50` (a fork of `halfwave50/VIctory-macOS-halfwave50`,
itself downstream of `Marvisak/VIctory` and `pragyaangaur/VIctory-macOS`), 1 Dec 2026, GPL-3.0.
Read for engineering ideas only; nothing was copied into this repository by this audit.

Their stack and ours overlap on the same problem — run a console-compiled Xbox title on Apple
Silicon through Wine + Rosetta 2 + D3DMetal — but at different scales and with different bets:

| | VIctory/Halfwave | BetterXen |
| --- | --- | --- |
| Target | One title (`GTA VI`, Series S/X) | Any title, conformance-first |
| GPU | Native Metal backend via a Wine unix-call bridge (`VICTORY_GPU=metal`), D3DMetal fallback | D3DMetal 3.0 only |
| Shaders | RDNA 2 → HLSL → Metal IR (`libmetalirconverter`) or DXIL | RDNA 2 → HLSL → DXIL (DXC) |
| Evidence | fps on 14+ Macs, per-fix switches | conformance receipts (`accept-m3/4/5.sh`), reviewed |

## Already matched or better in BetterXen

- **AMD-only instruction emulation.** They translate `CLZERO` clear loops and SSE4a `insertq` at
  load time. Our `bx_runtime_veh` already **emulates** six AMD-only kinds (`clzero`, `monitorx`,
  `mwaitx`, `rdpru`, `extrq`, `insertq`) correctly on trap, and `clwb` is decoded and skipped.
  Theirs is faster (no per-execution trap); ours is correct today. A load-time rewrite is a
  performance idea for us, not a correctness gap.
- **Texture detiling.** We have measured `SW_64KB_S`/`D` addressing with a conformance fixture;
  their row-band parallel detiling is a throughput idea on top of the same addressing rules.
- **Container classification and shader-format gating.** We have an evidence-backed classifier and
  a shader-format gate (ADR 0008); they recompile unconditionally.
- **Measured limits are stated.** Both projects refuse to claim what they have not measured.

## Worth adapting, highest value first

1. **Wave64 lowering instead of refusal** (`crates/victory-shader/src/emit/lockstep.rs`,
   `emit/wave.rs`, `emit/whole_wave_tests.rs`). This is the single biggest compatibility
   difference. A console `WaveSize(64)` program whose branch depends on wave-wide data cannot run
   as two 32-lane host waves, so **we refuse the pipeline** (`E_NOTIMPL`, PR #591) and they
   **lower it**: each opened skip that selects at most one console wave is run in group lockstep,
   wave-local branch decisions are reduced across the thread group through small shared-memory
   reductions, and intra-wave LDS accesses are ordered by group barriers at spine joins. Their
   tests are the model for ours.
   *Their code is tied to their IR (`ir::walk`, `structure`, `lower::exchange`); ours is an
   `Inst`-level HLSL emitter with a basic-block state machine. Port the **algorithm and tests**,
   re-implemented against our emitter, not the code.*
2. **Host slow-state diagnosis** (their README "If runs slow down partway"). Two measured causes of
   a 3–4× slowdown that is not code: macOS evicting wired GPU memory inside the driver's submit
   call (kernel log `FAILED To Free`; raising `vm.global_user_wire_limit` removed it in 7/7 runs
   where it had hit ~40%), and App Nap throttling a covered window
   (`NSAppSleepDisabled`). Both are cheap to detect and would explain "the same build is suddenly
   slow" reports for us too. Candidate: a `bx-cli doctor` check plus a `docs/` note.
3. **Serialized root signatures (`RTS0`)** (`emit/root.rs`, `victory-gpu/src/root.rs`). They build a
   per-stage root layout and serialize it into the DXIL container (`root signature 1.1`: header of
   6 words, 3-word parameters, 3-word payloads, 13-word static samplers). Our `gfx10-translate`
   has **no root model at all** — that is why `bx_shader_translate_pair_rooted` returns
   `UNSUPPORTED` and `bx-cli shader translate` has no `--root`. The layout a title actually uses
   still has to be measured from the title, but the serialization shape and the
   descriptor-flag set (`CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED`, `SAMPLER_HEAP_DIRECTLY_INDEXED`,
   `DATA_VOLATILE`) are public D3D12 semantics we can adopt.
4. **Linked shader disk caching** (`9c7c97a`). Our console-shader cache keys on one stage's HLSL
   source (`%016llx.ps.dxil`); they cache the linked mesh+pixel pair. A pipeline-level key would
   halve cache churn for pairs that always travel together — a small, self-contained change for
   `console_shaders.cpp`.
5. **Per-barrier descriptor census batching** (`VICTORY_CENSUS_FAST`, `bee1f89`, ~20% in their
   prison cell). They track which resource slots each shader reads and update that set once per
   barrier instead of per draw. Our `d3d12_xs` has no such census; this is M6 performance work.
6. **Row-band parallel detiling** (`c3d31e5`) for `xg_xs`: parallelise detiling across row bands
   with dirty-page partial uploads instead of whole-texture work.

## Not applicable

- The **native Metal backend** (`VICTORY_GPU=metal`, `f27c246`, `victory_metal.so`/`.dll`, ~1k-line
  bridge). It bypasses D3D12 and D3DMetal entirely and implies owning command encoding, residency
  sets, page tables and presentation — a different architecture from ADR 0005/0006, and the
  measured gain (2–5 fps → 27 fps) comes with a per-title Metal path rather than a compatibility
  layer. Recorded as a strategic option, not an adaptation.
- Their GTA-VI-specific switches (lighting estimates, mesh-row merging, depth-write suppression by
  shader hash, exposure pacing). These tune one title's rendering; our equivalents belong in a
  per-title profile, not in a conformance shim.

## Status in this tree (updated 1 Dec 2026)

| Item | State |
| --- | --- |
| 1. Wave64 lowering instead of refusal | **In progress.** [Design note](wave64-lowering-design.md). Slice 1 (#119) recognises whole-wave reductions and prefixes from decoded GFX10.3 by symbolic 64-lane simulation, refusing anything it cannot model **by instruction name**. Slice 2 (#124) emits the corresponding HLSL — `WaveActive*` over the half, a `groupshared` exchange, a group barrier, then the fold with the other half — for reductions of `AddU/AddF/MinU/MaxU/MinI/MaxI/MinF/MaxF/Or/And/Xor` and prefixes of `AddU/AddF`, refusing `v_add_f16` low halves, other prefixes, non-32-lane hosts and non-64-lane waves. **Slice 3 lands the wiring for compute:** `translate_compute_blobs` runs the recognition pass and replaces each recognised section with a call to its emitted helper (the section's own DPP/`v_readlane` instructions are skipped, and the entry point gains `SV_GroupIndex`); an unrecognised section is left to the ordinary rules, which refuse it by name. `translate_pair` still does not call either slice and the **shader gate still refuses wave64**, so no pipeline passes that did not before, and the emitted HLSL has not been compiled (no DXC here). |
| 2. Host slow-state diagnosis | **Done.** `bx-cli doctor` reports `vm.global_user_wire_limit` and `NSAppSleepDisabled` and prints both log predicates, read-only; [docs/testing/slow-runs.md](../testing/slow-runs.md) explains the two causes and states that this project has **not** reproduced the source's experiments. |
| 3. `RTS0` root-signature semantics | **Not started.** `gfx10-translate` has no root model, so `bx_shader_translate_pair_rooted` stays `UNSUPPORTED` and `bx-cli shader translate` has no `--root`. |
| 4. Linked (pipeline-level) shader cache | **Done** (#127). One `.pair.dxil` entry keyed on both stages' HLSL **plus the root layout**, read before any per-stage lookup, with per-stage entries still written, and counters that make a linked hit visible as two stage hits plus one linked hit. **Verified on the host:** `test_console_cache` reports 0 failures with checks that a changed stage *or* layout yields a new key, that a miss→store→hit round-trips both blobs byte-exact, and that a truncated entry is a miss. |
| 5. Per-barrier descriptor census | **Not applicable as specified** (investigated 1 Dec 2026). The idea assumes the shim owns per-draw descriptor translation. It does not: `shims/d3d12_xs` is a generated pass-through proxy — every descriptor call (`SetGraphicsRootDescriptorTable`, `Set*RootConstantBufferView`, `SetDescriptorHeaps`, `SetPipelineState`) and every `Draw*`/`Dispatch*` is `trace; null-host guard; forward`, with no root-signature model, no descriptor bookkeeping, no state cache, and no `Set*` elision anywhere in `d3d12_xs` or `xg_xs`. The per-draw root-argument → descriptor-set translation the source's patch removed is D3DMetal's, inside a black box this project cannot instrument. The only thing left in our layer is eliding a redundant `Set*`, which is a different and much smaller feature, and it needs a root model (item 3) plus a retained per-pipeline slot set — today the `USE CB`/`USE TEX`/`USE UAV` layout is consumed as a cache key and freed. Decision: **do not implement**; if it is ever revisited, start with a ~120-line counter that reports the redundant-`Set*` ratio on a real title and stop if that ratio is low. |
| 6. Row-band parallel detiling | **Measured and not adopted** (1 Dec 2026). `xg_xs`'s subresource copies are our own serial CPU work, so this was implemented — both `emit_rows` (linear subresources) and `copy_tiled_sw64kb_s` (SW_64KB_S) split their independent rows across bands, `BX_XG_COPY_THREADS` overriding the band count — and then measured on the real host with the new `test_xg_copy_throughput` fixture. **The measurement rejected it:** on the only reachable path, a 64 MiB linear round trip, one band ran a median **3.41 ms** (18,746 MiB/s, 18.3 GiB/s) against **3.68 ms** at eight bands (17,400 MiB/s, 17.0 GiB/s), i.e. parallel was **5.8–10.6 % slower** over four repeated runs (ratios 0.928, 0.942, 0.904, 0.894; archived at [docs/testing/receipts/xg-parallel-detile.md](../testing/receipts/xg-parallel-detile.md)) — the copy is memory-bandwidth-bound and each call created seven threads. Both copies were reverted to serial; the fixture now measures the **serial** baseline (byte-exactness, throughput, the tiling positive control, the one-tile limit below), and the pre-revert timings are archived in that receipt because the parallel code is not in this tree. **The fixture also measured a capability limit that blocks the tiled half regardless:** `copy_tiled_sw64kb_s` implements exactly **one 64 KiB tile**, so a 4096-texel-wide SW_64KB_S subresource is refused with `E_INVALIDARG` and the tiled band loop can never exceed one band — multi-tile SW_64KB_S copy support is a separate, larger piece of work. Caveat recorded in [ADR 0010](../adr/0010-gdk-texture-libraries.md): the target build stages **Microsoft's** `xg_xs.dll`, so any win here would speed the fallback/CI path and only reach a title when staging fails. |

## Licence and provenance

Both projects are GPL-3.0(-or-later), so code could be ported with attribution. BetterXen's rule
(AGENTS.md §5/§6) is stricter than the licence: the agent or contributor who writes a component
does not certify it, and console ABI contracts are inferred from authorized builds and checked by
synthetic conformance tests. So the default here is to **adopt ideas and re-implement with our own
tests and measured evidence**, citing their commit as the source of the idea, which is what items
1–6 above propose. Any direct port must name the file and commit in the PR and in
`THIRD_PARTY_NOTICES.md`.
