#!/usr/bin/env bash
# Runs ethrex's deterministic simulator tests (Spawned's `--cfg spawned_sim`)
# twice, in separate processes, and fails if the two runs observed anything
# different. Each run also checks, in-process, that every scenario makes the
# same scheduling decisions and observations twice per seed
# (`sim_tests::same_seed_same_run`).
#
# Usage: ./scripts/sim_tests.sh            (what `make test-sim` and CI run)
#
# Environment: SPAWNED_SIM_SEEDS (seeds per test, default 64 here),
# SPAWNED_SIM_TAPE_DIR (where failing decision tapes go), SIM_TIMEOUT
# (seconds per run, default 600). A failure prints its seed and a replay
# command; see crates/networking/p2p/sim_tests.rs.

set -euo pipefail

export RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target/sim}"
export SPAWNED_SIM_SEEDS="${SPAWNED_SIM_SEEDS:-64}"
timeout_s="${SIM_TIMEOUT:-600}"
out="$CARGO_TARGET_DIR/sim-runs"
mkdir -p "$out"

cargo test --locked -p ethrex-p2p --lib --no-run

for run in 1 2; do
    echo "== simulator run $run"
    timeout "$timeout_s" cargo test --locked -p ethrex-p2p --lib sim_tests:: -- --nocapture \
        2>&1 | tee "$out/run$run.log"
    grep '^sim-fingerprint ' "$out/run$run.log" | sort > "$out/fingerprints$run.txt"
done

if [[ ! -s "$out/fingerprints1.txt" ]]; then
    echo "no sim-fingerprint lines: did the simulator tests run?" >&2
    exit 1
fi
if ! diff -u "$out/fingerprints1.txt" "$out/fingerprints2.txt"; then
    echo "the same seeds observed different things in two processes:" \
        "something these scenarios reach is not deterministic" >&2
    exit 1
fi
echo "two runs, $(wc -l < "$out/fingerprints1.txt") seeded scenario runs, identical fingerprints"
