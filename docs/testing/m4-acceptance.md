# M4 acceptance runner

`scripts/hybrid/accept-m4.sh` runs the **M4 exit gate** — "Synthetic DXR + upscaled 3D scene and
scripted `GameInput` conformance tests pass" — on a CrossOver host and writes a receipt under
`artifacts/m4/<utc>-<pid>/`.

## Command

```sh
scripts/build-shims.sh
scripts/hybrid/accept-m4.sh <bottle> [d3dmetal|vkd3d]
```

`d3dmetal` is **required**: the DXR fixture needs a host `ID3D12Device5`, and only D3DMetal has a
measured one, so any other backend is refused rather than producing a receipt that cannot evidence
the DXR lane. The script rebuilds `target/release/bx-cli` when it is missing or older than the
launcher sources, and warns when the shim set is older than its sources.

## What it runs

| Fixture | Status convention | What it evidences |
| --- | --- | --- |
| `test_d3d12_dxr` | 0 pass / 1 fail / 77 unavailable | `ID3D12Device5` query, minimal `CreateStateObject`, BLAS prebuild/build and `DispatchRays`, **each executed to a GPU fence**. `ray.hit.nonzero` is a documented internal **SKIP** |
| `test_d3d12_upscale` | 0 pass / 1 fail | 16×16 gradient scene → bilinear 64×64 upscale, **byte-exact** read-back against an independent integer CPU model (tolerance 0) |
| `test_gameinput_keyboard` | 0 pass / 1 fail | keyboard-backed `GameInput` pad: enumeration, state, foreground handling |
| `test_gameinput_script` | 0 pass / 1 fail | `BX_INPUT_SCRIPT` scripted presses at fixed times (the fixture sets its own script) |
| `test_veh_continue_asserts` | 0 pass / 1 fail | `BX_CONTINUE_ASSERTS=1` steps over an `int3` in the executable, not elsewhere |

Exit codes match `accept-m3.sh`: `0` every fixture passed, `1` a fixture failed, `2` at least one
was UNAVAILABLE (a skip is never a pass). A fixture that exits 0 while printing its own `SKIP:` line
has that skip printed on its receipt line, so it cannot read as a plain `ok`.

## Measured receipt

Apple M3 Max, 64 GiB, macOS 26.5.1, CrossOver 26.3.0, D3DMetal 3.0: **5 ok, exit 0**. Independent
review verdict: **SOUND WITH CAVEATS**, and every caveat was closed.

## What this receipt does not show

- The DXR evidence is **API-surface acceptance**, not ray-tracing correctness: with no SM 6.5 DXIL
  raygen/closest-hit shader available, BLAS traversal, triangle hits, shader-binding tables and
  payload delivery are unproven.
- Both D3D12 fixtures link **`d3d12.dll`** directly, so they measure **D3DMetal**, not BetterXen's
  `d3d12_xs` proxy.
- The "upscaled scene" is a full-screen gradient with a **bilinear pixel-shader sample pass** — not
  FidelityFX/MetalFX, and not console compute translation.
