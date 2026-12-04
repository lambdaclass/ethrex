#!/usr/bin/env bash
# Compares the `unsafe` keywords in crates/ with the checked-in inventory
# (.github/unsafe-inventory.txt), so new unsafe code cannot land unnoticed.
#
# The count per file is the number of `unsafe` keywords outside `//` comments:
# blocks, `unsafe fn`, `unsafe impl`, `unsafe extern` and `unsafe trait` alike.
# Every file with a nonzero count must be listed with exactly that count and a
# status:
#   miri    the file's crate is in the Miri job (.github/workflows/pr-main_miri.yaml),
#           denies clippy::undocumented_unsafe_blocks, and a test reaches the code
#   exempt  not run under Miri; the rest of the line must say why (FFI, asm, ...)
#
# Usage: check_unsafe_inventory.sh           check, exit 1 on any mismatch
#        check_unsafe_inventory.sh --counts  print the current per-file counts
set -euo pipefail

cd "$(dirname "$0")/../.."
INVENTORY=.github/unsafe-inventory.txt

current_counts() {
    # `sed` drops `//` comments (and doc comments) before counting; `grep -w`
    # does not match `unsafe_code` or `unsafe_op_in_unsafe_fn`.
    git ls-files 'crates/*.rs' | sort | while read -r f; do
        n=$(sed 's#//.*$##' "$f" | grep -ow unsafe | wc -l || true)
        if [ "$n" -gt 0 ]; then
            printf '%s %s\n' "$n" "$f"
        fi
    done
}

if [ "${1:-}" = "--counts" ]; then
    current_counts
    exit 0
fi

fail=0
declare -A listed_count listed_status
while read -r count path status reason; do
    case "$count" in '' | '#'*) continue ;; esac
    if [ "$status" != miri ] && [ "$status" != exempt ]; then
        echo "::error file=$INVENTORY::$path: status must be 'miri' or 'exempt', got '$status'"
        fail=1
    fi
    if [ "$status" = exempt ] && [ -z "$reason" ]; then
        echo "::error file=$INVENTORY::$path: an exempt entry needs a reason"
        fail=1
    fi
    listed_count[$path]=$count
    listed_status[$path]=$status
done < "$INVENTORY"

declare -A seen
while read -r n f; do
    seen[$f]=1
    if [ -z "${listed_count[$f]:-}" ]; then
        echo "::error file=$f::$f has $n unsafe keyword(s) but is not in $INVENTORY." \
            "Add a SAFETY comment and a test Miri runs (status 'miri'), or list it as" \
            "'exempt' with the reason Miri cannot cover it."
        fail=1
    elif [ "${listed_count[$f]}" != "$n" ]; then
        echo "::error file=$f::$f has $n unsafe keyword(s); $INVENTORY lists ${listed_count[$f]}." \
            "Review the change and update the inventory (and its Miri coverage)."
        fail=1
    fi
done < <(current_counts)

for f in "${!listed_count[@]}"; do
    if [ -z "${seen[$f]:-}" ]; then
        echo "::error file=$INVENTORY::$f is listed but has no unsafe code any more; remove the entry."
        fail=1
    fi
done

if [ "$fail" -ne 0 ]; then
    exit 1
fi
echo "ok  unsafe inventory matches ($(grep -cv '^\s*\(#\|$\)' "$INVENTORY") files)"
