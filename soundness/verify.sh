#!/usr/bin/env bash
set -euo pipefail

MODE="${1:---fast}"
ROOT_DIR="$(git rev-parse --show-toplevel)"
SOUNDNESS_DIR="$ROOT_DIR/soundness"

tree_changes() {
    git -C "$ROOT_DIR" status --porcelain --untracked-files=all
}

if [ "$MODE" = "--full" ]; then
    entry_changes="$(tree_changes)"
    if [ -n "$entry_changes" ]; then
        printf 'ERROR: --full requires a clean git working tree at entry:\n%s\n' "$entry_changes" >&2
        exit 1
    fi
    HEAD_AT_ENTRY="$(git -C "$ROOT_DIR" rev-parse HEAD)"
fi

echo "==> [1/4] Drift guard: verifying invariants.toml test registry"
python3 - "$SOUNDNESS_DIR/invariants.toml" "$SOUNDNESS_DIR/tests/keccakf1600_invariants.rs" <<'PY'
import re, sys, tomllib
from pathlib import Path

reg = tomllib.loads(Path(sys.argv[1]).read_text())
src = Path(sys.argv[2]).read_text().splitlines()

invariants = reg.get("invariant", [])
assert invariants, "No invariants registered in invariants.toml"

for inv in invariants:
    name = inv["test"]
    pat = re.compile(rf"^\s*fn\s+{re.escape(name)}\s*\(")
    idx = next((i for i, line in enumerate(src) if pat.match(line)), None)
    assert idx is not None, f"Registered test {name} not found in {sys.argv[2]}"
    # Scan upward past blank lines, comments, and attributes to catch #[ignore] / #[cfg]
    j = idx - 1
    has_test = False
    while j >= 0:
        s = src[j].strip()
        if not s or s.startswith("//"):
            j -= 1
            continue
        if s.startswith("#["):
            if "ignore" in s or "cfg(" in s:
                raise SystemExit(f"ERROR: registered test {name} has forbidden attribute: {s}")
            if s == "#[test]":
                has_test = True
            j -= 1
            continue
        break
    assert has_test, f"Registered test {name} is missing #[test]"
print(f"DRIFT_GUARD_OK: {len(invariants)} invariants verified")
PY

echo "==> [2/4] Running every registered invariant test with --exact"
TESTS="$(python3 - "$SOUNDNESS_DIR/invariants.toml" <<'PY'
import sys, tomllib
from pathlib import Path
reg = tomllib.loads(Path(sys.argv[1]).read_text())
for inv in reg["invariant"]:
    print(inv["test"])
PY
)"
EXPECTED_COUNT=0
while IFS= read -r t; do
    [ -z "$t" ] && continue
    EXPECTED_COUNT=$((EXPECTED_COUNT + 1))
    set +e
    out="$(cargo test --manifest-path "$SOUNDNESS_DIR/Cargo.toml" --test keccakf1600_invariants -- --exact "$t" 2>&1)"
    rc=$?
    set -e
    if [ "$rc" -ne 0 ] || ! printf '%s\n' "$out" | grep -q "1 passed; 0 failed; 0 ignored"; then
        printf 'ERROR: exact test %s did not execute and pass (rc=%d):\n%s\n' "$t" "$rc" "$out" >&2
        exit 1
    fi
done <<< "$TESTS"
if [ "$MODE" = "--full" ]; then
    NOTCO_TARGET="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-soundness-notco-XXXXXX")"
    trap 'rm -rf "$NOTCO_TARGET"' EXIT
    while IFS= read -r t; do
        [ -z "$t" ] && continue
        set +e
        out="$(CARGO_TARGET_DIR="$NOTCO_TARGET" cargo test --manifest-path "$SOUNDNESS_DIR/Cargo.toml" --no-default-features --test keccakf1600_invariants -- --exact "$t" 2>&1)"
        rc=$?
        set -e
        if [ "$rc" -ne 0 ] || ! printf '%s\n' "$out" | grep -q "1 passed; 0 failed; 0 ignored"; then
            printf 'ERROR: non-TCO exact test %s did not execute and pass (rc=%d):\n%s\n' "$t" "$rc" "$out" >&2
            exit 1
        fi
    done <<< "$TESTS"
    rm -rf "$NOTCO_TARGET"
    echo "EXACT_INVARIANTS_OK: $EXPECTED_COUNT/$EXPECTED_COUNT passed (both TCO and non-TCO)"
else
    echo "EXACT_INVARIANTS_OK: $EXPECTED_COUNT/$EXPECTED_COUNT passed (TCO)"
fi

echo "==> [3/4] Running EthLib 4-way oracle"
ETHLIB_PY="${ETHLIB_PYTHON_BIN:-}"
if [ -z "$ETHLIB_PY" ]; then
    for candidate in \
        "${ETHLIB_DIR:-}/bindings/python/.venv/bin/python3" \
        "${ETHLIB_DIR:-}/.venv/bin/python3" \
        "$ROOT_DIR/../EthLib/.venv/bin/python3" \
        "$ROOT_DIR/../../EthLib/.venv/bin/python3"; do
        if [ -x "$candidate" ]; then
            ETHLIB_PY="$candidate"
            break
        fi
    done
fi
if [ -n "$ETHLIB_PY" ] && [ -x "$ETHLIB_PY" ]; then
    if [ "$MODE" = "--full" ]; then
        "$ETHLIB_PY" "$SOUNDNESS_DIR/ethlib_oracle.py" --strict
    else
        "$ETHLIB_PY" "$SOUNDNESS_DIR/ethlib_oracle.py"
    fi
else
    if [ "$MODE" = "--full" ]; then
        python3 "$SOUNDNESS_DIR/ethlib_oracle.py" --strict
    else
        python3 "$SOUNDNESS_DIR/ethlib_oracle.py"
    fi
fi

if [ "$MODE" = "--full" ]; then
    echo "==> [4/4] Running deterministic planted-bug kill matrix"
    "$SOUNDNESS_DIR/planted/run.sh"

    HEAD_AT_EXIT="$(git -C "$ROOT_DIR" rev-parse HEAD)"
    if [ "$HEAD_AT_EXIT" != "$HEAD_AT_ENTRY" ]; then
        printf 'ERROR: HEAD changed during --full run (%s -> %s)\n' "$HEAD_AT_ENTRY" "$HEAD_AT_EXIT" >&2
        exit 1
    fi
    exit_changes="$(tree_changes)"
    if [ -n "$exit_changes" ]; then
        printf 'ERROR: working tree became dirty during --full run:\n%s\n' "$exit_changes" >&2
        exit 1
    fi
    echo "SOUNDNESS_FULL_OK: commit $HEAD_AT_EXIT clean and verified"
else
    echo "==> [4/4] Skipping planted-bug matrix in --fast mode (run --full for complete proof)"
fi
