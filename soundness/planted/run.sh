#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(git rev-parse --show-toplevel)"
SOUNDNESS_DIR="$ROOT_DIR/soundness"
PATCH_DIR="$SOUNDNESS_DIR/planted/patches"
HEAD_SHA="$(git -C "$ROOT_DIR" rev-parse HEAD)"
WT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-planted-XXXXXX")"
MUTANT_TARGET_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-planted-target-XXXXXX")"

cleanup() {
    git -C "$ROOT_DIR" worktree remove --force "$WT_DIR" >/dev/null 2>&1 || rm -rf "$WT_DIR"
    rm -rf "$MUTANT_TARGET_DIR"
}
trap cleanup EXIT

# Verify exact 1-to-1 bijection (with no duplicate patches or detectors) between invariants.toml
# and planted/patches/*.patch before running.
python3 - "$SOUNDNESS_DIR/invariants.toml" "$PATCH_DIR" <<'PY'
import sys, tomllib
from pathlib import Path

reg = tomllib.loads(Path(sys.argv[1]).read_text())
patch_dir = Path(sys.argv[2])
expected = {}
seen_tests = set()
for inv in reg.get("invariant", []):
    patch_name = inv["planted_patch"]
    test_name = inv["test"]
    if patch_name in expected:
        raise SystemExit(f"ERROR: duplicate planted_patch in invariants.toml: {patch_name}")
    if test_name in seen_tests:
        raise SystemExit(f"ERROR: duplicate invariant test in invariants.toml: {test_name}")
    seen_tests.add(test_name)
    expected[patch_name] = test_name

actual = {}
actual_tests = set()
for p in sorted(patch_dir.glob("*.patch")):
    expect_line = next((l[len("# Expect: "):].strip() for l in p.read_text().splitlines() if l.startswith("# Expect: ")), None)
    if not expect_line:
        raise SystemExit(f"ERROR: patch {p.name} missing '# Expect: <test>' header")
    if expect_line in actual_tests:
        raise SystemExit(f"ERROR: duplicate '# Expect:' detector across patches: {expect_line}")
    actual_tests.add(expect_line)
    actual[p.name] = expect_line

if expected != actual:
    raise SystemExit(f"ERROR: invariants.toml vs planted/patches mismatch:\n  expected={expected}\n  actual={actual}")
PY

git -C "$ROOT_DIR" worktree add --detach "$WT_DIR" "$HEAD_SHA" >/dev/null 2>&1

# Keep planted builds strictly isolated from soundness/target so mutant binaries never leak.
export CARGO_TARGET_DIR="$MUTANT_TARGET_DIR"

FILTER="${1:-}"
TOTAL=0
KILLED=0

for patch in "$PATCH_DIR"/*.patch; do
    [ -f "$patch" ] || continue
    base="$(basename "$patch")"
    if [ -n "$FILTER" ] && [ "$base" != "$FILTER" ]; then
        continue
    fi
    TOTAL=$((TOTAL + 1))

    expect_test="$(sed -n 's/^# Expect: //p' "$patch" | head -n 1)"
    if [ -z "$expect_test" ]; then
        printf 'ERROR: patch %s missing "# Expect: <test_name>" header\n' "$base" >&2
        exit 1
    fi

    git -C "$WT_DIR" reset --hard "$HEAD_SHA" >/dev/null 2>&1
    git -C "$WT_DIR" clean -fdx -e target >/dev/null 2>&1

    if ! git -C "$WT_DIR" apply "$patch"; then
        printf 'ERROR: patch %s failed to apply cleanly\n' "$base" >&2
        exit 1
    fi

    # Compile test binary first so compile errors NEVER masquerade as KILLED.
    if ! cargo test --manifest-path "$WT_DIR/soundness/Cargo.toml" --test keccakf1600_invariants --no-run >/dev/null 2>&1; then
        printf 'ERROR: patch %s broke compilation (compile failure is NOT a kill)\n' "$base" >&2
        exit 1
    fi

    set +e
    run_out="$(cargo test --manifest-path "$WT_DIR/soundness/Cargo.toml" --test keccakf1600_invariants -- --exact "$expect_test" 2>&1)"
    rc=$?
    set -e

    if [ "$rc" -ne 0 ] && printf '%s\n' "$run_out" | grep -q "0 passed; 1 failed; 0 ignored"; then
        printf 'KILLED  %-36s (detector: %s)\n' "$base" "$expect_test"
        KILLED=$((KILLED + 1))
    else
        printf 'SURVIVED %-35s (rc=%d, detector: %s)\n%s\n' "$base" "$rc" "$expect_test" "$run_out" >&2
        exit 1
    fi
done

if [ "$TOTAL" -eq 0 ]; then
    echo "ERROR: zero planted patches matched filter '$FILTER'" >&2
    exit 1
fi

printf 'PLANTED_KILL_MATRIX_OK: %d/%d KILLED (100%%)\n' "$KILLED" "$TOTAL"
