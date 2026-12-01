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
| `test_m5_soak` (30 s default) | a mixed in-process soak — D3D12 resource set, a compute PSO from cached DXIL, `XMemAlloc`/`XMemFree`, a DirectStorage copy, `xgameruntime` — with `soak.memory.bounded`, `soak.iterations`, `soak.no_device_removal`, `soak.clean_exit` |
| `test_xgameruntime_saves` | save round trip, SCID isolation, damaged files, failed replace, 64 threaded + 160 cross-process submits |
| `test_acphal_default_heap` | `AcpHal`'s 64 MiB default APU heap in a fresh process |
| `test_audio_input` | AcpHal command ring, audio mappings, GameInput ordinal 1, dispatcher |
| `test_audio_playback` | `XAudio2_9` software mixer: a submitted PCM16 sine is mixed and captured, compared against an independently generated 440 Hz sine |

## Measured receipt

Apple M3 Max, 64 GiB, macOS 26.5.1, CrossOver 26.3.0, D3DMetal 3.0: **5 ok, exit 0**; the shim set
is **18 PE32+ DLLs / 118 exact exports**. `test_audio_playback` measured **max_delta 1.524e-05**
against the generated sine (PCM16 quantisation), peak 0.5, and passes a heap-growth gate that has a
negative control.

## Where M5 stands

Two of the three gate items are met — save round-trip and audio playback. The **multi-hour soak point
is not met**, and the receipts say why: a 600 s run of the soak completes 2,234,223 iterations with
working-set growth **274.61 MiB** against the 64 MiB bound, i.e. **0.458 MiB/s ≈ 129 B retained per
created PSO** in D3DMetal's bookkeeping. The fixture churns ~3,700 PSOs/s, which no title does, so
the follow-up is to model a title's PSO lifetime (a small warm-up set kept alive) and to report PSO
retention as its own number instead of gating on it. See the M5 row of
[`docs/roadmap.md`](../roadmap.md) for the current wording.

Audio playback is a **software mixer with a capture sink**: nothing is audible, because no
CoreAudio/Metal output path exists yet. `xapu`/`chad` remain command-ring stubs with no DSP
decoding, and the save-quota queries are stubs.
