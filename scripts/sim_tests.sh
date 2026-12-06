#!/usr/bin/env bash
# Runs ethrex's deterministic simulator tests (Spawned's `--cfg spawned_sim`)
# twice, in separate processes, and fails if the two runs observed anything
# different. Each run also checks, in-process, that every scenario makes the
# same scheduling decisions and observations twice per seed
# (`sim_tests::same_seed_same_run`).
#
# Two kinds of lines are compared across the processes:
#   sim-fingerprint <test> seed=<n> <digest>   one per seeded test run:
#       what the scenario observed (messages per connection, outcomes, ...)
#   sim-tape <scenario> seed=<n> <tape> <obs>  one per scenario and seed from
#       same_seed_same_run: digests of the decision tape and the observations
# Each test and scenario must print exactly one line for every seed in
# 0..SPAWNED_SIM_SEEDS, so a test that stops reporting fails the job.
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

# Tests that print a sim-fingerprint line per seed, and scenarios that
# same_seed_same_run prints a sim-tape line for per seed.
fingerprinted=(tx_broadcast_during_churn peer_leases_under_contention_and_churn)
taped=(broadcast_during_churn leases_under_churn)

# Fails unless `file` has exactly one `kind name seed=n` line for each name
# and each seed in 0..SPAWNED_SIM_SEEDS, and no other lines.
check_counts() {
    local file=$1 kind=$2
    shift 2
    local expected
    expected=$(for name in "$@"; do
        for ((seed = 0; seed < SPAWNED_SIM_SEEDS; seed++)); do
            echo "$kind $name seed=$seed"
        done
    done | sort)
    local actual
    actual=$(grep "^$kind " "$file" | cut -d' ' -f1-3 | sort)
    if [[ "$expected" != "$actual" ]]; then
        echo "$file: expected one '$kind' line per test and seed:" >&2
        diff <(echo "$expected") <(echo "$actual") >&2 || true
        exit 1
    fi
}

cargo test --locked -p ethrex-p2p --lib --no-run

for run in 1 2; do
    echo "== simulator run $run"
    timeout "$timeout_s" cargo test --locked -p ethrex-p2p --lib sim_tests:: -- --nocapture \
        2>&1 | tee "$out/run$run.log"
    grep -E '^sim-(fingerprint|tape) ' "$out/run$run.log" | sort > "$out/fingerprints$run.txt"
    check_counts "$out/fingerprints$run.txt" sim-fingerprint "${fingerprinted[@]}"
    check_counts "$out/fingerprints$run.txt" sim-tape "${taped[@]}"
done

if ! diff -u "$out/fingerprints1.txt" "$out/fingerprints2.txt"; then
    echo "the same seeds observed different things in two processes:" \
        "something these scenarios reach is not deterministic" >&2
    exit 1
fi
echo "two runs, $(wc -l < "$out/fingerprints1.txt") seeded scenario runs, identical fingerprints and tapes"
