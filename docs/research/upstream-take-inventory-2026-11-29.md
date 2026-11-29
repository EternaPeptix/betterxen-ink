# Upstream take inventory (2026-11-29)

An independent read-only audit of `origin/main` (`b36e3976`) against our fork
(`ink/main`, `42aa28b7` at the time of the audit). Merge-base `b3253205`.
**99 fork-only / 69 upstream-only** commits.

The question was: what on upstream main is worth taking, and what conflicts with
our M3 work?

## Bottom line

**Upstream has no competing Branch D1 implementation.** `5a6e7868` (#637) is
documentation-only console shader ABI research (NewBE PIX observations: default
wave64, root data from `s4`, root descriptors, `NUM_RECORDS=-1`, descriptor word
3 decode, ACO vs NewBE caveats, class U provenance). It touches none of
`dxbc-accc`, `dxil-wave32`, `dxil-atomic64`, or `test_dxil_normalize`.

**No ABI drift.** `origin/main:abi` and `ink/main:abi` have the **same tree ID**
(`4ff498a6`). `abi/defs` still has 19 `.def` files / 17 PE32+ DLLs, and
`xg_xs.def` still exports only `XGCreateTextureComputer` and
`XGSuggestSwizzleMode`. The XG change is a source/vtable contract rewrite, not
an export-count change.

**The one upstream change that would destroy M3 functionality is the XG
rewrite** (`28a9c868`), which drops `SW_64KB_D`.

## Divergence by area

Path-filter counts (commits touching each path; overlaps exist, so this is an
inventory filter, not a partition of 69):

| Area | Upstream commits |
| --- | --- |
| `shims/d3d12_xs` | 6 |
| `shims/xmem` | 4 |
| `shims/xcrdapi` | 2 |
| `shims/xg_xs` | 2 |
| `shims/runtime_veh` | 5 |
| `shims/xgameruntime` | 2 |
| `shims/audio` | 1 |
| `docs` / `AGENTS.md` / `CHANGELOG.md` | 27 |
| `tests` | 22 |
| `launcher` | 4 |
| `abi/` | **0** |

Our fork has **no** changes since the merge-base in `shims/audio`,
`shims/xmem`, `shims/runtime_veh`, `shims/xgameruntime`, or
`shims/d3d12_xs`. Our M3 work is in `shader-transpiler`, `shims/xcrdapi`,
`shims/xg_xs`, `launcher/bx-cli`, docs and tests. So most upstream
D3D12/xmem/audio/VEH/xgameruntime work is **additive** to our tree.

## Exact both-side file intersection (12 paths)

`CHANGELOG.md`; `docs/README.md`; `docs/research/rdna2.md`;
`docs/roadmap.md`; `launcher/crates/bx-cli/src/main.rs`;
`shims/xcrdapi/CMakeLists.txt`; `shims/xcrdapi/synthetic_storage.h`;
`shims/xcrdapi/xcrdapi.cpp`; `shims/xg_xs/xg_texture.h`;
`shims/xg_xs/xg_xs.cpp`; `tests/conformance/test_xcrdapi/main.cpp`;
`tests/conformance/test_xg_xs/main.cpp`.

Churn (fork vs upstream, from the merge-base):

| Path | Fork | Upstream |
| --- | --- | --- |
| `CHANGELOG.md` | +24/-105 | +73/0 |
| `docs/roadmap.md` | +1/-1 | +81/-20 |
| `bx-cli/src/main.rs` | +102/0 | +126/-1 |
| `xcrdapi.cpp` | +98/-9 | +135/-11 |
| `xg_texture.h` | +4/-3 | **deleted 195 lines** |
| `xg_xs.cpp` | +66/-19 | **deleted 1331 lines** |
| `test_xcrdapi/main.cpp` | +217/-7 | +8/-4 |
| `test_xg_xs/main.cpp` | +82/-13 | **deleted 1023 lines** |

## Prioritised recommendation

### P0 — small, high value

1. **Port `b96a9b59`** (AutoSubmitDisabled full-queue fix) — **DONE**, PR #41.
   Our `reserve_locked()` had the old unconditional submit, and our
   `CreateQueueX` hardcoded `capacity / 2`, so the bug was latent: no Xbox
   queue could reach `auto_submit_ == 0`. Both ported, plus the regression
   test.
2. **Cherry-pick `22458691`** (VEH/bx-telemetry diagnostics) — **DONE**, PR #43.
   Taken as the whole five-commit VEH stack (`0b474941`, `7c807d8b`,
   `f7748387`, `17e2e2a8`, `22458691`), which also brings
   `test_veh_breakpoint` and `test_veh_diagnostics`. Our fork had no
   `bx-telemetry` changes, so the only conflict was `CHANGELOG.md`.
3. **Cherry-pick `d4996ba9`** (XPackage installation monitors) — **DONE**, PR #44.
   Taken with `27bfa17c`. Additive to our untouched `xgameruntime`.
4. **Take `d99e35ad` + `506defdd` together** — **DONE**, PR #45. IAcpHal slot
   order and shape-context allocations, then the fresh-process 64 MiB
   default-heap fixture. Replaces our `E_NOTIMPL` shape-context stub.

### P1 — merge/port, not cherry-pick

5. **Port `1b04d6e2`** — **PARTIALLY ALREADY PRESENT.** Our
   `shims/xg_xs/xg_texture.h` already caps at the **public D3D12 limits**
   (`BX_XG_MAX_TEXTURE_EDGE 16384`, `BX_XG_MAX_ARRAY_SLICES 2048`), and
   `CopyInto/FromSubresource` already rejects an out-of-range
   `array_slice`/`mip_level` (`xg_xs.cpp:1116, 1149`). The part we lack is
   upstream's **per-dimension `GetResourceTiling`** (D3D12 standard 3D tile
   shapes with depth tiles, a 64 KiB element row for 1D, 64 KiB for
   buffers), which depends on upstream's replacement `xg_xbox.cpp` and
   would need a **merged XG that retains our `SW_64KB_D`**.
6. **Merge PR #655's zlib decoder** (`6cfade83`) — **DONE**, PR #47.
   `zlib_inflate.cpp/.h` (RFC1950/1951, no third-party code) is compiled
   alongside our vendored libdeflate GDeflate decoder. One
   `uncompressed_size` field; upstream's tracing wrapper renamed
   `fulfill_traced`; Xbox bit 0 read as **ZlibDecompress** (documented),
   with GDeflate reached through the public `IDStorageQueue`. Upstream's
   zlib tests came through.
7. **Consider `aec6766b` + `8627285a`** (documented four-parameter
   `D3D12XboxCreateDevice(adapter, params, riid, ppv)`) as a separate
   ABI/vtable merge, not an M3 cherry-pick.

### P2 — coherent feature branches / defer

8. **Xbox-layout D3D12 stack** (`ea29d3fc`, `e04a3b3f`, `957b8efb`,
   `30197aa2`, `2cc64bd6`) and **xmem stack** (`af869008`, `43cb1aab`,
   `d724c6c0`, `c963b9bc`): valuable new capability, additive to our tree, but
   large and needing dedicated validation. `2cc64bd6` also adds
   `reject_unclassified_dxil` for `NOBC`/header-only DXIL — compare with our
   gate before merging.
9. **Docs** (`5a6e7868`, `e21f41ae`, `fe28c5c2`, `eee9a4fc`) by documentation
   decision only. `docs/roadmap.md` is a large rewrite (+81/-20) against our
   M3 roadmap. Skip `ca2b48ef` standalone (changelog-only for upstream's XG).

## Do not take

- **`28a9c868`** (the documented XG contract rewrite). It deletes our
  `xg_xs.cpp`, `xg_texture.h` and `test_xg_xs`, replacing them with
  `xg_xbox.cpp`/`test_xg_xbox`. It has the documented XG ABI and useful
  1D/3D tiling/limits, but **regresses our `SW_64KB_D`**: upstream
  `test_xg_xbox/main.cpp:330-331` explicitly asserts `64KB_D` **falls back to
  LINEAR**, while our `test_xg_xs` has real `SW_64KB_D` at 32 bpp (the
  bit-6/7 swap). Estimated **1–3 days plus validation** to port D and
  reconcile the vtable/layout/tests. **Merge/port, never cherry-pick.**

## Verification boundary

The audit was read-only: `git show`, `git log`, `git diff`. No upstream commit
was built or run by the auditor. The one ported fix (`b96a9b59`) was built with
`scripts/build-shims.sh` (17 DLLs, 113 exports) and its regression test was
**not** executed under CrossOver, which is not installed on this host.
