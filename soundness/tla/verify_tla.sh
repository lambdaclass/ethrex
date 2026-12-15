#!/usr/bin/env bash
set -euo pipefail

# Verify all TLA+ specifications under soundness/tla/:
#   1. Run the Rust exhaustive BFS model checker & trace validator (always runs;
#      asserts exact executed test count `7 passed; 0 failed; 0 ignored;`).
#   2. Run real TLC via the shared trusted launcher `run_tlc.sh` (deadlock +
#      temporal liveness enabled) and assert exact TLC <-> Rust distinct-state
#      parity plus expected TLC generated-state count against `soundness/tla/src/lib.rs`.
#
# Set REQUIRE_TLC=1 to fail closed if no TLC binary / TLA2TOOLS_JAR is found.
# Invalid explicit TLC_BIN / TLA2TOOLS_JAR ALWAYS fails hard regardless of REQUIRE_TLC.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
SOUNDNESS_DIR="$(cd "$SCRIPT_DIR/.." && pwd -P)"
RUN_TLC="$SCRIPT_DIR/run_tlc.sh"
REQUIRE_TLC="${REQUIRE_TLC:-0}"

LOG_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-tla-verify.XXXXXX")"
LOG_DIR_ABS="$(cd "$LOG_DIR" && pwd -P)"
trap 'rm -rf "$LOG_DIR_ABS"' EXIT

echo "=== [1/2] Running Rust TLA+ BFS Model Checker & Trace Validator ==="
rust_log="$LOG_DIR_ABS/rust-tla.log"
cargo test --locked --manifest-path "$SOUNDNESS_DIR/Cargo.toml" -p ethrex-soundness-tla --lib | tee "$rust_log"
if ! grep -Fq "test result: ok. 7 passed; 0 failed; 0 ignored;" "$rust_log"; then
    echo "ERROR: expected exact Rust TLA+ test count (7 passed; 0 failed; 0 ignored;)!" >&2
    exit 1
fi
for req_test in \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "tests::trace_validation_engine_api_and_reorg_coherence_exercises_all_actions" \
    "tests::invariant_checker_kills_planted_safety_violations" \
    "tests::regression_p0_c7_unpruned_recovery_fails_via_fcu_3" \
    "tests::regression_p0_c8_nested_overlay_abort_preserves_head_readability" \
    "tests::regression_p0_c9_post_abort_commit_clears_stale_marker" \
    "tests::regression_p0_c10_deep_reorg_marker_pins_flushed_upto_floor"; do
    if ! grep -Fq "test ${req_test} ... ok" "$rust_log"; then
        echo "ERROR: required Rust TLA+ test did NOT run and pass: ${req_test}" >&2
        exit 1
    fi
done

echo ""
echo "=== [2/2] Running real TLA+ TLC (deadlock & temporal liveness checking enabled) ==="
set +e
bash "$RUN_TLC" --probe >/dev/null
PROBE_RC=$?
set -e

if [[ "$PROBE_RC" -eq 2 ]]; then
    echo "ERROR: Invalid explicit TLC configuration (TLC_BIN / TLA2TOOLS_JAR)." >&2
    exit 2
elif [[ "$PROBE_RC" -ne 0 ]]; then
    if [[ "$REQUIRE_TLC" == "1" ]]; then
        echo "ERROR: REQUIRE_TLC=1 but no TLC installation was found." >&2
        echo "Install TLA+ tools (tlc on PATH) or set TLC_BIN / TLA2TOOLS_JAR." >&2
        exit 1
    fi
    echo "SKIP: Real TLC not found (set TLC_BIN or TLA2TOOLS_JAR, or REQUIRE_TLC=1 to fail closed)."
    echo "Rust exhaustive BFS & trace validation passed above."
    exit 0
fi

extract_rust_const() {
    local name="$1"
    local matches
    matches="$(grep -E "pub const ${name}: usize = [0-9_]+;" "$SCRIPT_DIR/src/lib.rs" || true)"
    local count
    count="$(printf '%s\n' "$matches" | grep -c . || true)"
    if [[ "$count" -ne 1 ]]; then
        echo "ERROR: expected exactly 1 definition of ${name} in soundness/tla/src/lib.rs, found ${count}" >&2
        exit 1
    fi
    printf '%s\n' "$matches" | sed -E 's/.*= ([0-9_]+);/\1/' | tr -d '_'
}

EXPECTED_DISTINCT="$(extract_rust_const EXPECTED_TLC_DISTINCT_STATES)"
EXPECTED_GENERATED="$(extract_rust_const EXPECTED_TLC_GENERATED_STATES)"
EXPECTED_DIAMETER="$(extract_rust_const EXPECTED_BFS_DIAMETER)"

FOUND_PRIMARY=0
for tla in "$SCRIPT_DIR"/*.tla; do
    [[ -f "$tla" ]] || continue
    base="$(basename "$tla" .tla)"
    cfg="$SCRIPT_DIR/${base}.cfg"
    if [[ ! -f "$cfg" ]]; then
        echo "ERROR: missing .cfg for $tla" >&2
        exit 1
    fi
    if [[ "$base" != "EngineApiAndReorgCoherence" ]]; then
        echo "ERROR: unregistered TLA+ spec $tla (add explicit cardinality parity lock in verify_tla.sh!)" >&2
        exit 1
    fi
    FOUND_PRIMARY=1
    echo "--- TLC: ${base}.tla (${base}.cfg) ---"
    tlc_log="$LOG_DIR_ABS/${base}.log"
    bash "$RUN_TLC" "$tla" "$cfg" | tee "$tlc_log"

    if ! grep -Fq "Model checking completed. No error has been found." "$tlc_log"; then
        echo "ERROR: TLC output missing completion banner \`Model checking completed. No error has been found.\`!" >&2
        exit 1
    fi
    tlc_distinct="$(sed -nE 's/^([0-9]+) states generated, ([0-9]+) distinct states found, 0 states left on queue\.$/\2/p' "$tlc_log" | tail -n 1)"
    tlc_generated="$(sed -nE 's/^([0-9]+) states generated, ([0-9]+) distinct states found, 0 states left on queue\.$/\1/p' "$tlc_log" | tail -n 1)"
    tlc_depth="$(sed -nE 's/^The depth of the complete state graph search is ([0-9]+)\.$/\1/p' "$tlc_log" | tail -n 1)"
    if [[ -z "$tlc_distinct" || -z "$tlc_generated" || -z "$tlc_depth" ]]; then
        echo "ERROR: failed to parse anchored TLC summary or depth from TLC output!" >&2
        exit 1
    fi
    if [[ "$tlc_distinct" != "$EXPECTED_DISTINCT" ]]; then
        echo "ERROR: TLC distinct states ($tlc_distinct) != Rust BFS EXPECTED_TLC_DISTINCT_STATES ($EXPECTED_DISTINCT)!" >&2
        exit 1
    fi
    if [[ "$tlc_generated" != "$EXPECTED_GENERATED" ]]; then
        echo "ERROR: TLC generated states ($tlc_generated) != Rust BFS EXPECTED_TLC_GENERATED_STATES ($EXPECTED_GENERATED)!" >&2
        exit 1
    fi
    if (( tlc_depth < EXPECTED_DIAMETER )); then
        echo "ERROR: TLC graph depth ($tlc_depth) < Rust BFS EXPECTED_BFS_DIAMETER ($EXPECTED_DIAMETER)!" >&2
        exit 1
    fi
    echo "VERIFIED EXACT TLC <-> RUST DISTINCT-STATE PARITY (${tlc_distinct} distinct states) + EXPECTED TLC GENERATED (${tlc_generated}) + DEPTH (${tlc_depth} >= BFS diameter ${EXPECTED_DIAMETER})"
done

if [[ "$FOUND_PRIMARY" -ne 1 ]]; then
    echo "ERROR: required spec EngineApiAndReorgCoherence.tla not found in $SCRIPT_DIR" >&2
    exit 1
fi

echo "ALL TLA+ TLC MODELS PASSED!"
