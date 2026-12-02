<div align="center">

# BetterXen

**Modular Xbox Series (`Scarlett`) compatibility layer for Apple Silicon macOS — built on CrossOver, Rosetta 2, and D3DMetal 3.0.**

[![Hybrid build and shim checks](https://github.com/MacosPorters/betterxen/actions/workflows/hybrid-ci.yml/badge.svg?branch=main)](https://github.com/MacosPorters/betterxen/actions/workflows/hybrid-ci.yml)
[![Repository hygiene](https://github.com/MacosPorters/betterxen/actions/workflows/hygiene.yml/badge.svg?branch=main)](https://github.com/MacosPorters/betterxen/actions/workflows/hygiene.yml)
![Platform: Apple Silicon](https://img.shields.io/badge/platform-Apple%20Silicon%20(ARM64)-1f6feb?logo=apple&logoColor=white)
![Graphics: D3DMetal 3.0](https://img.shields.io/badge/graphics-D3DMetal%203.0%20%2F%20Metal-8957e5)
![Stack: Rust + C++20 PE32+](https://img.shields.io/badge/stack-Rust%20%2B%20C%2B%2B20%20PE32%2B-dea584)
![Status: experimental](https://img.shields.io/badge/status-experimental%20(M6)-0969da)
![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-2ea043)

</div>

> [!IMPORTANT]
> **Experimental status.** BetterXen is an active, open-source compatibility engineering project. **Milestones M0–M1 and M3–M5 are verified complete** on synthetic PE32+ workloads under CrossOver 26.3 + Rosetta 2 + D3DMetal, each with a recorded, independently reviewed receipt from `scripts/hybrid/accept-m*.sh` on a real Apple Silicon host. **M2** (`First Frame & Shader Gate`) is **in development** (ADR 0008 is still Proposed). **M6** (`Cache, 16 GB Tuning & Polish`) is **verified complete on the exit gate its roadmap row defines** — the frame-pacing and `memory_pressure -Q` receipts are archived under [`docs/testing/receipts/`](docs/testing/receipts/) — with the remaining work, including that the 16 GB Lockhart budget itself is still unmeasured, named in [the roadmap](docs/roadmap.md). **Commercial Xbox game execution is not yet supported**, and no live GPU frame has been measured. CrossOver, Rosetta 2, and D3DMetal are externally installed dependencies and are never bundled or redistributed.

BetterXen builds the missing Xbox Game OS layer around **CrossOver 26.3+**, **Rosetta 2**, and **D3DMetal 3.0** on Apple Silicon:
- **Native ARM64 macOS tooling** (`launcher/`, Rust) for host diagnostics, PE32+ static probing, CrossOver bottle orchestration, and structured trace aggregation.
- **Cross-compiled x86-64 Windows PE32+ shim DLLs** (`shims/`, C++20 via `mingw-w64`) implementing Xbox runtime APIs (`xmem`, `XCRDAPI`, `d3d12_xs`, `xg_xs`, `xgameruntime`, `GameInput`, `AcpHal`/`xapu`/`chad`, Win32/PSM forwarders, and a `clwb` Vectored Exception Handler).
- **Shader pipeline** (`shader-transpiler/`, Rust) for classifying `DXBC` containers (`DXIL` vs. `ACCC`/`FSPX` RDNA 2 machine code) and handling console shader translation where required.

> [!CAUTION]
> **Clean-room and anti-piracy policy.** BetterXen strictly opposes piracy and does not distribute copyrighted game files, firmware, decryption keys, or DRM circumvention tooling. Zero proprietary binaries, assets, or leaked materials are permitted in this repository or its Git history. All in-repo tests use independently authored synthetic PE32+ workloads.

---

## Progress Tracker

> *Tracks engineering milestones and synthetic conformance progress only — not commercial game compatibility percentages.*

```mermaid
flowchart LR
    M0["M0: Foundation & Shims\n(Verified Complete)"]:::done
    M1["M1: Boot to D3D12\n(Verified Complete — 16/16)"]:::done
    M2["M2: First Frame &\nShader Gate\n(In Development)"]:::active
    M3["M3: Shaders &\nTexture Tiling\n(Verified Complete — 10/10)"]:::done
    M4["M4: 3D, DXR/BVH\n& Input\n(Verified Complete — 5/5)"]:::done
    M5["M5: Audio, Saves\n& Stability\n(Verified Complete — 5/5)"]:::done
    M6["M6: Cache & 16 GB\nOptimization\n(Verified Complete — gate met)"]:::done

    M0 --> M1 --> M2 --> M3 --> M4 --> M5 --> M6

    classDef done fill:#dafbe1,stroke:#1a7f37,color:#0f5323,stroke-width:2px
    classDef active fill:#ddf4ff,stroke:#0969da,color:#0a3069,stroke-width:2px
    classDef planned fill:#f6f8fa,stroke:#8c959f,color:#57606a
```

Legend: 🟢 **Done / Merged** · 🔵 **Active Milestone** · ⚪ **Planned**

### Active Milestone — [M2: First Rendered Frame & Shader Format Gate](https://github.com/MacosPorters/betterxen/milestone/18)

| Track | Focus | Visual Status | Live Issues |
| --- | --- | --- | --- |
| **Track A** | `system32` shim staging (`#457` / PR `#458` merged), AMD-only VEH emulation (`#451`), Track A/F runner integration (`#407`) | `🟩🟨🟨` *(#458 merged; #451, #407 active)* | [View Track A](https://github.com/MacosPorters/betterxen/issues?q=is%3Aopen+label%3A%22track%3A+A%22) |
| **Track B** | `XCRDAPI.dll` DirectStorage GPU-buffer & batch transfers (`#467`) | `⬜` *(1 ready)* | [View Track B](https://github.com/MacosPorters/betterxen/issues?q=is%3Aopen+label%3A%22track%3A+B%22) |
| **Track C** | `d3d12_xs` `D3D12ConfigureVirtualMemoryX` + placed resources (`#464`), `PresentX` swapchain bridge (`#465`), D3D workload fixes (`#450`) | `⬜⬜⬜` *(3 ready)* | [View Track C](https://github.com/MacosPorters/betterxen/issues?q=is%3Aopen+label%3A%22track%3A+C%22) |
| **Track D** | `dxbc-accc` Windows guest bridge (`#445`), M2 Shader Format Gate ADR & PSO hook (`#466`) | `⬜⬜` *(2 ready)* | [View Track D](https://github.com/MacosPorters/betterxen/issues?q=is%3Aopen+label%3A%22track%3A+D%22) |
| **Track E** | Public GDK COM `QueryApiImpl` dispatch (`#456` / PR `#462` merged), offline `XGameSave` + `XPackage` COM dispatch (`#468`) | `🟩⬜` *(#462 merged, 1 ready)* | [View Track E](https://github.com/MacosPorters/betterxen/issues?q=is%3Aopen+label%3A%22track%3A+E%22) |
| **Track F** | D3DMetal GPU limits fixture (`#453` / PR #455), M2 first-frame + shader-gate exit fixture (`#469`) | `🟨⬜` *(PR #455 approved, 1 ready)* | [View Track F](https://github.com/MacosPorters/betterxen/issues?q=is%3Aopen+label%3A%22track%3A+F%22) |

`🟩` Merged & verified · `🟨` PR open / in review · `⬜` Open & ready to claim

### Milestone Roadmap (M0 → M6)

| Milestone | Scope | Status |
| --- | --- | --- |
| **M0 — Repo, ABI & Cross-Build** | 6-track layout, frozen `abi/`, ARM64 `bx-cli`, 16 mingw-w64 C++ PE32+ shims plus the Rust `bx_shader_bridge.dll` (17 verified DLLs), live CrossOver + Rosetta 2 smoke tests (`test_veh_clwb`, `test_shim_exports`) | 🟢 **Verified complete (`#406`)** |
| **M1 — Boot to `D3D12XboxCreateDevice`** | Full startup shim coverage (`xmem` physical/scatter pages, `XCRDAPI` async file reads, `d3d12_xs` auto-logging COM proxy, offline `xgameruntime` + dynamic loader exports, audio queue stubs, supervised `bx-cli run`, ADR 0007, `test_integration_boot` 19 pass / 2 pending / 0 fail) | 🟢 **Verified complete ([Milestone #17](https://github.com/MacosPorters/betterxen/milestone/17))** |
| **M2 — First Frame & Shader Gate** | Reversible `system32` staging, public GDK COM `QueryApiImpl` dispatch, `PresentX` → `IDXGISwapChain3::Present` via D3DMetal 3.0, `dxbc-accc` Windows bridge, D3DMetal GPU limits, and Shader Format Gate ADR | 🔵 **In development (Milestone #18)** — ADR 0008 is still **Proposed** for D1; upstream measured the target build as console-compiled only (D2) and selected D2, which is recorded as a dated note in the ADR and has not been independently reproduced here. The D2 foundation exists in-tree as `gfx10-translate`. |
| **M3 — Shaders, Streaming & Textures** | DirectStorage decompression, RDNA 2 `xg_xs` texture deswizzling, full shader pipeline. **Branch D2** (`gfx10-translate`, RDNA 2 ISA → HLSL) now translates **control flow** (loops and conditionals, including irreducible flow) as a numbered basic-block state machine; `vcc`/`exec` per-lane branch conditions still refuse by name. The 64-bit-atomic lane's writer prerequisites have all landed (`declare_function`, `insert_call`, `append_function_type`, `inst_num_at` correctness). **The gate is met:** `scripts/hybrid/accept-m3.sh betterxen d3dmetal` runs all M3 PE32+ fixtures on the real CrossOver 26.3.0 + D3DMetal host and reports **10 ok, exit 0** (`test_xg_xs`, `test_shader_gate`, `test_xcrdapi`, `test_xcrdapi_xbox`, `test_xcrdapi_abi`, `d3d12-multiqueue` plus its `--omit-compute-wait` control, `test_console_cache`, `test_wave_lanes`, and the native `test_dxil_normalize`); independently reproduced in review (SOUND WITH CAVEATS). No live GPU frame was measured. | 🟢 **Verified complete** |
| **M4 — 3D Rendering, DXR/BVH & Input** | **Shipped:** a keyboard-backed `GameInput` pad with scripted presses and `int3` assert stepping; a synthetic DXR fixture (`ID3D12Device5` query, minimal `CreateStateObject`, BLAS prebuild/build, `DispatchRays`); a synthetic upscaled scene (`vs_5_0`/`ps_5_0` low-res render → bilinear 64×64 upscale, **byte-exact** readback). **Gate met:** `scripts/hybrid/accept-m4.sh betterxen d3dmetal` reports **5 ok, exit 0** on the real CrossOver 26.3.0 + D3DMetal host (independently reviewed, SOUND WITH CAVEATS). **Limits:** the DXR evidence is D3DMetal API-surface acceptance — **no ray-hit/raygen correctness** (`ray.hit.nonzero` is a documented SKIP: no SM 6.5 DXIL raygen shader) and both D3D12 fixtures link `d3d12.dll` directly, so they evidence D3DMetal, **not** BetterXen's `d3d12_xs` proxy; the "upscaled scene" is a full-screen gradient with a bilinear sample pass, **not** FidelityFX/MetalFX compute; console FSPX compute translation and the Xbox vtable facade are not implemented. | 🟢 **Verified complete** |
| **M5 — Audio, Saves & Stability** | Software audio/DSP decoding (`AcpHal`/`xapu`/`chad`), `PersistentLocalStorage`, multi-hour soak stability. **All three gate items met** (`scripts/hybrid/accept-m5.sh` → **5 ok, exit 0**): **save round-trip** (`test_xgameruntime_saves`: round trip, SCID isolation, damaged files, failed replace, 64 threaded + 160 cross-process submits) and **audio playback** (a new `XAudio2_9.dll` software mixer with a `BX_AUDIO_CAPTURE` sink; `test_audio_playback` measures **max_delta 1.5e-05** vs an independent 440 Hz sine and a heap-growth gate — whose "negative control" was a **one-off source edit that disabled the queue free**, not a runnable flag — **18 DLLs / 118 exports** now). **Multi-hour soak** met by a 2-hour run (archived receipt below); the 30 s harness receipt stays quick. **Nothing is audible** (no CoreAudio/Metal sink), `xapu`/`chad` remain command-ring stubs, and the save quota queries are stubs. | 🟢 **Verified complete** — the 2-hour receipt is archived at [`docs/testing/receipts/soak-7200.md`](docs/testing/receipts/soak-7200.md) (26.77 M iterations, **0.57 MiB** growth against a 64 MiB bound, reproduced within 0.07 MiB) |
| **M6 — Cache, 16 GB Tuning & Polish** | Persistent PSO/shader disk cache, Lockhart 16 GB unified memory optimization, Metal System Trace tuning | 🟢 **Verified complete — the exit gate is met**: both receipts (frame-pacing and the 2-hour memory-pressure soak) are archived under [`docs/testing/receipts/`](docs/testing/receipts/). Scoped items: host slow-state diagnosis, the linked pipeline-level shader cache, the `RTS0` root-signature model (translator + wired C ABI + per-parameter tables + `bx-cli shader translate --root`) and the measured detiling study all landed; the per-barrier descriptor census was investigated and dropped because `d3d12_xs` binds no descriptors. **Limits:** wave64 lowering stops at the shader gate (measurement-blocked on the console compute container's unmeasured `numthreads` field); the memory-pressure receipt is a **64 GiB host** measurement, so the **16 GB Lockhart budget is still unmeasured**; the memory-based root form is unreachable from the C ABI; Metal System Trace tuning needs a live title; and no live GPU frame has been measured. See [the roadmap row](docs/roadmap.md) for the full account. |

See [docs/architecture/parallel-tracks.md](docs/architecture/parallel-tracks.md) and [docs/roadmap.md](docs/roadmap.md) for full details.

---

## Architecture

Rosetta 2 executes x86-64 CPU code (including AVX/AVX2/FMA/F16C/BMI1/BMI2/128-bit VAES when launched with `ROSETTA_ADVERTISE_AVX=1`), CrossOver/Wine provides Win32/NT/CRT/XAudio2/WinHTTP, and D3DMetal 3.0 translates Direct3D 12 + DXR onto Metal. BetterXen supplies the modular Xbox Game OS shims, `clwb` exception handling, shader bridge, and ARM64 orchestration around that stack.

```mermaid
flowchart TD
    Guest["Scarlett x86-64 PE32+ Executable"]

    subgraph Shims["BetterXen x86-64 Wine Shims (Cross-Compiled on macOS)"]
        VEH["bx_runtime_veh.dll (clwb VEH trap, JSONL trace, Lockhart cap)"]
        XMem["xmem.dll (Physical/Virtual/Scatter Allocator)"]
        DS["XCRDAPI.dll (DirectStorage Async I/O)"]
        D3DX["d3d12_xs.dll + xg_xs.dll (Xbox D3D12 COM Proxy & RDNA2 Tiling)"]
        XGR["xgameruntime.dll + GameInput.dll + Audio/DSP"]
        Bridge["PSM AppNotify & ntuser Win32 Forwarders"]
    end

    subgraph Shaders["Shader & DXR Bridge"]
        DXIL["DXIL Fast Path (SM 6.5/6.6)"]
        ACCC["ACCC / FSPX RDNA2 Transpiler"]
    end

    subgraph External["External Foundation (User-Installed)"]
        Wine["CrossOver 26.3 / Wine (Win32, CRT, XAudio2, WinHTTP)"]
        Rosetta["Rosetta 2 (ROSETTA_ADVERTISE_AVX=1)"]
        D3DM["D3DMetal 3.0 (D3D12 + DXR on Apple Silicon Metal)"]
    end

    CLI["bx-cli (Native ARM64 macOS Launcher, Probe & Telemetry)"]

    Guest --> Shims
    D3DX --> DXIL --> D3DM
    D3DX --> ACCC --> D3DM
    XMem --> Wine
    DS --> Wine
    XGR --> Wine
    Bridge --> Wine
    VEH --> Rosetta
    Wine --> Rosetta
    CLI -.->|"Launches, sets overrides, summarizes traces"| External
```

---

## Repository Layout

The repository is organized into disjoint track directories around a single frozen `abi/` contract so **5–8+ contributors (and coding agents)** can work concurrently with minimal merge conflicts.

| Directory | Track | Stack | Contents |
| --- | --- | --- | --- |
| [`abi/`](abi/README.md) | Shared (frozen) | C headers + `.def` | Versioned cross-DLL headers (`bx_config.h`, `bx_log.h`, `bx_xmem_internal.h`, `bx_shader_bridge.h`) and canonical export tables for all 17 shim DLLs (16 mingw-w64 C++ shims plus the Rust `bx_shader_bridge.dll`) |
| `launcher/` | Track A | Rust (`arm64`) | `bx-cli` (`doctor`, `probe`, `shader` + `shader translate`/`shader coverage`, `setup`, `preflight`, `trace`, `run`, `stop`), `bx-probe` (PE32+ import classifier), `bx-telemetry` (JSONL trace aggregator) |
| `shims/runtime_veh/` | Track A | C++20 (`x86_64` PE) | `bx_runtime_veh.dll`: `clwb` VEH trap, `adcx`/`adox` tripwire, Lockhart/Anaconda memory profile config, structured JSONL logging |
| `shims/win32_bridge/` | Track A | C++20 (`x86_64` PE) | `api-ms-win-core-psm-appnotify-l1-1-0/1.dll` stubs and `ext-ms-win-rtcore-ntuser-*` → `user32.dll` forwarders; CrossOver answers these API-set names itself for static imports, so the files are not loaded that way ([ADR 0007](docs/adr/0007-api-set-shims-under-crossover.md)) |
| `shims/xmem/`, `shims/xcrdapi/` | Track B | C++20 (`x86_64` PE) | `xmem.dll` (13 Xbox memory APIs + internal region stats) and `XCRDAPI.dll` (`DStorageGetFactory` async I/O) |
| `shims/d3d12_xs/`, `shims/xg_xs/`, `shims/ffx_bvh_hooks/` | Track C | C++20 (`x86_64` PE) | Xbox D3D12 COM proxy over D3DMetal 3.0, RDNA 2 texture tiling (`XG`), and future FidelityFX/BVH4 hooks |
| `shader-transpiler/` | Track D | Rust (`arm64`) | `dxbc-accc` (`DXBC`/`DXIL`/`ACCC`/`FSPX` classifier, bitstream reader/writer), `gfx10-translate` (GFX10.3 ISA → HLSL for **VS/PS** — including control flow as a basic-block state machine — and one **compute** UAV path behind an explicit `[numthreads]`, not yet wired into a pipeline), `dxil-atomic64`/`dxil-wave32` (64-bit-atomic lock-sequence and wave32 lowering), `d3dmetal-harness` (isolation probe + golden VS/PS pairs) |
| `shims/xgameruntime/`, `shims/gameinput/`, `shims/audio/` | Track E | C++20 (`x86_64` PE) | Offline GDK runtime (`xgameruntime.dll`), `GameInput.dll` (`@1`), and `AcpHal.dll`/`xapu.dll`/`chad.dll` |
| [`tests/conformance/`](tests/conformance/README.md) | Track F | C++20 (`x86_64` PE) | Auto-discovered clean-room synthetic PE32+ test binaries (`test_*/CMakeLists.txt`) |

---

## Quick Start

### Requirements

- **Apple Silicon Mac** running native ARM64 macOS with **Rosetta 2** and **CrossOver 26.3+** (external install).
- **Rust toolchain** (`aarch64-apple-darwin`, Rust 1.85+ / 1.100.0).
- **`mingw-w64` & `cmake`** (`brew install mingw-w64 cmake`) for cross-compiling x86-64 Windows PE32+ shims on macOS.
- **Python 3.11+** for export verification and repository hygiene checks.

### Build & Verify

```sh
git clone https://github.com/MacosPorters/betterxen.git
cd betterxen

# 1. Build & test the native ARM64 Rust workspace (launcher + shader-transpiler)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build -p bx-cli

# 2. Check host Apple Silicon, Rosetta 2, CrossOver, D3DMetal, and mingw-w64 readiness
target/debug/bx-cli doctor

# 3. Cross-compile the 16 x86-64 PE32+ mingw-w64 shim DLLs, build the Rust
#    bx_shader_bridge.dll with cargo, and build the conformance binaries
#    (automatically verifies every abi/defs/*.def export across all 17 DLLs and zero MinGW runtime DLL deps)
scripts/build-shims.sh

# 4. Run live synthetic PE32+ conformance tests inside CrossOver + Rosetta 2
target/debug/bx-cli run --prefix /tmp/bx-test --shims build-shims/bin --log /tmp/bx-test.jsonl --exe build-shims/bin/test_veh_clwb.exe
target/debug/bx-cli run --prefix /tmp/bx-test --shims build-shims/bin --log /tmp/bx-test.jsonl --exe build-shims/bin/test_shim_exports.exe
target/debug/bx-cli trace /tmp/bx-test.jsonl

# 5. Reproduce a milestone exit gate on a CrossOver host and write a receipt
#    (one line per fixture plus the raw JSONL under artifacts/m3 or artifacts/m4)
scripts/hybrid/accept-m3.sh betterxen d3dmetal   # M3: 10 ok expected
scripts/hybrid/accept-m4.sh betterxen d3dmetal   # M4: 5 ok expected
scripts/hybrid/accept-m5.sh betterxen d3dmetal   # M5: 5 ok expected (verified complete)

# 6. Check Markdown links & repository hygiene
python3 scripts/audit/docs_hygiene.py
```

### `bx-cli` Commands

| Command | Purpose |
| --- | --- |
| `bx-cli doctor` | Inspects Apple Silicon host, RAM (recommends `lockhart` on 16 GB Macs or `anaconda` on 32 GB+), Rosetta 2, CrossOver, D3DMetal, and `mingw-w64` |
| `bx-cli probe <pe32+>` | Static PE32+ import scanner that classifies every imported DLL into Tracks A–E or Wine built-ins |
| `bx-cli shader <blob>` | Classifies a `DXBC` shader container (`DXIL` vs. legacy `SHDR`/`SHEX` vs. `ACCC`/`FSPX`) |
| `bx-cli run --exe <path> ...` | Launches a PE32+ binary under CrossOver/Wine with `env_clear()` host isolation (`--inherit-env` opt-in), `ROSETTA_ADVERTISE_AVX=1`, `WINEDLLOVERRIDES`, `BX_PROFILE`, and JSONL trace capture. Needs `--bottle` or `--prefix`; supervised with timeout, stall, memory and output limits and writes a JSON record |
| `bx-cli stop (--bottle B \| --prefix P)` | Recovers an environment after a supervisor was force-killed |
| `bx-cli shader translate <vs> <ps> --out <dir> [--root <layout>]` | Translates a console `ACCC`/`FSPX` **VS/PS pair** to HLSL with `gfx10-translate`; `<layout>` is the root signature's parameters (e.g. `T,S:0:0,C2:1:0,B:2:0`) |
| `bx-cli shader coverage <dir>` | Ranks what blocks translation across a folder of `*_VS.*` / `*_PS.*` shaders |
| `bx-cli setup [--find] [--target-exe <p>] [--gdk-root <d>] [--ghidra-results <d>] [--dxc-dir <d>]` | Remembers where the target build, GDK, Ghidra results and open-source DXC are on this machine (outside the repository) |
| `bx-cli preflight` | Checks host, CrossOver, the target build, the GDK, the Ghidra results and disk space; fails if anything is missing |
| `bx-cli trace <log.jsonl>` | Aggregates `bx_runtime_veh.dll` logs (unimplemented API counts, COM vtable misses, `clwb` VEH traps, ADX tripwires) |

---

## Contributing with Humans & Coding Agents

BetterXen is built for **parallel work across 5–8+ contributors and coding agents** (`AGENTS.md` — symlinked as `CLAUDE.md` — holds the full ruleset):

1. **Pick a track & claim an issue** from [docs/issues/wave-1-backlog.md](docs/issues/wave-1-backlog.md) (or GitHub Issues using `.github/ISSUE_TEMPLATE/track-handoff.yml`). Reply `Claiming — branch: track-<a..f>/<issue>-<slug>` before coding.
2. **Isolate your branch or worktree:** `git worktree add ../wt-<issue> -b track-<a..f>/<issue>-<slug> origin/main`.
3. **Stay inside your issue's exclusive file scope:** Never edit another track's directory inside a feature PR. Need a new cross-DLL helper? Open a small `[ABI]` PR touching only `abi/` first.
4. **Add a conflict-free conformance test:** Drop `tests/conformance/test_<name>/CMakeLists.txt` + `main.cpp` — CMake auto-discovers `test_*` directories with zero edits to shared files.
5. **Run the verification commands above**, update [CHANGELOG.md](CHANGELOG.md) under `[Unreleased]`, sign off commits (DCO `Signed-off-by`), and open a PR with `Closes #<issue>`.

See [AGENTS.md](AGENTS.md), [CONTRIBUTING.md](CONTRIBUTING.md), [docs/architecture/parallel-tracks.md](docs/architecture/parallel-tracks.md), and [docs/README.md](docs/README.md).

---

## Current Verified Scope & Limitations

- **Verified (local Apple M3 Max, 64 GiB, macOS 26.5.1, CrossOver 26.3.0, Rosetta 2, D3DMetal 3.0)** — every line below was measured on this host; none is inherited from an earlier revision:
  - **Rust workspace:** `cargo test --locked --workspace --no-fail-fast -- --test-threads=1` → **416 passed, 0 failed, 1 ignored** across the launcher, probe, telemetry, shader-transpiler and native-lowering suites (the 127 GFX10.3 ISA decoder vectors and the 3 golden VS/PS pairs included; the one ignored test needs a user-supplied `D3DMetal.framework`).
  - **Shim set:** `scripts/build-shims.sh` cross-compiles the mingw-w64 C++ shims and the Rust `bx_shader_bridge.dll` and strictly verifies **18 PE32+ DLLs, 118 exact exports, 0 extra, 0 forbidden MinGW imports**.
  - **`test_shim_exports.exe` loads every staged shim DLL via `LoadLibraryA` and resolves its frozen exports via `GetProcAddress` inside CrossOver/Wine** — 30 checks across the 18 DLLs, including the Rust bridge and the M5 `XAudio2_9.dll`.
  - **M3 receipt — `scripts/hybrid/accept-m3.sh betterxen d3dmetal` → 10 ok, exit 0** (`artifacts/m3/`): `test_xg_xs` (RDNA 2 tiling), `test_shader_gate` (75 checks: DXIL SM 6.6 pass, ACCC-only refusal, wave-wide refusal), `test_xcrdapi` and `test_xcrdapi_xbox` (DirectStorage, including GDeflate and zlib `compression_lz`), `test_xcrdapi_abi`, `d3d12-multiqueue` **plus its `--omit-compute-wait` negative control** (compute → direct cross-queue texture read-back, byte-exact), `test_console_cache` (HLSL disk cache), `test_wave_lanes` (carried `PSV0` wave lanes), and the native `test_dxil_normalize`. Independently reviewed: **SOUND WITH CAVEATS**, gaps fixed.
  - **M4 receipt — `scripts/hybrid/accept-m4.sh betterxen d3dmetal` → 5 ok, exit 0** (`artifacts/m4/`): `test_d3d12_dxr` (`ID3D12Device5` query, minimal `CreateStateObject`, BLAS prebuild/build, `DispatchRays` — each executed to a fence), `test_d3d12_upscale` (16×16 gradient scene → bilinear 64×64 upscale, **byte-exact** read-back against an independent integer CPU model, tolerance 0), `test_gameinput_keyboard`, `test_gameinput_script` (scripted presses), `test_veh_continue_asserts`. Independently reviewed: **SOUND WITH CAVEATS**, every caveat closed.
  - **M5 — `scripts/hybrid/accept-m5.sh betterxen d3dmetal` → 5 ok, exit 0** (`artifacts/m5/`): `test_m5_soak` (bounded 30 s run: 121,531 iterations, growth 0.02 MiB vs a 64 MiB bound, `covered=d3d12-resources,pso,xmem,dstorage,xgameruntime`; a 2-hour run held **0.50 MiB**), `test_xgameruntime_saves`, `test_acphal_default_heap`, `test_audio_input`, and `test_audio_playback` (software mixer: max_delta **1.5e-05** vs an independently generated 440 Hz sine, peak 0.5, heap-growth gate whose **negative control was a one-off source edit** (disabling the queue free), which measured 524,288 bytes of growth and failed; there is no flag for it). The shim set is now **18 PE32+ DLLs / 118 exact exports**.
- **Measured limits — do not read the receipts as more than they are:**
  - The **DXR** evidence is D3DMetal **API-surface acceptance**, not ray-tracing correctness: `ray.hit.nonzero` is a documented **SKIP** (no SM 6.5 DXIL raygen/closest-hit shader is available), so BLAS traversal, triangle hits, shader-binding tables and payload delivery are unproven.
  - Both D3D12 fixtures link **`d3d12.dll` directly**, so they measure **D3DMetal**, not BetterXen's `d3d12_xs` proxy; `CreateStateObject` hands out a raw host `ID3D12StateObject` (`child_unproxied`), and the Xbox vtable facade upstream carries is not adopted here.
  - The M4 "upscaled scene" is a full-screen gradient with a **bilinear pixel-shader sample pass** — not FidelityFX/MetalFX, and not console compute translation.
  - **No live GPU frame has been measured** (no `Present`-to-display receipt).
- **Not yet implemented:**
  - Console `ACCC`/`FSPX` **compute** shader translation **wired into a pipeline** — `gfx10-translate` now translates one compute UAV path (buffer and 2-D-image stores/loads under an explicit `[numthreads]`), but the shader gate is unchanged, so the FidelityFX upscaler's 29 console compute containers still cannot run; the deeper lane is broken down in the roadmap.
  - Real audio/DSP **decoding** behind `xapu`/`chad` (still command-ring stubs), and **device audio output** — the new `XAudio2_9` shim mixes to a capture sink only, so nothing is audible (no CoreAudio/Metal sink).
  - `XGameSaveGetRemainingQuota` / `XGameSaveFilesGetRemainingQuota` quota reporting (stubs; the save round trip itself works).
  - Commercial Xbox game execution.

---

## Historical Native-First Research

The earlier paused native-first implementation (independent x86-64 interpreter/ARM64 DBT, bounded `gfx1030` RDNA 2 → MSL translator, native Metal backend, and Swift app) was retired from `main` per [ADR 0006](docs/adr/0006-retire-in-tree-native-workspace.md) and remains preserved permanently in Git history at tag `native-first-final`.

---

## License

BetterXen is licensed under the [GNU General Public License v3 or later](LICENSE). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) and [docs/legal.md](docs/legal.md) for attribution and legal scope.

BetterXen is an independent open-source project and is not affiliated with Microsoft, Xbox, Apple, CodeWeavers, or any game publisher.
