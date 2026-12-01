# M3 acceptance runner

`scripts/hybrid/accept-m3.sh` runs the **M3 exit gate** on a CrossOver host and
writes a receipt. It was written because **no M3 PE32+ fixture had a recorded
live CrossOver 26.3 + D3DMetal run**; the gate now passes (**10 ok, exit 0** on an
Apple M3 Max, macOS 26.5.1, CrossOver 26.3.0) and the receipt is what the
`Verified complete` status in [`docs/roadmap.md`](../roadmap.md) rests on.
Independent review verdict for M3: **SOUND WITH CAVEATS** (one documentation gap,
since fixed).

## Command

```sh
scripts/build-shims.sh
scripts/hybrid/accept-m3.sh <bottle> [d3dmetal|vkd3d]
```

`<bottle>` is an existing `win11_64` CrossOver bottle. **D3DMetal is the only
backend that runs SM 6.6 DXIL**, so use it for `test_shader_gate`; `vkd3d`
reports `Cannot load DXIL conversion library` for those PSOs.

The script builds `target/release/bx-cli` if it is missing **or older than the launcher
sources**, so a stale runner cannot fail a fixture for the wrong reason; it also warns when
`shims/` or `abi/` are newer than the built DLLs.

## What it runs

| Fixture | Backend | Status convention |
| --- | --- | --- |
| `test_xg_xs` | any | 0 pass / 1 fail |
| `test_shader_gate` | **d3dmetal** | 0 pass / 1 fail / 77 unavailable |
| `test_xcrdapi` | any | 0 pass / 1 fail |
| `test_xcrdapi_xbox` | any | 0 pass / 1 fail |
| `test_xcrdapi_abi` | any | 0 pass / 1 fail |
| `d3d12-multiqueue` | any | 0 pass / 1 fail / 77 unavailable / 3 usage |
| `test_dxil_normalize` | **native ARM64 Rust**, not a guest | `cargo test -p test-dxil-normalize` |

The `d3d12-multiqueue` **negative control** is a separate invocation:

```sh
scripts/hybrid/accept-m3.sh <bottle> d3dmetal
# then, on the same bottle:
target/release/bx-cli run --bottle <bottle> --backend d3dmetal \
    --shims build-shims/bin --log /tmp/m3-missing-wait.jsonl \
    --exe build-shims/bin/d3d12-multiqueue.exe --omit-compute-wait
```

The control **passes only if the readback differs** from the expected image.
Record it separately from the ordered run; a matching image fails the control.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | every fixture ran and passed |
| 1 | a fixture failed |
| 2 | at least one was **UNAVAILABLE** (77, or `d3d12-multiqueue`'s older 2 for no device) and none failed |

**A skip is not a pass**, per
[`tests/conformance/README.md`](../../tests/conformance/README.md). Exit 2 is
reported separately from exit 0 so a receipt cannot be read as "all green".

## Receipt

Each run writes `artifacts/m3/<timestamp>-<pid>/` containing:

- `m3.jsonl` — the raw telemetry from every guest run
- `<fixture>.out` — stdout/stderr for each fixture
- `test_dxil_normalize.out` — the native Rust test output
- `build-runner.log` — only if the release runner had to be built

## Verification boundary

On the authoring host **no CrossOver is installed**, so the script's *status
handling* was exercised: every guest fixture reports exit 1 with
`CrossOver not found`, and the receipt and JSONL are written. **The guest
assertions themselves were not executed there.** That is the run this script
exists to make possible on a CrossOver host.
