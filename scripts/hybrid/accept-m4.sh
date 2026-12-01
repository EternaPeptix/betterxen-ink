#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Run the M4 conformance fixtures through `bx-cli run` on a CrossOver host and record
# one line per fixture plus the raw JSONL log — the M4 exit-gate receipt, mirroring
# accept-m3.sh.
#
#   scripts/hybrid/accept-m4.sh <bottle> [d3dmetal|vkd3d]
#
# Exit 0: every fixture ran and passed. 1: a fixture failed. 2: at least one fixture
# reported UNAVAILABLE (exit 77) and nothing failed. UNAVAILABLE is never a pass; see
# tests/conformance/README.md.
#
# The M4 gate is "Synthetic DXR + upscaled 3D scene and scripted GameInput
# conformance tests pass". The fixtures and the status each one uses:
#   test_d3d12_dxr           0 pass / 1 fail   (ray.hit.nonzero is an internal SKIP,
#                                               documented: no precompiled SM 6.5 DXIL)
#   test_d3d12_upscale       0 pass / 1 fail   (low-res render + upscale + readback)
#   test_gameinput_keyboard  0 pass / 1 fail   (keyboard-backed gamepad, v0 blocking)
#   test_gameinput_script    0 pass / 1 fail   (scripted presses; sets its own script)
#   test_veh_continue_asserts 0 pass / 1 fail  (int3 stepping; sets its own flag)
#
# Every fixture self-configures its diagnostic variables (BX_INPUT_SCRIPT,
# BX_CONTINUE_ASSERTS) in main() before the DLLs read them, so the receipt runs the
# default guest environment; nothing is set on the bx-cli invocation.
#
# Needs CrossOver 26.3+ with an existing win11_64 bottle, Rosetta 2, and the shim set
# built by scripts/build-shims.sh. D3DMetal is the only backend with a measured DXR
# path (ID3D12Device5), so it is required.
set -u
BOTTLE=${1:?usage: $0 <bottle> [d3dmetal|vkd3d]}
BACKEND=${2:-d3dmetal}
case $BACKEND in
    d3dmetal) ;;
    vkd3d|*)
        # The DXR path needs ID3D12Device5 from the host; only D3DMetal has a
        # measured one. Refuse anything else rather than write a receipt that
        # cannot evidence the DXR suite.
        echo "FAIL M4 acceptance requires the d3dmetal backend (got '$BACKEND')" >&2
        exit 1
        ;;
esac
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN="$ROOT/build-shims/bin"
[ -d "$BIN" ] || { echo "FAIL no shim set at $BIN; run scripts/build-shims.sh" >&2; exit 1; }

OUT="$ROOT/artifacts/m4/$(date -u +%Y%m%dT%H%M%SZ)-$$"
mkdir -p "$OUT" || exit 1
LOG="$OUT/m4.jsonl"
: >"$LOG"

# A stale runner fails fixtures for the wrong reason: a binary built before a
# launcher change (an env-var override, a staging list) silently tests the old
# behaviour. Rebuild when the runner is missing or older than the launcher sources.
RUST_SOURCES=$(find "$ROOT/launcher" -name '*.rs' -newer "$ROOT/target/release/bx-cli" 2>/dev/null | head -1)
if [ ! -x "$ROOT/target/release/bx-cli" ] || [ -n "$RUST_SOURCES" ]; then
    echo "building the release runner (target/release/bx-cli)"
    (cd "$ROOT" && cargo build --locked --release -p bx-cli) >"$OUT/build-runner.log" 2>&1 ||
        { echo "FAIL build runner; see $OUT/build-runner.log" >&2; exit 1; }
fi
# The same trap for the shim set: a stale build-shims/bin tests the old DLLs.
# Compare the newest built DLL against the newest shim/abi source: testing against
# one representative DLL produced a false warning after a rebuild that did not
# relink it, and could let stale DLLs through.
NEWEST_DLL=$(ls -t "$BIN"/*.dll 2>/dev/null | head -1)
NEWEST_SRC=$(find "$ROOT/shims" "$ROOT/abi" \( -name '*.cpp' -o -name '*.h' -o -name '*.def' \) -newer "$NEWEST_DLL" 2>/dev/null | head -1)
if [ -n "$NEWEST_SRC" ]; then
    echo "note: $NEWEST_SRC is newer than $NEWEST_DLL; run scripts/build-shims.sh first"
fi

failed=0
unavailable=0
ok() { echo "ok   $1"; }
bad() { echo "FAIL $1"; failed=1; }
skip() { echo "UNAVAILABLE $1"; unavailable=1; }

FIXTURES="test_d3d12_dxr test_d3d12_upscale test_gameinput_keyboard \
          test_gameinput_script test_veh_continue_asserts"

for name in $FIXTURES; do
    exe="$BIN/$name.exe"
    if [ ! -f "$exe" ]; then
        bad "$name missing at $exe"
        continue
    fi
    # bx-cli isolates the child environment by default; every M4 fixture
    # self-configures what it needs, so the default guest environment is the
    # configuration this receipt records.
    "$ROOT/target/release/bx-cli" run --bottle "$BOTTLE" --backend "$BACKEND" \
        --shims "$BIN" --log "$LOG" --exe "$exe" >"$OUT/$name.out" 2>&1
    status=$?
    case $status in
        0)   # A fixture may exit 0 while printing its own SKIP (test_d3d12_dxr does,
             # for ray-hit correctness). Surface that on the receipt line so a skip
             # cannot hide behind a plain "ok".
             if grep -q '^SKIP:' "$OUT/$name.out" 2>/dev/null; then
                 ok "$name (0; internal SKIP: $(grep -m1 '^SKIP:' "$OUT/$name.out" | cut -c7-))"
             else
                 ok "$name (0)"
             fi
             ;;
        77)  skip "$name (77: $(grep -m1 '^SKIP:' "$OUT/$name.out" 2>/dev/null || echo 'no SKIP line'))"
             ;;
        *)   bad "$name (exit $status)"
             ;;
    esac
done

echo
echo "receipt: $OUT"
echo "jsonl:   $LOG"
if [ "$failed" -ne 0 ]; then
    exit 1
fi
if [ "$unavailable" -ne 0 ]; then
    echo "note: at least one fixture was UNAVAILABLE; a skip is not a pass."
    exit 2
fi
exit 0
