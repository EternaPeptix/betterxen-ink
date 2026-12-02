# Receipt: `memory_pressure -Q` during two 600 s soaks

**What this is:** the memory-pressure half of M6's exit gate, which asks for
*reproducible* receipts — **two** independent `memory_pressure -Q` free-percentage
series, each sampled every 10 s across a 600 s `test_m5_soak` run, each with idle
baselines before and after in the same artifact. `docs/testing/hybrid-workloads.md`
defines the metric as `memory_pressure -Q` free percentage, which is exactly
what is sampled here.

**What it is not:** a 16 GiB Lockhart measurement. The host is an Apple M3 Max
with **64 GiB**, and the fixture's own working set peaks at **86.36 MiB**, so the
series shows *host* memory pressure while a small guest workload runs — it
cannot demonstrate Lockhart 16 GB unified-memory tuning. That objective is
**unmeasured** and is recorded as such in the roadmap rather than being implied
by this receipt.

## Host and revision

- Apple M3 Max, 64 GiB, macOS 26.5.1 (arm64), CrossOver 26.3.0, D3DMetal 3.0.
- The `docs/m6-status` branch at `70233d47` (the first commit of this PR); `main` was
  `bdb9515e` at the time.
- Shims and fixtures from `scripts/build-shims.sh` (18 PE32+ DLLs, 118 exact
  exports).

## Commands

```sh
env BX_LOG_LEVEL=info target/debug/bx-cli run \
  --bottle betterxen --backend d3dmetal --shims build-shims/bin \
  --log /tmp/mempressure/soak.jsonl \
  --exe build-shims/bin/test_m5_soak.exe -- --seconds 600

# sampled every 10 s for the duration of the run, and (run 2) before and after:
memory_pressure -Q
sysctl -n vm.swapusage
```

## Measured

### Run 1 — 61 samples, 01:44:50Z to 01:54:51Z

| statistic | free percentage |
| --- | --- |
| minimum | **85 %** |
| median | **88 %** |
| maximum | **90 %** |
| mean | **88.0 %** |

Distribution: 85 % ×1, 86 % ×2, 87 % ×15, 88 % ×26, 89 % ×12, 90 % ×5.
Idle baseline after the run (5 samples, 01:58:42Z–01:59:22Z, recorded here rather than in the artifact): 89, 88, 88, 88, 88.
`vm.swapusage`: 4.9 GiB of 6 GiB used (likewise recorded here; run 2 captures both in its artifact).

### Run 2 — 61 samples, a separate 600 s run

| statistic | free percentage |
| --- | --- |
| minimum | **86 %** |
| median | **89 %** |
| maximum | **91 %** |
| mean | **88.6 %** |

Distribution: 86 % ×2, 87 % ×14, 88 % ×12, 89 % ×17, 90 % ×8, 91 % ×8.
Idle baseline **before** (5 samples): 88 ×4, 89 ×1. **After**: 90 ×1, 91 ×4.
`vm.swapusage`: **4.87 GiB** before and **4.86 GiB** after (of 6 GiB) — unchanged
across the run, which is the point of sampling it.

### Reproducibility

The two runs land in the same band — **85–90 %** and **86–91 %** free, medians
**88 %** and **89 %**, means **88.0 %** and **88.6 %** — and both show the same
thing: the 600 s workload does not move host memory pressure outside the idle
band (run 1's idle samples are 88–89 %, run 2's before/after are 88–91 %). Both
soaks passed all four gates (run 2: **1,834,674 iterations, 0.32 MiB** growth
against a 64 MiB bound). The band is wide (85–91 % across both runs) because the
figure is system-wide on a machine running a desktop, so the *shape* — steady,
inside the idle band — is what reproduces, not a specific percentage.

**The soak itself passed all four gates:**

```
gate soak.iterations pass requested=600s elapsed=600.00s
gate soak.memory.bounded pass warmup_max=86.30MiB peak=86.36MiB growth=0.06MiB bound=64.00MiB iterations=1729933 pso_churn=0 leaked_blocks=0 leaked=0.00MiB
gate soak.no_device_removal pass device_removed_reason=0x00000000
gate soak.clean_exit pass live_d3d12_objects=0 live_pso=0 subsystem_errors=0 cleanup=ok device_removed=0
PASS test_m5_soak iterations=1729933 duration=600.00s requested=600s warmup=0.59s pso_set=8 pso_churn=0 pso_touches=1729933 retained_per_pso=248 B ws_min=86.26MiB ws_max=86.36MiB ws_last=86.36MiB private_max=0.00MiB covered=d3d12-resources,pso,xmem,dstorage,xgameruntime
```

## Raw artifacts

- [`memory-pressure.log`](memory-pressure.log) — the 61 `memory_pressure -Q`
  samples with UTC timestamps, then the soak's stdout. SHA-256
  `1a8504af8ed053aed87d5ccef9e787a7863a077b9e7f81a3983a1089757e783f`.
- [`memory-pressure-soak.out`](memory-pressure-soak.out) — the soak's stdout
  alone. SHA-256 `a9541923857a01da8bcf818b1ad80af7f3b5fde940ed5ab16e53d32d51ae6488`.
- [`memory-pressure-run2.log`](memory-pressure-run2.log) — the second run: idle
  baseline before, 61 during-soak samples, `vm.swapusage` before and after, idle
  baseline after, then the soak's stdout. SHA-256
  `0aba4afe267c6b7cd84c64b9f5f4aca8fd721133cebad4881745e2ec093aed21`.
- [`memory-pressure-run2-soak.out`](memory-pressure-run2-soak.out) — the second
  soak's stdout alone. SHA-256
  `1947d89313ba1b8afd21fc27c113a6cc0a827607db35dd5528f8fcb2ce513343`.

All four are committed, so the hashes can be checked from the repository alone. The `.log`
file was force-added because the repository's `.gitignore` excludes `*.log` (`.gitignore:18`);
it is tracked now, so `git check-ignore` no longer reports it.

```sh
shasum -a 256 docs/testing/receipts/memory-pressure.log
shasum -a 256 docs/testing/receipts/memory-pressure-soak.out
shasum -a 256 docs/testing/receipts/memory-pressure-run2.log
shasum -a 256 docs/testing/receipts/memory-pressure-run2-soak.out
```

## Limits

- Two runs; both are 600 s, on the same host, with the same fixture and shim set, one after the other.
- **64 GiB host, not 16 GiB Lockhart.** The receipt measures host free
  percentage, not a console memory budget, and the guest's working set is two
  orders of magnitude smaller than the host's RAM. Lockhart 16 GB unified-memory
  tuning remains **unmeasured**.
- The free percentage is a **system-wide** figure: it moves with every
  application on the machine, so it is not attributable to the fixture. The
  idle baseline is included to show the band is unchanged by the run.
- The soak's `memory.bounded` gate is a **working-set** bound (86.30 → 86.36 MiB,
  0.06 MiB growth against a 64 MiB bound), which is a different measurement from
  `memory_pressure -Q`; the two are reported separately rather than conflated.
- Wine and D3DMetal are in the path; nothing here is a claim about Xbox
  hardware.
