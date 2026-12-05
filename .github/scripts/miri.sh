#!/usr/bin/env bash
# Runs Miri over the pure-Rust `unsafe` code that .github/unsafe-inventory.txt marks
# `miri`. Used by .github/workflows/pr-main_miri.yaml; runs the same locally:
#
#   rustup toolchain install "$MIRI_TOOLCHAIN" --component miri,rust-src
#   .github/scripts/miri.sh            # everything
#   .github/scripts/miri.sh trie       # ethrex-trie only
#   .github/scripts/miri.sh rlp-common # ethrex-rlp and ethrex-common only
#
# CI runs the two groups as parallel jobs, so each stays well under 10 minutes.
#
# Miri cannot call FFI or assembly. Under `cfg(miri)` ethrex-crypto's keccak uses the
# portable tiny-keccak path instead of its assembly, so tries can be hashed.
set -euo pipefail

group="${1:-all}"
case "$group" in all | trie | rlp-common) ;; *) echo "unknown group: $group" >&2; exit 2 ;; esac
toolchain="${MIRI_TOOLCHAIN:-nightly-2026-11-30}"
cd "$(dirname "$0")/../.."

# Rayon's global pool outlives the tests; its parked threads are not leaks.
TB="-Zmiri-tree-borrows -Zmiri-ignore-leaks"
SB="-Zmiri-ignore-leaks"

# Tests that start rayon or crossbeam threads. crossbeam-epoch 0.9.18 breaks a
# Stacked Borrows rule in its own intrusive list (it is clean under Tree Borrows), so
# these only run under Tree Borrows. None of them reaches ethrex `unsafe` code that
# the other tests do not.
SB_SKIP=(
    --skip tests::parallel_branch_bucket_update_commits_and_invalidates_on_error
    --skip tests::shared_uncommitted_root_commits_to_independent_dbs
    --skip trie_sorted::
)

run() {
    local flags="$1"
    shift
    echo "::group::MIRIFLAGS='$flags' cargo miri test $*"
    local start=$SECONDS
    MIRIFLAGS="$flags" cargo "+$toolchain" miri test "$@"
    echo "::endgroup::"
    echo "took $((SECONDS - start))s: cargo miri test $*"
}

want() { [ "$group" = all ] || [ "$group" = "$1" ]; }

if want trie; then
# ethrex-trie (std): the whole suite, which reaches every `unsafe` block in
# nibbles.rs through the x86_64 SSE2/SSSE3/AVX2 kernels and their scalar tails.
run "$TB" -p ethrex-trie --lib
run "$SB" -p ethrex-trie --lib -- "${SB_SKIP[@]}"

# ethrex-trie (no_std): the non-atomic `OnceLock` only exists without `std`.
run "$TB" -p ethrex-trie --no-default-features --lib node::once_lock
run "$SB" -p ethrex-trie --no-default-features --lib node::once_lock

# The portable scalar kernels, used on targets without x86_64/aarch64 SIMD (as in
# the riscv64 zkVM guests). Miri interprets the foreign target directly.
run "$TB" -p ethrex-trie --lib --target riscv64gc-unknown-linux-gnu nibbles::
fi

if want rlp-common; then
# ethrex-rlp: `unsafe impl BufMut for ByteCounter`.
run "$TB" -p ethrex-rlp --lib
run "$SB" -p ethrex-rlp --lib

# ethrex-common: the SIMD jump-destination lanes and the ZisK guest's OnceCell. The
# two exhaustive jumpdest tests are ignored under Miri; `miri_sized_boundaries`
# drives the same lanes on fewer codes.
run "$TB" -p ethrex-common --lib -- types::account types::unsync_cell
run "$SB" -p ethrex-common --lib -- types::account types::unsync_cell
fi
