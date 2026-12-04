#!/usr/bin/env bash
# Planted-bug sensitivity of the differential fuzzers.
#
#   test/difffuzz/planted/run.sh [--check] [PATCH...]
#
# Each patch in test/difffuzz/planted (or each one given) plants one realistic
# bug in a precompile and names, in its `Caught-by:` header, the quick
# differential fuzzer that must catch it.
#
#   --check  Only verify that every patch still applies to this tree
#            (`git apply --check`). Cheap; CI runs it on every PR that touches
#            the precompiles or the fuzzers, so a patch that no longer applies
#            fails there instead of rotting until the scheduled run.
#
# Without --check, for each patch: apply it, run its quick test in release
# (`cargo test --release -p ethrex-test --test ethrex_tests -- --exact TEST`),
# require the test to fail, and revert the patch. A patch that does not compile
# or a test that still passes is an error. The scheduled CI job runs this.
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

status=0
for patch in "$@"; do
    name=$(basename "$patch" .patch)
    if ! git -C "$root" apply --check "$patch"; then
        echo "::error file=$patch::$name no longer applies; regenerate it against this tree"
        status=1
        continue
    fi
    if ((check_only)); then
        echo "applies: $name"
        continue
    fi

    test=$(sed -n 's/^Caught-by: *//p' "$patch" | head -n 1)
    if [[ -z $test ]]; then
        echo "::error file=$patch::$name has no Caught-by: header"
        status=1
        continue
    fi
    if ! git -C "$root" diff --quiet -- crates; then
        echo "crates/ has local changes; refusing to plant on top of them" >&2
        exit 2
    fi

    git -C "$root" apply "$patch"
    trap 'git -C "$root" apply -R "$patch"' INT TERM
    log=$(mktemp)
    start=$(date +%s)
    (cd "$root" && cargo test --release -p ethrex-test --test ethrex_tests -- --exact "$test") > "$log" 2>&1
    test_status=$?
    secs=$(($(date +%s) - start))
    git -C "$root" apply -R "$patch"
    trap - INT TERM

    if ((test_status == 0)); then
        echo "::error file=$patch::$name was NOT caught: $test passed with the bug planted"
        status=1
    elif grep -q "^test $test \.\.\. FAILED" "$log"; then
        echo "caught: $name by $test (${secs}s including the build)"
        grep -m 3 "MISMATCH" "$log" | cut -c1-300
    else
        echo "::error file=$patch::$name did not build or $test did not run"
        tail -n 30 "$log"
        status=1
    fi
    rm -f "$log"
done
exit $status
