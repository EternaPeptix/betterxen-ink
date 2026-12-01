#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Run the M5 conformance fixtures through `bx-cli run` on a CrossOver host and record
# one line per fixture plus the raw JSONL log — the M5 exit-gate receipt, mirroring
# accept-m4.sh.
#
#   scripts/hybrid/accept-m5.sh <bottle> [d3dmetal|vkd3d]
#
# Exit 0: every fixture ran and passed. 1: a fixture failed. 2: at least one fixture
# reported UNAVAILABLE (exit 77, or a fixture that is not built) and nothing failed.
# UNAVAILABLE is never a pass; see tests/conformance/README.md.
#
# The M5 gate is the soak lane plus the runtime/storage/audio fixtures:
#   test_m5_soak              0 pass / 1 fail / 77 no subsystem available
#                             (bounded mixed workload; run here with `-- --seconds 30`)
#   test_xgameruntime_saves   0 pass / 1 fail   (offline XGameSave + XPackage)
#   test_acphal_default_heap  0 pass / 1 fail   (AcpHal default audio heap)
#   test_audio_input          0 pass / 1 fail   (XAPU/XDSP command rings, no DSP)
#   test_audio_playback       0 pass / 1 fail   (only when the audio lane has built it;
#                             otherwise the receipt records UNAVAILABLE, not a failure)
#
# `test_m5_soak` is the only fixture given arguments: `-- --seconds 30` keeps the
# receipt bounded. The fixture also accepts longer runs, e.g. `-- --seconds 7200`;
# this harness deliberately does not do that, so its receipt is a bounded run.
#
# Needs CrossOver 26.3+ with an existing win11_64 bottle, Rosetta 2, and the shim set
# built by scripts/build-shims.sh. D3DMetal is the only backend whose D3D12 device and
# DirectStorage path this receipt has measured, so it is required.
#
# BX_CLI overrides the runner path (useful when this script runs from a worktree whose
# `target/release` is not built); it defaults to this checkout's release runner.
set -u
BOTTLE=${1:?usage: $0 <bottle> [d3dmetal|vkd3d]}
BACKEND=${2:-d3dmetal}
case $BACKEND in
    d3dmetal) ;;
    vkd3d|*)
        # The soak fixture needs a D3D12 device and a DirectStorage factory from the
        # host; only D3DMetal has a measured one. Refuse anything else rather than
        # write a receipt that cannot evidence the M5 lane.
        echo "FAIL M5 acceptance requires the d3dmetal backend (got '$BACKEND')" >&2
        exit 1
        ;;
esac
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN="$ROOT/build-shims/bin"
[ -d "$BIN" ] || { echo "FAIL no shim set at $BIN; run scripts/build-shims.sh" >&2; exit 1; }

BX_CLI=${BX_CLI:-$ROOT/target/release/bx-cli}
OUT="$ROOT/artifacts/m5/$(date -u +%Y%m%dT%H%M%SZ)-$$"
mkdir -p "$OUT" || exit 1
LOG="$OUT/m5.jsonl"
: >"$LOG"

# A stale runner fails fixtures for the wrong reason: a binary built before a
# launcher change (an env-var override, a staging list) silently tests the old
# behaviour.
STALE=$(find "$ROOT/launcher" -name '*.rs' -newer "$BX_CLI" 2>/dev/null | head -1)
if [ ! -x "$BX_CLI" ] || [ -n "$STALE" ]; then
    echo "building the release runner ($BX_CLI)"
    (cd "$ROOT" && cargo build --locked --release -p bx-cli) >"$OUT/build-runner.log" 2>&1 ||
        { echo "FAIL build runner; see $OUT/build-runner.log" >&2; exit 1; }
fi
# Compare every built DLL against the newest shim/abi source: testing against one
# representative DLL produced a false warning after a rebuild that did not relink
# it (the M5 reviewer hit exactly that), and could let stale DLLs through.
STALE_SHIM=$(find "$ROOT/shims" "$ROOT/abi" -newer "$BIN" -name '*.cpp' -o -newer "$BIN" -name '*.h' -o -newer "$BIN" -name '*.def' 2>/dev/null | head -1)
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

FIXTURES="test_m5_soak test_xgameruntime_saves test_acphal_default_heap test_audio_input"

run_fixture() {
    name=$1
    shift
    exe="$BIN/$name.exe"
    if [ ! -f "$exe" ]; then
        bad "$name missing at $exe"
        return
    fi
    # The M5 runtime/acphal/audio fixtures assert on INFO-level JSONL records
    # (`shape_contexts_allocated`, `default_heap_created`, XPackage progress), and the
    # default level is WARN, so the receipt requests info explicitly — the same
    # requirement test_shader_gate documents. bx-cli passes BX_LOG_LEVEL to the guest.
    BX_LOG_LEVEL=info "$BX_CLI" run --bottle "$BOTTLE" --backend "$BACKEND" --shims "$BIN" \
        --log "$LOG" --exe "$exe" "$@" >"$OUT/$name.out" 2>&1
    status=$?
    case $status in
        0)   # A fixture may exit 0 while printing its own SKIP, meaning a subsystem
             # did not run (test_m5_soak does when one is unavailable). That is
             # UNAVAILABLE, not a pass: the receipt must not read "5 ok" while
             # something is missing.
             if grep -q '^SKIP:' "$OUT/$name.out" 2>/dev/null; then
                 skip "$name (0; internal SKIP: $(grep -m1 '^SKIP:' "$OUT/$name.out" | cut -c7-))"
             else
                 ok "$name (0)"
             fi
             ;;
        77)  skip "$name (77: $(grep -m1 '^SKIP:' "$OUT/$name.out" 2>/dev/null || echo 'no SKIP line'))"
             ;;
        *)   bad "$name (exit $status)"
             ;;
    esac
    # The soak line carries the measured iteration count and working-set range; keep it
    # on the receipt next to the ok/FAIL decision.
    if [ "$name" = test_m5_soak ]; then
        grep -E '^(PASS|FAIL) test_m5_soak ' "$OUT/$name.out" 2>/dev/null | sed 's/^/     /'
    fi
}

for name in $FIXTURES; do
    if [ "$name" = test_m5_soak ]; then
        run_fixture "$name" -- --seconds 30
    else
        run_fixture "$name"
    fi
done

# The audio playback fixture belongs to the audio lane, which is still in flight. A
# missing fixture is UNAVAILABLE, not a failure: it is recorded explicitly so nobody
# reads the four-fixture receipt as covering playback.
if [ -f "$BIN/test_audio_playback.exe" ]; then
    run_fixture test_audio_playback
else
    skip "test_audio_playback (not built yet; audio lane in flight)"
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
