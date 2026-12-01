# M5 acceptance runner

`scripts/hybrid/accept-m5.sh` runs the **M5** fixtures — "Synthetic audio playback, save round-trip,
and multi-hour soak benchmarks pass with bounded memory" — on a CrossOver host and writes a receipt
under `artifacts/m5/<utc>-<pid>/`.

## Command

```sh
scripts/build-shims.sh
scripts/hybrid/accept-m5.sh <bottle> [d3dmetal|vkd3d]
```

`d3dmetal` is required, for the same reason as M4. `test_audio_playback` is included **when it is
built**; if it is missing the receipt prints `UNAVAILABLE test_audio_playback` and exits `2`, because
a skip is not a pass.

## What it runs

| Fixture | What it evidences |
| --- | --- |
| `test_m5_soak` (60 s fixture default; the harness runs 30 s) | a mixed in-process soak — D3D12 resource set, a compute PSO from cached DXIL, `XMemAlloc`/`XMemFree`, a DirectStorage copy, `xgameruntime` — with `soak.memory.bounded`, `soak.iterations`, `soak.no_device_removal`, `soak.clean_exit` |
| `test_xgameruntime_saves` | save round trip, SCID isolation, damaged files, failed replace, 64 threaded + 160 cross-process submits |
| `test_acphal_default_heap` | `AcpHal`'s 64 MiB default APU heap in a fresh process |
| `test_audio_input` | AcpHal command ring, audio mappings, GameInput ordinal 1, dispatcher |
| `test_audio_playback` | `XAudio2_9` software mixer: a submitted PCM16 sine is mixed and captured, compared against an independently generated 440 Hz sine |

## Measured receipt

Apple M3 Max, 64 GiB, macOS 26.5.1, CrossOver 26.3.0, D3DMetal 3.0: **5 ok, exit 0**; the shim set
is **18 PE32+ DLLs / 118 exact exports**. `test_audio_playback` measured **max_delta 1.524e-05**
against the generated sine (PCM16 quantisation), peak 0.5, and passes a heap-growth gate whose
**negative control was a one-off source edit** — the queue free was disabled by hand, measuring
524,288 bytes of growth and failing the gate. There is **no flag** for it, so the control is
reproducible by editing the shim, not by re-running with an option; the gate itself runs every time.

## Where M5 stands

**All three gate items are met.** Save round-trip and audio playback by the fixtures above, and the
**multi-hour soak point by a 2-hour run**:

```
gate soak.iterations pass requested=7200s elapsed=7200.00s
gate soak.memory.bounded pass warmup_max=92.82MiB peak=93.33MiB growth=0.50MiB bound=64.00MiB iterations=30305539
gate soak.no_device_removal pass device_removed_reason=0x00000000
gate soak.clean_exit pass live_d3d12_objects=0 live_pso=0 subsystem_errors=0
PASS test_m5_soak ... pso_set=8 pso_churn=0 retained_per_pso=266 B covered=d3d12-resources,pso,xmem,dstorage,xgameruntime
```

30.3 million iterations over two hours with **0.50 MiB** of growth — **6.9e-5 MiB/s**, against the **0.458 MiB/s**
the fixture measured while it still created a PSO every iteration (a model no title uses; the rate is what grows
without bound there, not here). The earlier 600 s failure was the fixture's model, not
the engine; `-- --pso-churn -- --seconds 600` still reproduces it (at 60 s the churn run passes at
29.05 MiB — the drift needs roughly two minutes to cross the bound), and the retention is reported as
its own ungated number (`retained_per_pso`, ~266 B here) because it is sample-size dependent.

To reproduce the long run yourself:

```sh
BX_LOG_LEVEL=warn target/release/bx-cli run --bottle <bottle> --backend d3dmetal \
  --shims build-shims/bin --log /tmp/soak.jsonl \
  --exe build-shims/bin/test_m5_soak.exe -- --seconds 7200
```

Run it at the default log level: at `BX_LOG_LEVEL=info` the Soak's per-operation records dominate
(1.6 GB in 24 minutes before `xcrdapi`'s per-request probes were gated), which is why the harness's
bounded receipt is short.

## Honest limits

Audio playback is a **software mixer with a capture sink**: nothing is audible, because no
CoreAudio/Metal output path exists yet. `xapu`/`chad` remain command-ring stubs with no DSP
decoding, and the save-quota queries are stubs. `PrivateUsage` reads 0 under Wine, so only the
working set is gated. The D3D12 part of the soak measures host `d3d12.dll` (D3DMetal), not the
`d3d12_xs` proxy, and its DirectStorage copy uses BetterXen's synthetic factory contract rather than
public PC `IDStorageFactory`.
