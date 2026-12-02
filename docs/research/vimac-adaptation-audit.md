# What BetterXen can adopt from ViMac

Audited: `rad:z2eMdsThVmw85DvnRgcYn5fjEAfhR` ("ViMac", branch `vimac-res-fix` at `3d4e40c`),
2 Dec 2026, **GPL-3.0**. Read for engineering ideas and **measured host facts**; nothing was copied
into this repository by this audit.

ViMac is a fork of `0xjohnnydev/VIctory-macOS-halfwave50`, which is the tree the
[VIctory / Halfwave audit](victory-halfwave-adaptation-audit.md) already covers, and it shares the
`victory-formats` crate lineage with `0xjohnnydev/macbox-gdk` (the source of our vendored
[XMA](xma-adoption-audit.md) and [BCPack](bcpack-adoption-audit.md) decoders). It is therefore
mostly the **same stack we have already mined** — with one important difference: ViMac is tuned to
**run on an 18 GB Mac**, which is the memory-pressure regime our roadmap calls "Lockhart 16 GB
unified-memory tuning" and records as unmeasured.

| | ViMac | BetterXen |
| --- | --- | --- |
| Target | One title, Series S/X, on 18 GB Macs | Any title, conformance-first |
| GPU | **Native Metal backend** (`VICTORY_GPU=metal`), D3DMetal fallback | D3DMetal 3.0 only (ADR 0005) |
| Loader | Their own PE32+ loader + GDK runtime libs | Wine's loader + our shims |
| Evidence | fps on named Macs ("15–23 fps sustained on an M3 Pro 18 GB"), `gpu_errors=0`, residency/upload timings | conformance receipts, reviewed |

## What is worth taking

**1. Measured D3DMetal behaviour we did not have.** Their `docs/macos.md` records
host facts, each with the macOS/D3DMetal version and machine it was measured on. These are the
highest-value items because they apply to our D3DMetal path **whatever backend we choose**:

- **`QueryVideoMemoryInfo` returns about four fifths of the Mac's memory** (40,201 MB of 51,540 MB
  on a 48 GB M5 Pro, same for local and non-local), and `D3D12_FEATURE_ARCHITECTURE` reports the
  adapter as **not UMA**. A title that sizes caches from this figure is sizing against *host* RAM,
  not a console budget. **This is a real gap for us:** `d3d12_xs` does not proxy `IDXGIAdapter3`
  (the method lives on the adapter, not `ID3D12Device`; mingw's `d3d12.h` does not declare it), so
  a title reaching it goes through Wine/D3DMetal and sees host memory — while our own
  `bx_xmem_try_charge_external` enforces a separate **8 GiB Lockhart cap** (`vmem.cpp`'s
  `title_limit()`). The two budgets disagree, and the title cannot see ours. Closing that would
  mean proxying `IDXGIAdapter3`, which is a new proxy surface rather than a small fix; it is
  recorded here as a **fidelity gap with a measured cause**, not acted on.
- **Memory freed through D3DMetal stays in the process.** Released heaps and committed buffers do
  not lower `footprint -p` even 20 s later, `ID3D12Device::Evict` does not lower it either, and new
  resources reuse that memory first. So a process holds the most GPU memory it ever used. This
  matters directly to our xmem charge accounting and to the M5 soak's bounded-memory claim: "the
  working set is flat" is compatible with "the process keeps its peak", and we should say so where
  we report memory.
 - **Metal ends a long pixel draw at about 50 ms**, measured per pixel not per draw (a 512×256 draw
  of 700 ms ran whole, a 4096×256 draw of 2 s ran whole, and one of 1 s was ended; compute was
  never ended, even at 29 s). It logs
  `Caused GPU Hang Error (…kIOGPUCommandBufferCallbackErrorHang)`, writes no pixels, **and the
  fence still completes with `GetDeviceRemovedReason()` returning `S_OK`**.
- **After its second end, a queue ignores everything submitted to it**, presents included
  (`…SubmissionsIgnored`), the fence still completes, and a new queue on the same device works
  again. **This is a silent-failure mode our shims inherit:** `GetDeviceRemovedReason` in
  `proxy_generated.cpp` is a plain forward, and our fixtures (`test_m5_soak`, `test_d3d12_dxr`)
  gate on `device_removed_reason == S_OK` — which stays true while nothing is drawn. Their fix is a
  per-submission **completion mark** (a copy into read-back memory, because
  **`WriteBufferImmediate` writes nothing under D3DMetal**) followed by queue replacement. That is
  a real piece of engineering and the most valuable idea in this audit; it is scoped as a follow-up
  below rather than attempted here.
- **64-bit image atomics write zeros under D3DMetal 4.0 beta 3** even though
  `AtomicInt64OnTypedResourceSupported` and `AtomicInt64OnDescriptorHeapResourceSupported` report
  support. This corroborates the stance our `shader_gate.cpp` already takes (64-bit atomics are
  warn-only, never run) and confirms it is a *host* limit, not a gap in our detection.
- **`WriteBufferImmediate` writes nothing under D3DMetal** (above) — worth knowing before anyone
  builds progress tracking on it.
- **Indirect dispatches wider than 65,535 groups run whole on D3DMetal** (measured at 65,536,
  67,440, 131,072 and 2^20 groups), although D3D12's own limit is 65,535 and their Windows port
  clamps. Our `d3d12_xs` does not clamp `ExecuteIndirect`, so we already let the host run them; this
  records *why that is correct* rather than accidental.

**2. A technique for our unfinished 64-bit atomic lane.** Their D3DMetal atomic emulation takes a
32-bit lock word per lane in a bounded loop ("turns"), then adds **rounds**: every lane of a wave
first tries its lock once per round, all at once, and only lanes still unfinished take turns — so
lanes whose locks differ never wait for each other. Measured on an M5 Pro with D3DMetal 4.0 beta 3,
a wave's 64-bit `umax` on distinct texels took **29 µs in turns and 6 µs in rounds**, and in the
title the rounds took a world frame from 7.9 s to 2.5 s (M2 Max) and 5.29 s to 0.71 s (M4 Pro).
Our `dxil-atomic64` lock sequence is still `UnknownCode78/79/80` placeholders, so this is **design
input for work we have not done**, not a port. Two of their findings constrain it: lanes of one
wave spinning on each other's locks never finish, and `WaveIsFirstLane`/`WaveReadLaneFirst` inside a
divergent loop return other lanes' values.

**3. A memory-budget discipline we can state rather than adopt.** They keep host textures under a
`VICTORY_GPU_BUDGET_MB` figure, evict least-recently-used past 90 % of it, and note that on an
8 GB Mac the textures alone filled memory into swap long before 90 % of D3DMetal's (inflated)
budget. Our equivalent is the fixed Lockhart/Anaconda cap in xmem; the *policy* — a budget that is
a console figure rather than a host figure, with LRU eviction before the peak — is what to copy, and
we already hold the budget half.

**4. Small-Mac defaults, as a usability pattern.** On `< 32 GB` Macs their launcher defaults to
1280×720, render scale 0.5 and skips resolve/activate/shadow rays, and sizes the texture cache to
2304 MiB with a low-detail fallback so faces/LUTs never purge to black. BetterXen has no per-host
tuning because it has no launcher defaults layer; the *idea* (§3's "Budget 16 GB unified memory
pressure tuning") is one we have not built.

## What is deliberately not adopted, and why

- **The native Metal backend** (`VICTORY_GPU=metal`, a Wine unix-call Metal bridge with zero-copy
  `MTLTexture`s over wrapped unified memory). This is their central project and it works — 15–23 fps
  sustained on an 18 GB M3 Pro where the same build previously ran out of GPU memory. It is also the
  opposite of [ADR 0005](../../docs/adr/0005-crossover-hybrid-direction.md): owning Metal encoding
  means owning command encoding, residency, and a second shader path, and it only covers one title.
  Adopting it would not be an adoption; it would be a different project.
- **`MTLResidencySet` sharding, zero-copy `MTLTexture` wrapping, pooled `MetalPhysicalHeap`
  sections, batched blit sync, `MTLFX` upscaling, QOS pinning.** All Metal-API techniques; nothing
  reaches a D3DMetal path through D3D12.
- **Their shader lowering switches, root signatures and `libmetalirconverter` route.** They emit
  Metal IR for Metal; we emit DXIL for D3DMetal.
- **Their load-time code patching** (`VICTORY_OUTPUT` resolution patches at "build 1.0.2.1", `clwb`
  NOPs under Rosetta, `XMemVirtualAlloc` lazy wrap). Our `bx_runtime_veh` already **emulates**
  `clwb` through a VEH trap with telemetry rather than NOPing it, which keeps write-back semantics;
  theirs is faster and loses them. Title-specific byte patches are out of scope for a
  conformance-first project (AGENTS.md §6).
- **Their release artifacts and screenshots.** Not used, not mirrored.

## Licence and provenance

ViMac is **GPL-3.0**, the same licence as BetterXen, and it is the same code lineage as
`0xjohnnydev/macbox-gdk`, whose XMA and BCPack decoders this project already vendored with pinned
commits and attribution in [`THIRD_PARTY_NOTICES.md`](../../THIRD_PARTY_NOTICES.md). **No code was
copied by this audit.** The D3DMetal behaviours above are recorded as *their* measurements, on
*their* machines and macOS/D3DMetal versions; they are not BetterXen measurements, and each is
labelled with its conditions. Any code taken later must name the file, the commit and the licence,
and must arrive with a conformance test whose expected values are derived independently of the
code (AGENTS.md §5) — the same rule the XMA and BCPack vendors followed. Their in-tree measurements
are additionally covered by their own `docs/asset-policy.md` clean-room rules, which we do not rely
on but should not undermine: nothing from the title is present in their tree, and none was taken
here.

## Status in this tree

| Item | State |
| --- | --- |
| Measured D3DMetal facts (memory budget, freed memory retained, 50 ms draw end, queue ignoring submissions, `WriteBufferImmediate` no-op, wide indirect dispatches, 64-bit image atomics writing zeros) | **Recorded in this audit.** Not yet cross-checked on our host. |
| Host-vs-console memory budget gap (`QueryVideoMemoryInfo` sees host RAM, our cap is 8 GiB) | **Gap identified, not closed.** Needs an `IDXGIAdapter3` proxy; the measured cause is theirs. |
| Silent queue death reported as `S_OK` | **Gap identified, not closed.** The most valuable follow-up: per-submission completion marks + queue replacement, plus a fixture that fails when a submission did not reach its mark. |
| Atomic-lock rounds for the 64-bit lane | **Design input for `dxil-atomic64`**, which still emits `UnknownCode78/79/80` placeholders. |
| Native Metal backend and its Metal-API techniques | **Not applicable** (ADR 0005). |
| Per-host (`< 32 GB`) launcher defaults | **Not built**; the idea belongs to the roadmap's memory-pressure item. |
