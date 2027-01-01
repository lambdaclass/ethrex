#!/usr/bin/env bash
# Run from the repository root in the locked perf shell.
set -euo pipefail
out=${LAB_RESULTS:?set LAB_RESULTS to an empty output directory}
mkdir -p "$out"
d=tooling/gigagas-bench/perf
bin=${CARGO_TARGET_DIR:-target}/release/ethrex-gigagas-bench
args=(--workload "${WORKLOAD:-mixed-defi}" --blocks "${BLOCKS:-100}" --warmup-blocks 5
      --txs-per-block "${TXS:-1024}" --seed 2026 --threads "${THREADS:-16}" --json)
{
    git rev-parse HEAD
    git status --short
    rustc -Vv
    printf '%q ' "${args[@]}"
    echo
    cargo tree --locked -p ethrex-gigagas-bench --features ethrexdb -e normal --prefix none
} > "$out/build.txt"
grep -q '^ethrexdb ' "$out/build.txt"
if grep -Eq '^(librocksdb-sys|rocksdb) ' "$out/build.txt"; then exit 1; fi
build() {
    cargo build --locked --release -p ethrex-gigagas-bench --features "$1"
    sha256sum "$bin" >> "$out/binaries.sha256"
}
run() {
    "$bin" "${args[@]}" > "$out/$1.json"
    python3 "$d/report.py" "$out/$1.json" | tee "$out/$1-summary.json"
}
build ethrexdb
run throughput
if [[ ${SAMPLE:-0} == 1 ]]; then
    cargo --config 'target.x86_64-unknown-linux-gnu.rustflags=["-Cforce-frame-pointers=yes"]' build --locked --release -p ethrex-gigagas-bench --features cpu-profile
    bash "$d/sample.sh" "$bin" "${args[@]}"
fi
build bench-profile
run phases
