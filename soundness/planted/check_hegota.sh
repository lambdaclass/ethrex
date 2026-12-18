#!/usr/bin/env bash
set -euo pipefail

# Planted-bug kill matrix for the Hegotá execution-layer invariants.
#
# Every invariant of `soundness/invariants.toml` is one test of the
# `ethrex-soundness-hegota` package. Every patch in `planted/hegota/` plants one
# regression in the production code and names the test that must kill it:
#
#   Invariant: CLM-001          the invariant the patch breaks
#   Test: claims::claim_...     <test target>::<test function>
#   Profiles: tco [portable]    the dispatcher profiles the patch must be killed in
#   Survives: portable          (optional) profiles where the test must still pass,
#                               for a patch that only reaches one dispatcher
#   Expect: CLM-001             text the failing assertion must print
#
# The matrix runs on a disposable `git worktree` of HEAD with its own
# CARGO_TARGET_DIR, both removed on exit, so the working tree and any inherited
# target directory are never touched:
#
#   1. Control: every registered test passes, by name, in each of its profiles.
#   2. Each patch is applied, the named test is compiled and run alone, and the
#      patch is reverted. KILLED requires a non-zero exit, `test <name> ... FAILED`,
#      a panic, and the `Expect:` text. A patch that does not apply, a compile
#      error, a timeout or any other failure is an ERROR, never a kill.
#   3. Control: the reverted worktree is clean and the tests pass again.
#
# Usage: check_hegota.sh [ID ...]   (no IDs: every patch)
#
# Profiles: `tco` is the tail-call dispatcher the node ships (the package's
# default features); `portable` is `--no-default-features`.

PLANTED_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
SOUNDNESS_DIR="$(cd "$PLANTED_DIR/.." && pwd -P)"
REPO_ROOT="$(git -C "$SOUNDNESS_DIR" rev-parse --show-toplevel)"
PATCH_DIR="$PLANTED_DIR/hegota"
INVARIANTS="$SOUNDNESS_DIR/invariants.toml"
PACKAGE="ethrex-soundness-hegota"
TEST_TIMEOUT="${HEGOTA_PLANTED_TIMEOUT:-3600}"

TMP_RAW="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-hegota-planted.XXXXXX")"
TMP_ROOT="$(cd "$TMP_RAW" && pwd -P)"
WORKTREE="$TMP_ROOT/worktree"
LOG_DIR="$TMP_ROOT/logs"
# Build scripts of the workspace require an ancestor directory named `target`.
export CARGO_TARGET_DIR="$TMP_ROOT/target"
mkdir -p "$LOG_DIR"

cleanup() {
    if [[ -d "$WORKTREE" ]]; then
        git -C "$REPO_ROOT" worktree remove --force "$WORKTREE" >/dev/null 2>&1 || true
    fi
    git -C "$REPO_ROOT" worktree prune >/dev/null 2>&1 || true
    rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

# Use ethrex's pinned toolchain when rustup is not on PATH.
if [[ -f "$REPO_ROOT/rust-toolchain.toml" ]] && ! command -v rustup >/dev/null 2>&1; then
    channel="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$REPO_ROOT/rust-toolchain.toml" | head -n 1)"
    candidate="$(ls -d "$HOME/.rustup/toolchains/${channel}"*/bin 2>/dev/null | head -n 1 || true)"
    [[ -n "$candidate" ]] && export PATH="$candidate:$PATH"
fi

die() {
    echo "ERROR: $*" >&2
    exit 1
}

[[ -f "$INVARIANTS" ]] || die "missing $INVARIANTS"
[[ -d "$PATCH_DIR" ]] || die "missing $PATCH_DIR"

# `<id> <target> <function> <profile>` for every registered test and profile.
REGISTRY="$TMP_ROOT/registry.txt"
python3 - "$INVARIANTS" "$PACKAGE" >"$REGISTRY" <<'PY'
import sys, tomllib
with open(sys.argv[1], "rb") as f:
    data = tomllib.load(f)
seen = {}
for inv in data["invariant"]:
    if inv["package"] != sys.argv[2]:
        continue
    target, function = inv["test"].split("::")
    if seen.setdefault(function, target) != target:
        sys.exit(f"test function {function} is registered under two targets")
    for profile in inv["profiles"]:
        if profile not in ("tco", "portable"):
            sys.exit(f"{inv['id']}: unknown profile {profile}")
        print(inv["id"], target, function, profile)
PY
[[ -s "$REGISTRY" ]] || die "no invariant of $PACKAGE in $INVARIANTS"

GIT_LFS_SKIP_SMUDGE=1 git -C "$REPO_ROOT" worktree add --detach --quiet "$WORKTREE" HEAD
MANIFEST="$WORKTREE/soundness/Cargo.toml"

# The cargo feature arguments of a profile, for one test target or (no target)
# the whole package. The mempool target needs `ethrex-blockchain`, which only the
# tail-call profile builds.
features() {
    local profile="$1" target="${2:-}"
    case "$profile" in
        tco)
            if [[ -z "$target" || "$target" == "mempool" ]]; then
                echo "--no-default-features --features tco,mempool"
            else
                echo "--no-default-features --features tco"
            fi
            ;;
        portable) echo "--no-default-features" ;;
        *) die "unknown profile $profile" ;;
    esac
}

# Runs one test, alone, in a profile; its output goes to the given log.
run_test() {
    local profile="$1" target="$2" function="$3" log="$4"
    # shellcheck disable=SC2046
    timeout "$TEST_TIMEOUT" cargo test --release --locked --manifest-path "$MANIFEST" \
        -p "$PACKAGE" $(features "$profile" "$target") --test "$target" \
        -- --exact "$function" >"$log" 2>&1
}

# Control: every registered test passes, by name, in each of its profiles.
control() {
    local label="$1" profile
    for profile in tco portable; do
        local log="$LOG_DIR/control-$label-$profile.log"
        local targets=() target
        while read -r target; do targets+=(--test "$target"); done < <(
            awk -v p="$profile" '$4 == p { print $2 }' "$REGISTRY" | sort -u
        )
        [[ ${#targets[@]} -gt 0 ]] || continue
        # shellcheck disable=SC2046
        if ! timeout "$TEST_TIMEOUT" cargo test --release --locked --manifest-path "$MANIFEST" \
            -p "$PACKAGE" $(features "$profile") "${targets[@]}" >"$log" 2>&1; then
            tail -n 40 "$log" >&2
            die "control ($label, $profile): the unmodified worktree fails"
        fi
        local function
        while read -r function; do
            grep -Fxq "test $function ... ok" "$log" ||
                die "control ($label, $profile): $function did not run and pass"
        done < <(awk -v p="$profile" '$4 == p { print $3 }' "$REGISTRY")
        echo "control ($label, $profile): $(awk -v p="$profile" '$4 == p' "$REGISTRY" | wc -l | tr -d ' ') registered tests pass"
    done
}

header() {
    local key="$1" patch="$2"
    sed -n "s/^$key: //p" "$patch" | head -n 1
}

control baseline

patches=()
if [[ $# -gt 0 ]]; then
    for id in "$@"; do
        [[ -f "$PATCH_DIR/$id.patch" ]] || die "no patch $id"
        patches+=("$PATCH_DIR/$id.patch")
    done
else
    while IFS= read -r patch; do patches+=("$patch"); done < <(find "$PATCH_DIR" -name '*.patch' | sort)
fi
[[ ${#patches[@]} -gt 0 ]] || die "no patches in $PATCH_DIR"

killed=0
failures=0
for patch in "${patches[@]}"; do
    id="$(basename "$patch" .patch)"
    invariant="$(header Invariant "$patch")"
    test="$(header Test "$patch")"
    profiles="$(header Profiles "$patch")"
    survives="$(header Survives "$patch")"
    expect="$(header Expect "$patch")"
    target="${test%%::*}"
    function="${test##*::}"
    if [[ "$invariant" != "$id" || -z "$target" || -z "$function" || -z "$profiles" || -z "$expect" ]]; then
        echo "ERROR    $id: incomplete header" >&2
        failures=$((failures + 1))
        continue
    fi
    grep -q "^$id $target $function " "$REGISTRY" || {
        echo "ERROR    $id: $test is not the registered test of $id" >&2
        failures=$((failures + 1))
        continue
    }
    if ! git -C "$WORKTREE" apply --check "$patch" 2>"$LOG_DIR/$id-apply.log"; then
        echo "ERROR    $id: the patch does not apply: $(head -n 1 "$LOG_DIR/$id-apply.log")" >&2
        failures=$((failures + 1))
        continue
    fi
    git -C "$WORKTREE" apply "$patch"

    outcome="KILLED"
    detail=""
    for profile in $profiles; do
        log="$LOG_DIR/$id-$profile.log"
        if run_test "$profile" "$target" "$function" "$log"; then
            outcome="SURVIVED"
            detail="$profile: $test passed"
            break
        fi
        if ! grep -Fxq "test $function ... FAILED" "$log"; then
            outcome="ERROR"
            detail="$profile: no failing run of $test ($(grep -m 1 -E '^error(\[|:)' "$log" || tail -n 1 "$log"))"
            break
        fi
        if ! grep -q "panicked at" "$log" || ! grep -Fq "$expect" "$log"; then
            outcome="ERROR"
            detail="$profile: $test failed without the expected assertion ($expect)"
            break
        fi
        detail="$detail $profile: $(grep -F -m 1 "$expect" "$log" | sed 's/^ *//' | cut -c 1-110)"
    done
    if [[ "$outcome" == "KILLED" ]]; then
        for profile in $survives; do
            log="$LOG_DIR/$id-$profile-survives.log"
            if ! run_test "$profile" "$target" "$function" "$log" ||
                ! grep -Fxq "test $function ... ok" "$log"; then
                outcome="ERROR"
                detail="$profile: $test was expected to pass, as the patch does not reach that profile"
                break
            fi
            detail="$detail; passes under $profile"
        done
    fi

    git -C "$WORKTREE" apply -R "$patch"
    git -C "$WORKTREE" diff --quiet || die "$id: the worktree was not restored"

    printf '%-8s %s:%s\n' "$outcome" "$id" "$detail"
    if [[ "$outcome" == "KILLED" ]]; then
        killed=$((killed + 1))
    else
        failures=$((failures + 1))
        for log in "$LOG_DIR/$id"-*.log; do
            [[ -f "$log" ]] && tail -n 30 "$log" >&2
        done
    fi
done

control final

total=${#patches[@]}
echo "Hegotá kill matrix: $killed/$total KILLED"
[[ $failures -eq 0 && $killed -eq $total ]] || exit 1
