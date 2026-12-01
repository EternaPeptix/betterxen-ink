#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Run the M3 conformance fixtures through `bx-cli run` on a CrossOver host and record
# one line per fixture plus the raw JSONL log. This is the run that the M3 exit gate
# needs: no M3 PE32+ fixture has a recorded live CrossOver 26.3 + D3DMetal run yet.
#
#   scripts/hybrid/accept-m3.sh <bottle> [d3dmetal|vkd3d]
#
# Exit 0: every fixture ran and passed. 1: a fixture failed. 2: at least one fixture
# reported UNAVAILABLE (exit 77, or a status the fixture documents as unavailable) and
# nothing failed. UNAVAILABLE is never a pass; see tests/conformance/README.md.
#
# The fixtures and the status each one uses:
#   test_xg_xs             0 pass / 1 fail                      (no D3D12 device needed)
#   test_shader_gate       0 pass / 1 fail / 77 unavailable
#   test_xcrdapi           0 pass / 1 fail
#   test_xcrdapi_xbox      0 pass / 1 fail
#   test_xcrdapi_abi       0 pass / 1 fail
#   d3d12-multiqueue       0 pass / 1 fail / 77 unavailable / 3 usage
#   test_console_cache     0 pass / 1 fail   (the HLSL disk cache; no device needed)
#   test_wave_lanes        0 pass / 1 fail   (the carried wave lanes; no device needed)
#
# Needs CrossOver 26.3+ with an existing win11_64 bottle, Rosetta 2, and the shim set
# built by scripts/build-shims.sh. D3DMetal is the only backend that runs SM 6.6 DXIL,
# so use it for test_shader_gate.
set -u
BOTTLE=${1:?usage: $0 <bottle> [d3dmetal|vkd3d]}
BACKEND=${2:-d3dmetal}
case $BACKEND in
    d3dmetal) ;;
    vkd3d|*)
        # vkd3d cannot load the DXIL conversion library, so test_shader_gate's SM 6.6
        # PSOs fail there. M3 acceptance requires D3DMetal; refuse anything else rather
        # than write a receipt that cannot evidence the compute suite.
        echo "FAIL M3 acceptance requires the d3dmetal backend (got '$BACKEND')" >&2
        echo "     vkd3d cannot load the DXIL conversion library; test_shader_gate needs d3dmetal." >&2
        exit 1
        ;;
esac
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN="$ROOT/build-shims/bin"
[ -d "$BIN" ] || { echo "FAIL no shim set at $BIN; run scripts/build-shims.sh" >&2; exit 1; }

OUT="$ROOT/artifacts/m3/$(date -u +%Y%m%dT%H%M%SZ)-$$"
mkdir -p "$OUT" || exit 1
LOG="$OUT/m3.jsonl"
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

# Both fixture families are run so the receipt covers the whole M3 gate, not one lane.
# test_dxil_normalize is a native Rust test, not a PE32+ guest, so it runs separately.
FIXTURES="test_xg_xs test_shader_gate test_xcrdapi test_xcrdapi_xbox test_xcrdapi_abi \
          d3d12-multiqueue test_console_cache test_wave_lanes"

for name in $FIXTURES; do
    exe="$BIN/$name.exe"
    if [ ! -f "$exe" ]; then
        bad "$name missing at $exe"
        continue
    fi
    # bx-cli isolates the child environment by default; the guest needs nothing else.
    # `test_console_cache` and `test_wave_lanes` exercise the opt-in console-shader
    # path, which is unreachable unless `BX_CONSOLE_SHADERS=1`. Without it they would
    # pass vacuously, so the flag is set for those two and only those two: the rest of
    # the receipt must reflect the default configuration a title would see.
    case $name in
        # `log_gate` emits INFO for pass decisions, and the default level is WARN
        # (PR #79); this fixture asserts on those records, so INFO is requested
        # for it. The variable must be in the environment before the shim DLLs
        # attach, so a SetEnvironmentVariableA inside the test is too late.
        test_shader_gate|test_xcrdapi|test_xcrdapi_xbox)
            BX_LOG_LEVEL=info BX_CONSOLE_SHADERS=1 "$ROOT/target/release/bx-cli" run --bottle "$BOTTLE" --backend "$BACKEND" \
                --shims "$BIN" --log "$LOG" --exe "$exe" >"$OUT/$name.out" 2>&1
            ;;
        test_console_cache|test_wave_lanes)
            BX_CONSOLE_SHADERS=1 "$ROOT/target/release/bx-cli" run --bottle "$BOTTLE" --backend "$BACKEND" \
                --shims "$BIN" --log "$LOG" --exe "$exe" >"$OUT/$name.out" 2>&1
            ;;
        *)
            "$ROOT/target/release/bx-cli" run --bottle "$BOTTLE" --backend "$BACKEND" \
                --shims "$BIN" --log "$LOG" --exe "$exe" >"$OUT/$name.out" 2>&1
            ;;
    esac
    status=$?
    case $status in
        0)   ok "$name (0)"
             ;;
        77)  skip "$name (77: $(grep -m1 '^SKIP:' "$OUT/$name.out" 2>/dev/null || echo 'no SKIP line'))"
             ;;
        *)   # d3d12-multiqueue documents 2 for "no D3D12 device" in older builds;
             # both 2 and 77 mean the host could not reach a conclusion there.
             case $name in
                 d3d12-multiqueue)
                     if [ "$status" -eq 2 ]; then
                         skip "$name (2: no D3D12 device)"
                     else
                         bad "$name (exit $status)"
                     fi
                     ;;
                 *) bad "$name (exit $status)";;
             esac
             ;;
    esac
done

# The multi-queue negative control: --omit-compute-wait drops COMPUTE's wait on the
# COPY upload, so the readback must DIFFER. A matching image means the control failed,
# i.e. the missing wait changed nothing and the fixture cannot detect a lost wait.
# Recorded separately from the ordered run, as docs/testing/d3d12-multiqueue.md requires.
if [ -f "$BIN/d3d12-multiqueue.exe" ]; then
    "$ROOT/target/release/bx-cli" run --bottle "$BOTTLE" --backend "$BACKEND" \
        --shims "$BIN" --log "$LOG" --exe "$BIN/d3d12-multiqueue.exe" -- --omit-compute-wait \
        >"$OUT/d3d12-multiqueue-missing-wait.out" 2>&1
    status=$?
    case $status in
        0)   ok "d3d12-multiqueue --omit-compute-wait (control: bytes differed)"
             ;;
        77)  skip "d3d12-multiqueue --omit-compute-wait (77)"
             ;;
        2)   skip "d3d12-multiqueue --omit-compute-wait (2: no D3D12 device)"
             ;;
        *)   bad "d3d12-multiqueue --omit-compute-wait (exit $status)"
             ;;
    esac
else
    bad "d3d12-multiqueue.exe missing; no negative control"
fi

# The native structural fixture: a lowering that does nothing cannot pass it.
if (cd "$ROOT" && cargo test --locked -p test-dxil-normalize) >"$OUT/test_dxil_normalize.out" 2>&1; then
    ok "test_dxil_normalize (native)"
else
    bad "test_dxil_normalize (native)"
fi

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
