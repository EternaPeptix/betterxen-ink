# Archived receipts

Long receipts whose raw artifacts live under the (gitignored) `artifacts/` tree are archived here
as committed records: the exact command, the fixture's gate lines, the host and software versions,
and the SHA-256 of the raw log. A receipt in this directory is the durable evidence for the claim
that cites it, and where the raw output is small enough to commit it ships beside the receipt so the
recorded hash can be checked from the repository alone; anything not archived here is, by policy,
treated as unverified.

| Receipt | Claim it evidences |
| --- | --- |
| [`soak-7200.md`](soak-7200.md) + [`soak-7200.out.gz`](soak-7200.out.gz) | the M5 multi-hour soak: a 2-hour `test_m5_soak` run, 26.77 M iterations, **0.57 MiB** growth against a 64 MiB bound, no device removal, clean exit — reproducible (a second run measured 0.50 MiB). **Bounded working set on a 64 GiB host, not a memory-pressure measurement** |
| [`frame-pacing.md`](frame-pacing.md) | the M6 frame-pacing receipt: six runs of `d3d11-frameloop` (three at 300 and three at 1000 frames) with nearest-rank percentiles, all exit 0; the shape reproduces, the magnitudes do not. Offscreen, no `Present` |
| [`memory-pressure.md`](memory-pressure.md) + `memory-pressure.log` + `memory-pressure-soak.out` | the M6 memory-pressure receipt, in **two** independent runs: 61 `memory_pressure -Q` samples every 10 s across each 600 s soak, **85–90 %** and **86–91 %** free (medians 88 % / 89 %), idle baselines before and after in the same band, `vm.swapusage` unchanged, and 1,729,933 / 1,834,674 iterations with 0.06 / 0.32 MiB working-set growth. A **64 GiB host** measurement — Lockhart 16 GB tuning is still unmeasured |
| [`xg-parallel-detile.md`](xg-parallel-detile.md) | the measured **negative** result for row-band parallel detiling in `xg_xs`: eight bands ran 5.8–10.6 % slower than one on a 64 MiB linear copy, so the parallel copy was reverted; also records the single-64-KiB-tile limit of `copy_tiled_sw64kb_s` |
