# D3D12 multi-queue conformance fixture

`tests/conformance/test_d3d12_multiqueue/` builds the original synthetic
x86-64 PE32+ executable `d3d12-multiqueue.exe`. It uses only public D3D12
interfaces and an original shader model 5.0 HLSL kernel; no game assets or
console-specific interfaces are involved.

## Required ordering

The fixture creates **COPY**, **COMPUTE**, and **DIRECT** command queues and
three independent `ID3D12Fence` objects:

1. COPY uploads a deterministic 4x4 RGBA8 texture and signals `upload_fence`.
2. COMPUTE waits on `upload_fence`, dispatches a kernel that swaps the source
   texture's red and blue channels into a UAV, and signals `compute_fence`.
3. DIRECT waits on `compute_fence`, draws the UAV with a full-screen triangle
   into an offscreen render target, copies that target to a READBACK buffer,
   and signals `direct_fence`. There is no swapchain or `Present`.

The CPU waits for `direct_fence`, then compares all 16 texels byte-for-byte
with an independently derived pattern. The source and expected formulas are
written separately in the test; neither comes from a shim.

## Negative control

Run the same executable with `--omit-compute-wait`. This removes only
COMPUTE's GPU wait on `upload_fence`. The control **passes only if the
readback differs from the expected image**. A matching image fails the
control, which prevents a no-op fence implementation from satisfying the
suite. The normal ordered run instead requires an exact match.

The control is a scheduling tripwire, not a portable assertion about a
particular stale texel. Its result must be recorded separately from the
ordered run.

Two limits to keep in mind. First, the control detects a **lost wait**, not a
fence bug in general: DIRECT still waits on `compute_fence` and the CPU still
waits on `direct_fence`, so a backend that ignored every cross-queue wait but
serialised the queues anyway would pass the ordered run byte-exactly. Second,
this fixture links `d3d12.dll` directly, not `d3d12_xs.dll`, so it exercises
D3DMetal/Wine queue ordering rather than BetterXen's queue proxy.


## Commands and exit status

```sh
scripts/build-shims.sh
# In a CrossOver 26.3 + Rosetta 2 environment with a D3D12 device:
d3d12-multiqueue.exe
d3d12-multiqueue.exe --omit-compute-wait
```

Exit 0 means the selected mode's gates passed. Exit 1 is a verification
failure, exit **77** means no D3D12 device was available (the fixture prints
a `SKIP: <reason>` line, per the protocol in
[`tests/conformance/README.md`](../../tests/conformance/README.md) — a skip is
neither a pass nor a failure), and exit 3 is an API or
command-line error. The fixture prints individual `gate ... pass|FAIL` lines.

## Verification boundary

The fixture was cross-compiled by `scripts/build-shims.sh` on the authoring
host. **It was not run live**: CrossOver is not installed on that host. Both
the ordered byte-exact result and the missing-wait control still require
execution on a CrossOver + D3D12 host. No Xbox hardware or commercial-title
compatibility claim is made.
