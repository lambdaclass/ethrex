#!/usr/bin/env bash
set -euo pipefail
out=${LAB_RESULTS:?}
GIGAGAS_FOLDED="$out/raw.folded" "$@" > "$out/sampled.json"
python3 "$(dirname "$0")/fold.py" "$out/raw.folded" "$out"
flamegraph.pl "$out/cpu.folded" > "$out/cpu.svg"
