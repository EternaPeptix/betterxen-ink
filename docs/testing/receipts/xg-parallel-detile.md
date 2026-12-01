# Receipt: row-band parallel detiling was slower, and was reverted

**Status:** measured, rejected, reverted. Nothing in `shims/xg_xs` changed as a
result; `tests/conformance/test_xg_copy_throughput` is the standing evidence
that the serial path is byte-exact and what it costs.

Under the receipts policy in [`docs/testing`](../),
*anything not archived is treated as unverified* — so the numbers that decided
against the parallel copy are recorded here verbatim, with the revision and host
they were measured on. The parallel implementation itself is **not** in this
tree: it was written, measured and then reverted in the same change, so a reader
cannot re-run that comparison from `main`. The fixture that measured it survives
and measures the **serial baseline**, which is what a future attempt must beat.

## Host and build

- Apple M3 Max, 64 GiB, macOS 26.5.1 (arm64), CrossOver 26.3.0, D3DMetal 3.0.
- Pre-revert revision: the parallel copy of `shims/xg_xs/xg_xs.cpp` in the
  authoring branch of PR #134 (not merged); shims built by
  `scripts/build-shims.sh` with the same mingw-w64 toolchain as `main`.
- Fixture: the first version of `test_xg_copy_throughput` (then named
  `test_xg_detile_perf`), 64 MiB linear `CopyIntoSubresource`/
  `CopyFromSubresource` round trip, one warm-up plus 9 timed iterations per
  configuration, configurations interleaved round-robin, `memcmp` of the full
  64 MiB on every iteration.

## Measured

Band count came from `BX_XG_COPY_THREADS` (the parallel copy's own switch).

```
note: processors=16 auto_bands=8 (clamped to 8)
note: config=1 bands=1 pair_bytes=67108864 median_ns=3414000 mib_per_s=18746.3 iterations=9 exact=yes
note: config=8 bands=8 pair_bytes=67108864 median_ns=3678100 mib_per_s=17400.3 iterations=9 exact=yes
note: config=auto bands=auto pair_bytes=67108864 median_ns=3923500 mib_per_s=16312.0 iterations=9 exact=yes
gate detile.roundtrip.exact pass config=1 bands=1 bytes=67108864 layout=linear
gate detile.roundtrip.exact pass config=8 bands=8 bytes=67108864 layout=linear
gate detile.roundtrip.exact pass config=auto bands=auto bytes=67108864 layout=linear
gate detile.tiling.reorders pass tiled_bytes=65536 differing_bytes=65216 layout=sw_64kb_s
gate detile.tiled.roundtrip.exact pass tiled_bytes=65536 bytes=65536 layout=sw_64kb_s
gate detile.parallel.not_slower FAIL bands=1_ns=3414000 bands=8_ns=3678100 ratio=0.928
FAIL test_xg_detile_perf checks=6 bands1_ns=3414000 bands1_mib_s=18746.3 bands8_ns=3678100 bands8_mib_s=17400.3 auto_ns=3923500 auto_mib_s=16312.0
```

Four further runs at the same 1-band / 8-band configurations measured ratios
**0.942, 0.904, 0.894, 0.928**, so eight bands was slower every time — 5.8 % to
10.6 %. The `detile.parallel.not_slower` gate was written at `>= 0.95` and left
there: the run failed, which is the honest outcome for a change that did not
help.

## Why it is slower

The copy is memory-bandwidth-bound — one thread already runs at ~18.3 GiB/s
(18,746 MiB/s) on 64 MiB — and the implementation created seven threads per
call, fourteen per round trip. Thread creation plus bandwidth saturation
dominates any parallelism. This is an inference from the timings, not a profile.

## The limit that blocks the tiled half

`copy_tiled_sw64kb_s` implements exactly one 64 KiB tile (128×128 RGBA8), so a
`SW_64KB_S` subresource wider or taller than that tile is refused:

```
note: sw64kb_s_4096 create_hr=0x00000000 size_bytes=65536 copy_hr=0x80070057 reason=single_64kib_tile_cannot_cover_4096x4096
```

The largest supported tiled copy is therefore 64 KiB, one band. Multi-tile
`SW_64KB_S` copy support is a separate, larger piece of work; until it exists the
tiled band loop cannot demonstrate a speedup at all.

## What ships instead

- `shims/xg_xs/xg_xs.cpp` is the serial code it was before the experiment.
- `tests/conformance/test_xg_copy_throughput` measures the **serial** 64 MiB
  round trip and asserts: byte-exactness on every timed iteration, a
  100 MiB/s throughput sanity floor (not a target), that tiling **reorders** the
  bytes (65,216 of 65,536 differ), the one-tile round trip, and — as a canary —
  that a 4096-wide `SW_64KB_S` subresource is still refused with
  `E_INVALIDARG`. When multi-tile support lands that canary fails, and this
  receipt and the fixture must be updated rather than the limit being
  forgotten.
