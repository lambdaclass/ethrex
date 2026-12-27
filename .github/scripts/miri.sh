#!/usr/bin/env bash
# Runs Miri over the pure-Rust `unsafe` code that .github/unsafe-inventory.txt marks
# `miri`. Used by .github/workflows/pr-main_miri.yaml; runs the same locally:
#
#   rustup toolchain install "$MIRI_TOOLCHAIN" --component miri,rust-src
#   .github/scripts/miri.sh            # everything
#   .github/scripts/miri.sh trie       # ethrex-trie only
#   .github/scripts/miri.sh rlp-common # ethrex-rlp and ethrex-common only
#   .github/scripts/miri.sh guest-keccak # guest-program-v2 crypto: the keccak sponge
#   .github/scripts/miri.sh levm       # ethrex-levm memory: cached base pointer and growth
#
# CI runs the groups as parallel jobs, so each stays well under 10 minutes.
#
# Miri cannot call FFI or assembly. Under `cfg(miri)` ethrex-crypto's keccak uses the
# portable tiny-keccak path instead of its assembly, so tries can be hashed.
set -euo pipefail

group="${1:-all}"
case "$group" in all | trie | rlp-common | guest-keccak | levm) ;; *) echo "unknown group: $group" >&2; exit 2 ;; esac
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
    --skip ordered::tests::simd_root_matches_scalar_crypto_across_sizes
    --skip verify_range::complete_tests::range_nodes_require_a_valid_proof_and_omit_flat_rows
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

if want guest-keccak; then
# guest-program-v2's keccak sponge (crypto/src/parts.rs): its byte views of the u64
# state, the MaybeUninit states written lane by lane, the capacity copy, and the
# aligned/misaligned block paths, on resumed, kept and multi-part hashes at the
# 136-byte rate boundary and at every offset 0-7, against the one-shot host hash. The
# guest workspace pins its own toolchain and lockfile, hence --manifest-path. Its
# exhaustive tests take hours under Miri; the `miri_` ones cover the same boundaries.
# The ZisK target's only differences are two `asm!` blocks (`settled`,
# `copy_capacity`), which Miri cannot run; every other line is the code tested here.
# The second Tree Borrows run checks alignment symbolically, so no code may count
# on where an allocation happens to land.
guest_manifest=crates/guest-program-v2/Cargo.toml
run "-Zmiri-tree-borrows" --manifest-path "$guest_manifest" -p crypto --lib parts::tests::miri_
run "" --manifest-path "$guest_manifest" -p crypto --lib parts::tests::miri_
align="-Zmiri-tree-borrows -Zmiri-symbolic-alignment-check"
run "$align" --manifest-path "$guest_manifest" -p crypto --lib parts::tests::miri_
fi

if want levm; then
# ethrex-levm memory (memory.rs): the raw `cached_base` pointer into the call frames'
# shared buffer, and its refreshes after every growth. memory::miri_growth_tests grows
# memory past capacity through MSTORE, CALL return regions, a child frame's own growth,
# RETURNDATACOPY, MCOPY and reverts, then reads and writes it through the cached fast
# paths of the TCO, run_dispatch_fast and traced loops; a stale pointer is a
# use-after-free only Miri sees. About a minute per run. The rest of the levm suite
# (tco_dispatch.rs, vm.rs, ...) is not run here yet.
run "$TB" -p ethrex-levm --lib memory::
run "$SB" -p ethrex-levm --lib memory::
run "$TB" -p ethrex-levm --lib basic_block::tests::miri_cached_memory_fast_dispatch_and_compiled_blocks_interleaved
run "$SB" -p ethrex-levm --lib basic_block::tests::miri_cached_memory_fast_dispatch_and_compiled_blocks_interleaved
fi
