# Receipt: frame-interval percentiles from `d3d11-frameloop`

**What this is:** the frame-pacing half of M6's exit gate — frame-interval
percentiles from a reproducible fixture, computed with the metric
[`docs/testing/hybrid-workloads.md`](../hybrid-workloads.md) defines (nearest rank,
`rank = ceil(p * n / 100)`, one-based, clamped to `[1, n]`; average rate
`1000 * n / sum(intervals)`).

**What it is not:** presentation timing, or a measurement of a machine's
capability from a single run. `d3d11-frameloop` renders offscreen (no window, no
swapchain, no `Present`) and measures *submit-to-GPU-completion* of one trivial
indexed triangle plus a synchronisation wait per frame. It is a harness and
driver-path reference, not a title's frame cost.

## Host and revision

- Apple M3 Max, 64 GiB, macOS 26.5.1 (arm64), CrossOver 26.3.0, D3DMetal 3.0.
- `main` at `7f1e1786` plus the `frameloop.c` change that added the interval
  summary (the per-frame `frame_ms` lines were already there).
- Shims and fixtures from `scripts/build-shims.sh` (18 PE32+ DLLs, 118 exact
  exports).

## Command

```sh
target/debug/bx-cli run --bottle betterxen --backend d3dmetal \
  --shims build-shims/bin --exe build-shims/bin/d3d11-frameloop.exe -- 300
# and the same with -- 1000
```

## Measured — six runs, three at each size

All six exited **0** with `gate frametime.intervals pass … all_positive_and_finite=yes`.

| n | average_rate_hz | p50 ms | p95 ms | p99 ms | p99.9 ms | max ms |
| --- | --- | --- | --- | --- | --- | --- |
| 300 | 2001.7 | 0.3642 | 0.7366 | 0.9388 | 23.4586 | 23.4586 |
| 300 | 2213.2 | 0.3412 | 0.7292 | 0.9666 | 19.3155 | 19.3155 |
| 300 | 2044.2 | 0.3609 | 0.8040 | 1.0729 | 20.0893 | 20.0893 |
| 1000 | 1910.1 | 0.3746 | 1.1395 | 1.8505 | 2.3115 | 19.0870 |
| 1000 | 2199.3 | 0.3363 | 0.7318 | 1.0143 | 1.8855 | 63.1388 |
| 1000 | 2084.8 | 0.3744 | 0.7756 | 0.9491 | 2.7824 | 42.2201 |

Raw lines as the fixture printed them:

```
note: frame_intervals n=300 usable=300 average_rate_hz=2001.7 p50_ms=0.3642 p95_ms=0.7366 p99_ms=0.9388 p99.9_ms=23.4586 max_ms=23.4586
note: frame_intervals n=300 usable=300 average_rate_hz=2213.2 p50_ms=0.3412 p95_ms=0.7292 p99_ms=0.9666 p99.9_ms=19.3155 max_ms=19.3155
note: frame_intervals n=300 usable=300 average_rate_hz=2044.2 p50_ms=0.3609 p95_ms=0.8040 p99_ms=1.0729 p99.9_ms=20.0893 max_ms=20.0893
note: frame_intervals n=1000 usable=1000 average_rate_hz=1910.1 p50_ms=0.3746 p95_ms=1.1395 p99_ms=1.8505 p99.9_ms=2.3115 max_ms=19.0870
note: frame_intervals n=1000 usable=1000 average_rate_hz=2199.3 p50_ms=0.3363 p95_ms=0.7318 p99_ms=1.0143 p99.9_ms=1.8855 max_ms=63.1388
note: frame_intervals n=1000 usable=1000 average_rate_hz=2084.8 p50_ms=0.3744 p95_ms=0.7756 p99_ms=0.9491 p99.9_ms=2.7824 max_ms=42.2201
```

## What reproduces, and what does not

**Reproduces:** the shape. Every run has a sub-millisecond median, a p95 within
0.73–1.14 ms, a p99 of 0.94–1.85 ms, and a maximum one to two orders of magnitude
larger than the median (19–63 ms) — i.e. the trivial draw is paced by
synchronisation, and occasional multi-millisecond stalls dominate the extreme
tail.

**Does not reproduce:** the magnitudes. Across runs the average rate moved
between **1910 and 2213 Hz** and the maximum between **19 and 63 ms** — a 1.16×
spread on the rate and 3.3× on the maximum. An earlier pair of runs on the same
host while other work was building measured **1131 Hz / max 125.9 ms** (n=300)
and **1765 Hz / max 29.5 ms** (n=1000). **A single run is therefore not a receipt
of a machine's capability**, and this document does not present one; it records
repeats so the spread is visible.

**Do not read p99.9 at n=300 as a count of stalls.** Nearest rank for p99.9 at
n=300 is rank 300, which is the maximum **by construction** — the fixture's own
document warns of exactly this (`hybrid-workloads.md`, metric table). At n=1000
p99.9 is rank 999 and stays below the maximum in all three runs, which is the
size to use when the extreme tail matters.

## Negative control

`d3d11-frameloop --negative-control 5` deliberately expects a centre pixel the
shader never writes, and still fails:

```
centre pixel = 51 102 204 255
FAIL pixels
guest exited with status: exit status: 1
```

## Limits

- Offscreen, no `Present`: the interval includes the event-query
  submit-to-completion wait, not presentation, compositing or vsync.
- One trivial triangle: the measurement is dominated by synchronisation, so it is
  a harness/driver reference, not a rendering cost.
- Wine and D3DMetal are in the path; the numbers are this host's.
- The fixture gates only that every interval is a usable measurement (positive,
  finite, one per frame) and exits **1** if not — the same exit code as a wrong
  pixel, because both are the fixture's own checks failing. A hard frame-time
  bound is deliberately not gated: it would be a property of the machine.
