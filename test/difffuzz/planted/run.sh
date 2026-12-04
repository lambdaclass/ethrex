#!/usr/bin/env bash
# Planted-bug sensitivity of the differential fuzzers.
#
#   test/difffuzz/planted/run.sh [--check] [PATCH...]
#
# Each patch in test/difffuzz/planted (or each one given) plants one realistic
# bug in a precompile. Its header names the quick fuzzer that must catch it
# (`Caught-by:`) and the mismatch lines that bug must produce (`Expect:`, an
# extended regex matched against the fuzzer's `... MISMATCH ...` lines).
#
#   --check  Only verify that every patch still applies to this tree
#            (`git apply --check`) and has both headers. Cheap; CI runs it on
#            every PR that touches the precompiles or the fuzzers, so a patch
#            that no longer applies fails there instead of rotting until the
#            scheduled run.
#
# Without --check:
#   1. Baseline: on the unpatched tree, every fuzzer named by a patch must pass.
#      A fuzzer that already fails cannot show that it caught anything.
#   2. For each patch: apply it, run its fuzzer in release
#      (`cargo test --release -p ethrex-test --test ethrex_tests -- --exact TEST`),
#      revert it. The patch counts as caught only if the test failed, printed at
#      least one mismatch line matching `Expect:`, and printed no mismatch,
#      panic or propagated-error line that does not match it (so an unrelated
#      breakage is not credited to the bug). A patch that fails to apply or to
#      revert stops the run.
# The scheduled CI job runs this.
set -uo pipefail

check_only=0
if [[ ${1:-} == --check ]]; then
    check_only=1
    shift
fi

root=$(git rev-parse --show-toplevel)
here="$root/test/difffuzz/planted"
if [[ $# -eq 0 ]]; then
    set -- "$here"/*.patch
fi

header() { sed -n "s/^$1: *//p" "$2" | head -n 1; }

status=0
for patch in "$@"; do
    name=$(basename "$patch" .patch)
    if ! git -C "$root" apply --check "$patch"; then
        echo "::error file=$patch::$name no longer applies; regenerate it against this tree"
        status=1
    fi
    if [[ -z $(header Caught-by "$patch") || -z $(header Expect "$patch") ]]; then
        echo "::error file=$patch::$name needs both a Caught-by: and an Expect: header"
        status=1
    fi
done
if ((check_only || status)); then
    ((status)) || echo "all $# patches apply and have both headers"
    exit $status
fi

if ! git -C "$root" diff --quiet -- crates; then
    echo "crates/ has local changes; refusing to plant on top of them" >&2
    exit 2
fi

run_test() { # run_test TEST LOG
    (cd "$root" && cargo test --release -p ethrex-test --test ethrex_tests -- --exact "$1") > "$2" 2>&1
}

# 1. Baseline.
mapfile -t tests < <(for patch in "$@"; do header Caught-by "$patch"; done | sort -u)
for test in "${tests[@]}"; do
    log=$(mktemp)
    if ! run_test "$test" "$log"; then
        echo "::error::baseline: $test fails on the unpatched tree; no planted bug can be credited"
        tail -n 30 "$log"
        exit 1
    fi
    echo "baseline: $test passes"
    rm -f "$log"
done

# 2. Each patch.
for patch in "$@"; do
    name=$(basename "$patch" .patch)
    test=$(header Caught-by "$patch")
    expect=$(header Expect "$patch")

    if ! git -C "$root" apply "$patch"; then
        echo "::error file=$patch::$name failed to apply"
        exit 1
    fi
    trap 'git -C "$root" apply -R "$patch"' INT TERM
    log=$(mktemp)
    start=$(date +%s)
    run_test "$test" "$log"
    test_status=$?
    secs=$(($(date +%s) - start))
    if ! git -C "$root" apply -R "$patch"; then
        echo "::error file=$patch::$name failed to revert; the tree is left patched"
        exit 1
    fi
    trap - INT TERM

    matching=$(grep -E ' MISMATCH ' "$log" | grep -cE "$expect" || true)
    stray=$(grep -E ' MISMATCH |PANIC\(|PROPAGATED\(' "$log" | grep -vcE "$expect" || true)
    if ((test_status == 0)); then
        echo "::error file=$patch::$name was NOT caught: $test passed with the bug planted"
        status=1
    elif ! grep -q "^test $test \.\.\. FAILED" "$log"; then
        echo "::error file=$patch::$name did not build or $test did not run"
        tail -n 30 "$log"
        status=1
    elif ((matching == 0)); then
        echo "::error file=$patch::$name: $test failed, but with no mismatch matching '$expect'"
        grep -E ' MISMATCH |PANIC\(|PROPAGATED\(' "$log" | head -n 5 | cut -c1-300
        status=1
    elif ((stray > 0)); then
        echo "::error file=$patch::$name: $test also reported $stray mismatch(es) the bug does not explain"
        grep -E ' MISMATCH |PANIC\(|PROPAGATED\(' "$log" | grep -vE "$expect" | head -n 5 | cut -c1-300
        status=1
    else
        echo "caught: $name by $test, $matching expected mismatch line(s) (${secs}s including the build)"
    fi
    rm -f "$log"
done
exit $status
