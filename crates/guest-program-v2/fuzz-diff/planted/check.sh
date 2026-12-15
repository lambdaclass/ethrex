#!/usr/bin/env bash
# Shows the quick differential run still catches each planted bug, and catches it for the
# reason the patch names: for every planted/*.patch, apply it, require the quick run to build,
# to fail, and to print the patch's `Expect:` line, then revert it. Last, the quick run must pass
# on the tree as it is. Run from anywhere in the repository, with FUZZ_DIFF_SPEC_PYTHON set (the
# quick run needs the spec); arguments name a subset of patches.
set -uo pipefail

root="$(git rev-parse --show-toplevel)"
dir="$root/crates/guest-program-v2/fuzz-diff/planted"
log="$(mktemp)"
trap 'rm -f "$log"' EXIT

quick() {
  (cd "$root/crates/guest-program-v2" &&
    cargo test --release -p fuzz-diff --test difffuzz_levm difffuzz_levm_quick -- --nocapture)
}

if [ "$#" -gt 0 ]; then patches=("$@"); else patches=("$dir"/*.patch); fi
failed=0
for patch in "${patches[@]}"; do
  name="$(basename "$patch")"
  expect="$(sed -n 's/^Expect: //p' "$patch" | head -n 1)"
  if [ -z "$expect" ]; then
    echo "::error file=$patch::no Expect: line"
    failed=1
    continue
  fi
  git -C "$root" apply "$patch" || { echo "::error file=$patch::does not apply"; failed=1; continue; }
  if ! (cd "$root/crates/guest-program-v2" &&
    cargo test --release -p fuzz-diff --test difffuzz_levm --no-run); then
    echo "::error file=$patch::does not build with this bug planted"
    failed=1
  elif quick >"$log" 2>&1; then
    echo "::error file=$patch::the quick run passed with this bug planted"
    failed=1
  elif ! grep -qF -- "$expect" "$log"; then
    echo "::error file=$patch::the quick run failed, but without '$expect':"
    grep -E "OPEN|^    |case [0-9]+:|panicked" "$log" | head -n 20
    failed=1
  else
    echo "caught: $name ($(grep -F -- "$expect" "$log" | head -n 1 | sed 's/^ *//'))"
  fi
  git -C "$root" apply -R "$patch"
done
if ! quick >"$log" 2>&1; then
  echo "::error::the quick run fails with no bug planted"
  tail -n 30 "$log"
  failed=1
fi
exit "$failed"
