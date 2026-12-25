#!/usr/bin/env bash
set -euo pipefail

# Planted-bug mutation gate ("tests that test the tests").
#
# Runs 9 passing controls in an isolated temporary workspace first (verifying exact
# executed test names, counts, and anchored TLC state counts!), then injects 55
# controlled regressions inside fresh isolated temporary copies (NEVER modifying
# the real working tree, symlinking `.git`, or touching an inherited caller
# `CARGO_TARGET_DIR` root) and asserts that every mutant is KILLED by the exact
# expected test name, failure count, and assertion-specific diagnostic:
#
#   Controls (unmodified isolated workspace):
#     Control 1: drift_guard ordering + TLA+ lock (exact 2 named tests passed)
#     Control 2: Rust TLA+ full suite (exact 7 named tests passed)
#     Control 3: parallel_equiv Prague Block N + N+1 (exact 1 named test passed)
#     Control 4: Real TLC EngineApiAndReorgCoherence.tla (0 errors + anchored
#                `356156654 states generated, 52214775 distinct states found, 0 states left on queue.`)
#     Control 5: ethrex-common EIP-6110 deposit offset/size word test (exact 1 named
#                test passed, root workspace)
#     Control 6: ethrex-blockchain branch-replay finalized-block test (exact 1 named test
#                passed, root workspace)
#     Control 7: ethrex-vm system-call SLOTNUM test (exact 1 named test passed, root
#                workspace)
#     Control 8: ethrex-common gas limit bounds + access list item count (exact 2
#                named tests passed)
#
#     Control 9: guest_stateless_and_consensus_math arithmetic oracle + witness attacks +
#                blob base fee past 256 bits (exact 3 named tests passed)
#
#   Mutants (55 total: 52 Rust + 3 TLC):
#     Mutant 1a (drift_guard ordering): Swap `set_latest_valid_ancestor` /
#         `add_bad_block` inside `classify_execution`'s `InvalidBlock` arm.
#     Mutant 1b (drift_guard control-flow): Wrap `pending_trie_roots.clear` inside
#         `if tracked { ... }` in `Store::apply_updates_inner` (`!wait_for_flush`).
#     Mutant 1c (drift_guard closure control-flow): Wrap `b.rollback_staged(&staged_entries)`
#         inside `if tracked { ... }` inside `mutate_block_buffer`'s closure!
#     Mutant 1d (drift_guard precedence): Reverse `if reexecuting_canonical_block`
#         and `if storage.get_block_header_by_hash(...)` inside `ParentStateNotFound`!
#     Mutant 2  (drift_guard TLA+ lock): Drop `NeverValidBeforeVerifiedRoot`
#         from `EngineApiAndReorgCoherence.cfg`.
#     Mutant 3a (Rust TLA+ BFS safety): Drop ONLY the submission/layer provenance
#         check from `ReturnValid` in `soundness/tla/src/lib.rs`.
#     Mutant 3b (Real TLC safety): Drop ONLY the submission/layer provenance check
#         from `ReturnValid` in `EngineApiAndReorgCoherence.tla`.
#     Mutant 3c (Real TLC isolated ReorgAlwaysCompletesOrRecovers): Isolate ONLY
#         `ReorgAlwaysCompletesOrRecovers` in `.cfg` and drop `WF_vars(DeepReorgComplete)`.
#     Mutant 3d (Real TLC isolated CrashAlwaysRecovers): Isolate ONLY
#         `CrashAlwaysRecovers` in `.cfg` and drop `WF_vars(Recover)`.
#     Mutant 3e-1 (Rust TLA+ epoch-only guard): Drop ONLY `pending_fill_epoch == cache_epoch`
#         from `FinishCacheFill` (keeping `pending_fill_valid`) -> killed by `ReorgNeverLeaksStaleState`.
#     Mutant 3e-2 (Rust TLA+ saturation-only ABA guard): Drop ONLY `pending_fill_valid`
#         from `FinishCacheFill` (keeping epoch check) -> killed by `ReorgNeverLeaksStaleState`.
#     Mutant 3f-1 (Rust TLA+ completion overlay): Set `reorg_overlay_active = false` ONLY
#         in `DeepReorgComplete` -> killed by `HeadAlwaysReadable` after `DeepReorgComplete`.
#     Mutant 3f-2 (Rust TLA+ recovery overlay): Set `reorg_overlay_active = false` ONLY
#         in `Recover` -> killed by `HeadAlwaysReadable` after `Recover`.
#     Mutant 3g (Rust TLA+ non-circular recovery head): Pick `disk_trie_root` instead of
#         `walk_durable_head()` in `Recover` -> killed by `CrashRecoversExactLastDurableHead`.
#     Mutant 3h (Rust TLA+ durable watermark rewrite): Omit `flushed_upto = height_of(rec_head)`
#         in `Recover` -> killed by `CrashRecoversExactLastDurableHead`.
#     Mutant 3i (Rust TLA+ real store.rs:11652 abort_reorg early-return bug): Skip ONLY
#         the `TrieLayerCache` wipe (`reorg_overlay_active`, `reorg_pivot`, `layer_order`,
#         `layer_len`, `validated_live`) inside the overlay branch of
#         `DeepReorgAbortOnFlushError` (while still running `clear_flat_state_cache()` per
#         `fork_choice.rs:1060`!) -> killed by `HeadAlwaysReadable` after shallow FCU +
#         `SigkillCrash` + `Recover`!
#     Mutant 3j (Rust TLA+ real store.rs:12294-12348 + fork_choice.rs:18-24, 171, 286-309,
#         429-459 stale canonical-map retention bug P0.C7): Omit deleting canonical entries above
#         `rec_head` in `Recover` -> killed by `HeadNeverAdvancesPastUnverifiedBlock` after
#         `FCU(1)` + making block 3 extendable + `FCU(3)` publishes disjoint canonical chain
#         `[1, 3, 0]` (`Parent[3] != 1`)!
#     Mutant 3k (Rust TLA+ real layering.rs:2244-2258 + fork_choice.rs:809-822 +
#         store.rs:11644-11661 nested overlay abort bug P0.C8): Unconditionally wipe the overlay
#         to `None` in `DeepReorgAbort` -> killed by `HeadAlwaysReadable` when `CanonHead=2`
#         loses its prior overlay on `disk=3`!
#     Mutant 3l (Rust TLA+ real store.rs:15771-15777, 15934-15935, 16444-16450 +
#         reorg_marker.rs:144-150 post-abort stale marker bug P0.C9): Delete `DEEP_REORG_MARKER_KEY`
#         only when `reorg_overlay_active` is true -> disk advances `2 -> 3` while marker still
#         names `old_tip = 2`, killed by `CrashRecoversExactLastDurableHead` after `Recover`!
#     Mutant 3m (Rust TLA+ real store.rs:5250-5261, 12337 marker-vs-flushed_upto bug P0.C10):
#         Omit raising `flushed_upto` to `>= Height[reorg_pivot]` in `DeepReorgComplete` ->
#         subsequent crash clamps `rec_head = 0` strictly below `reorg_pivot = 2`, killed by
#         `HeadAlwaysReadable` after `Recover`!
#     Mutant 4  (parallel_equiv real production bug): Perturb normalized slot
#         values by 1 bit inside `crates/blockchain/flat_state_cache.rs` ->
#         corrupts Block N+1 execution (`World State Root does not match`).
#     Mutant 5  (EIP-6110 deposit ABI word bounds): Compare only the low 4 bytes of
#         each deposit offset/size word in `crates/common/types/requests.rs` ->
#         a set bit in the high 28 bytes is accepted (`field 0: offset word with bit 0 flipped`).
#     Mutant 6  (replayed-chain finality): Place a finalized or safe block read after a
#         reorg's replay on the replayed chain by its height alone in
#         `crates/blockchain/fork_choice.rs::check_finality_on_replayed_chain` -> a header
#         stored meanwhile on another branch is published as finalized (`got: Ok(`).
#     Mutant 5a (archive ordering): Seal the EthrexDB superblock without calling
#         `before_superblock_seal` in `ethrexdb_hybrid.rs::seal_durable_head`.
#     Mutant 5b (packed history): Drop the prefix bound in `delete_legacy_receipts_v2`.
#     Mutant 5c (RLPx receipts): Drop the pruned-block stop in `fetch_receipts_bounded_sync`.
#     Mutant 5d (snapshot sync): Publish a chunk without its SHA-256 check.
#     Mutant 5e (HyperSync witness): Accept bytecode without its Keccak check.
#     Mutant 5f (HyperSync locator): Accept a locator hit without comparing the whole tx hash.
#     Mutant 5g (HistoryFileV1): Skip the frame SHA-256 check.
#     Mutant 5h (CompactTxLocatorV2): Skip the page CRC32 check.
#     Mutant 5i (HistorySegmentRouter): Skip the parent-hash check between segments.
#     Mutant 5j (HistorySegmentRouter): Prune the genesis block with the rest.
#     Mutant 5k (erae): Skip the receipts-root check of an imported block.
#     Mutant 5l (history pruning): Prune below the consensus window without the opt-in.
#     Mutant 5m (snapshot sync): Read an HTTP range body without a size cap.
#     Mutant 5n (archive commit failure): Ignore an archive commit error in
#         `v6_archive.rs::before_superblock_seal`, so a background checkpoint seals blocks
#         the archive does not hold.
#     Mutant 5o (store schema): Stop the schema version at 5, so v35 opens the database when it
#         is told to use EthrexDB, and drops the receipts and bodies in the new tables.
#     Mutant 5p (archive reorg failure): Go on committing after the archive could not apply a
#         deep reorg.
#     Mutant 5q (archive reorg durability): Let the archive apply a deep reorg before the commit
#         that made it is synced.
#     Mutant 5r (history pruning): Unlink pruned segments before the floors are raised.
#     Mutant 5s (history pruning): Leave the floor at genesis when only its segment is left.
#     Mutant 5t (HistoryFileV1): Never evict decompressed frames from their cache.
#     Mutant 5u (history pruning): Drop the transaction locator of the retained segments.
#     Mutant 5v (snapshot sync): Restore over an existing database.
#     Mutant 5w (snapshot sync): Unpack files that do not belong in a snapshot.
#     Mutant 5x (EthrexDB store schema): Leave the version of EthrexDB datadirs at 5, so v35 opens
#         them and drops the receipts and bodies in the new tables.
#     Mutant 7  (EIP-7843 SLOTNUM in system calls): Set the slot number of the system-call
#         `Environment` in `crates/vm/backends/levm/mod.rs` to zero -> SLOTNUM inside a
#         system contract reads 0 (`SLOTNUM in a system call must read the block header's slot number`).
#     Mutant 8a (ethrex-common gas limit bounds): Drop the `MAX_GAS_LIMIT` (2^63 - 1) cap
#         from `child_gas_limits` in `crates/common/types/block.rs` -> killed by the
#         `check_gas_limit` boundary table.
#     Mutant 8b (ethrex-common access list item count): Count a slot that is read and then
#         written twice in `BlockAccessListRecorder::record_storage_write` -> killed by the
#         comparison of the count with the list built, on random accesses.
#     Mutant 9a (guest witness headers): Drop the header chain check from
#         `GuestProgramState::from_witness` in `crates/common/types/block_execution_witness.rs`
#         -> killed by the witness attacks on the stateless guest.
#     Mutant 9b (EIP-7918 reserve price): Apply the reserve price when the blob price is past
#         `U256::MAX` in `calc_excess_blob_gas` in `crates/common/types/block.rs` -> killed by
#         the arbitrary-precision oracle.
#     Mutant 9c (LEVM blob base fee past 256 bits): Refuse every transaction of a block with
#         one in `get_base_fee_per_blob_gas` in `crates/vm/levm/src/utils.rs` -> killed by the
#         block with an ordinary transaction, which both guests accept.
#     Mutant 9d (LEVM `BLOBBASEFEE`): Push 0 for a fee past 256 bits in
#         `crates/vm/levm/src/opcode_handlers/block.rs` -> killed by the block with a
#         transaction that runs it, which both guests refuse.
#     Mutant 9e (LEVM system call blob base fee): Give system calls a blob base fee of 0 in
#         `generic_system_contract_levm` in `crates/vm/backends/levm/mod.rs` -> killed by the
#         block whose EIP-7002 contract runs `BLOBBASEFEE`, by the fee it keeps.

PLANTED_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
SOUNDNESS_DIR="$(cd "$PLANTED_DIR/.." && pwd -P)"
REPO_ROOT="$(cd "$SOUNDNESS_DIR/.." && pwd -P)"
RUN_TLC="$SOUNDNESS_DIR/tla/run_tlc.sh"
REQUIRE_TLC="${REQUIRE_TLC:-0}"

TMP_RAW="$(mktemp -d "${TMPDIR:-/tmp}/ethrex-planted.XXXXXX")"
TMP_ROOT="$(cd "$TMP_RAW" && pwd -P)"
trap 'rm -rf "$TMP_ROOT"' EXIT

case "$TMP_ROOT" in
    "$SOUNDNESS_DIR"/*|"$SOUNDNESS_DIR")
        echo "ERROR: temporary workspace $TMP_ROOT must NOT reside inside $SOUNDNESS_DIR" >&2
        exit 2
        ;;
esac

# Always isolate planted build cache inside a dedicated subdirectory (even when
# CARGO_TARGET_DIR is inherited from the caller!), serialize concurrent runs via
# flock, and fall back to a unique per-run TMP_ROOT directory if flock is absent!
if command -v flock >/dev/null 2>&1; then
    if [[ -z "${CARGO_TARGET_DIR:-}" ]]; then
        PLANTED_TARGET_DIR="$SOUNDNESS_DIR/target/planted"
    else
        mkdir -p "$CARGO_TARGET_DIR"
        INHERITED_ABS="$(cd "$CARGO_TARGET_DIR" && pwd -P)"
        PLANTED_TARGET_DIR="$INHERITED_ABS/ethrex-soundness-planted"
    fi
    mkdir -p "$PLANTED_TARGET_DIR"
    exec 9>"$PLANTED_TARGET_DIR/.planted.lock"
    flock 9
else
    PLANTED_TARGET_DIR="$TMP_ROOT/planted-target"
    mkdir -p "$PLANTED_TARGET_DIR"
fi
export CARGO_TARGET_DIR="$PLANTED_TARGET_DIR"

# Ensure NixOS OpenSSL pkg-config and libclang fallbacks when not on default paths.
if command -v pkg-config >/dev/null 2>&1 && ! pkg-config --exists openssl 2>/dev/null; then
    nix_ssl="$(ls -d /nix/store/*openssl*-dev/lib/pkgconfig 2>/dev/null | head -n 1 || true)"
    if [[ -n "$nix_ssl" ]]; then
        export PKG_CONFIG_PATH="${nix_ssl}${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
    fi
fi
if [[ -z "${LIBCLANG_PATH:-}" ]] && ! command -v llvm-config >/dev/null 2>&1; then
    nix_clang="$(ls -d /nix/store/*clang-18*-lib/lib /nix/store/*clang*-lib/lib 2>/dev/null | head -n 1 || true)"
    if [[ -n "$nix_clang" && -f "$nix_clang/libclang.so" ]]; then
        export LIBCLANG_PATH="$nix_clang"
        clang_inc="$(ls -d "$nix_clang"/clang/*/include 2>/dev/null | head -n 1 || true)"
        glibc_inc="$(ls -d /nix/store/*glibc*-dev/include 2>/dev/null | head -n 1 || true)"
        if [[ -z "${BINDGEN_EXTRA_CLANG_ARGS:-}" && -n "$clang_inc" && -n "$glibc_inc" ]]; then
            export BINDGEN_EXTRA_CLANG_ARGS="-isystem $clang_inc -isystem $glibc_inc"
        fi
    fi
fi

# Auto-locate ethrex's pinned nightly toolchain if rustup is not on PATH.
if [[ -f "$REPO_ROOT/rust-toolchain.toml" ]] && ! command -v rustup >/dev/null 2>&1; then
    channel="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$REPO_ROOT/rust-toolchain.toml" | head -n 1)"
    if [[ -n "$channel" ]]; then
        cand="$(ls -d "$HOME/.rustup/toolchains/${channel}"*/bin 2>/dev/null | head -n 1 || true)"
        if [[ -n "$cand" ]]; then
            export PATH="$cand:$PATH"
        fi
    fi
fi

# Drops the builds of crate `$2` in target directory `$1`, in cargo's layout by package
# (`build/<package>/<hash>`) and in the one before it. Cargo does not tell the isolated repos
# apart, so a mutant's build could otherwise pass for another's, or for a control's.
purge_crate_builds() {
    rm -rf "$1/debug/build/$2" "$1/debug/build/$2-"* "$1/debug/.fingerprint/$2-"*
}

setup_isolated_repo() {
    local dst="$1"
    rm -rf "$dst"
    mkdir -p "$dst"
    for item in "$REPO_ROOT"/* "$REPO_ROOT"/.[!.]*; do
        [[ -e "$item" ]] || continue
        local base
        base="$(basename "$item")"
        if [[ "$base" == "soundness" || "$base" == "crates" || "$base" == "target" || "$base" == ".git" ]]; then
            continue
        fi
        ln -s "$item" "$dst/$base"
    done
    mkdir -p "$dst/soundness"
    for item in "$SOUNDNESS_DIR"/* "$SOUNDNESS_DIR"/.[!.]*; do
        [[ -e "$item" ]] || continue
        local base
        base="$(basename "$item")"
        if [[ "$base" == target* ]]; then
            continue
        fi
        cp -R "$item" "$dst/soundness/$base"
    done
    rm -rf \
        "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-soundness-"* \
        "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-blockchain-"* \
        "$PLANTED_TARGET_DIR/debug/build/ethrex-soundness" \
        "$PLANTED_TARGET_DIR/debug/build/ethrex-blockchain" \
        "$PLANTED_TARGET_DIR/debug/build/ethrex-soundness-"* \
        "$PLANTED_TARGET_DIR/debug/build/ethrex-blockchain-"* \
        "$PLANTED_TARGET_DIR/debug/deps/libethrex_soundness_"* \
        "$PLANTED_TARGET_DIR/debug/deps/ethrex_soundness_"* \
        "$PLANTED_TARGET_DIR/debug/deps/libethrex_blockchain"*
    purge_crate_builds "$PLANTED_TARGET_DIR" ethrex-blockchain
    # An isolated repo with a mutated crate leaves a marker that names it, also when
    # interrupted: the next one, whose sources are older than that build, must not reuse it.
    local marker
    for marker in "$PLANTED_TARGET_DIR"/.mutated-*; do
        [[ -e "$marker" ]] || continue
        purge_crate_builds "$PLANTED_TARGET_DIR" "${marker##*/.mutated-}"
        rm -f "$marker"
    done
    ln -s "$REPO_ROOT/crates" "$dst/crates"
}

materialize_repo_file() {
    local dst="$1"
    local top_dir="$2"
    local rel_path="$3"
    rm -f "$dst/$top_dir"
    local cur_src="$REPO_ROOT/$top_dir"
    local cur_dst="$dst/$top_dir"
    mkdir -p "$cur_dst"

    IFS='/' read -r -a parts <<< "$rel_path"
    local depth="${#parts[@]}"
    local i
    for ((i = 0; i < depth - 1; i++)); do
        local seg="${parts[$i]}"
        for item in "$cur_src"/*; do
            [[ -e "$item" ]] || continue
            local base
            base="$(basename "$item")"
            [[ "$base" == "$seg" ]] && continue
            ln -s "$item" "$cur_dst/$base"
        done
        cur_src="$cur_src/$seg"
        cur_dst="$cur_dst/$seg"
        mkdir -p "$cur_dst"
    done

    local leaf="${parts[$((depth - 1))]}"
    for item in "$cur_src"/*; do
        [[ -e "$item" ]] || continue
        local base
        base="$(basename "$item")"
        if [[ "$base" == "$leaf" ]]; then
            cp "$item" "$cur_dst/$base"
        else
            ln -s "$item" "$cur_dst/$base"
        fi
    done
}

materialize_crate_file() {
    materialize_repo_file "$1" "crates" "$2"
}

# A second file to change in a directory that materialize_repo_file already made.
materialize_sibling_file() {
    rm "$1/$2"
    cp "$REPO_ROOT/$2" "$1/$2"
}

# Has the next build compile these packages again, whatever an earlier mutant left behind.
# Cargo keeps a package's builds in `build/<package>/` or, before that layout, in the others.
forget_builds_of() {
    local package
    for package in "$@"; do
        rm -rf \
            "$PLANTED_TARGET_DIR/debug/.fingerprint/$package-"* \
            "$PLANTED_TARGET_DIR/debug/build/$package" \
            "$PLANTED_TARGET_DIR/debug/build/$package-"* \
            "$PLANTED_TARGET_DIR/debug/deps/lib${package//-/_}"*
    done
}

# Runs ethrex-common unit tests of the isolated repo `$1`, in the root workspace and a target
# directory of its own.
run_common_unit_tests() {
    local dst="$1"
    shift
    local target_dir="$PLANTED_TARGET_DIR/root-workspace"
    purge_crate_builds "$target_dir" ethrex-common
    CARGO_TARGET_DIR="$target_dir" cargo test --locked --manifest-path "$dst/Cargo.toml" \
        -p ethrex-common --lib -- --exact "$@"
}

assert_cargo_passes() {
    local name="$1"
    local expected_passed="$2"
    local required_tests_csv="$3"
    shift 3
    local log_file="$TMP_ROOT/control.log"
    echo "--- Running $name ---"
    if ! "$@" >"$log_file" 2>&1; then
        echo "FAIL: $name FAILED unexpectedly!"
        tail -n 60 "$log_file"
        exit 1
    fi
    local summary="test result: ok. ${expected_passed} passed; 0 failed; 0 ignored;"
    if ! grep -Fq "$summary" "$log_file"; then
        echo "FAIL: $name exited 0, but did NOT match expected test count: $summary"
        tail -n 40 "$log_file"
        exit 1
    fi
    IFS=',' read -r -a req_tests <<< "$required_tests_csv"
    for t in "${req_tests[@]}"; do
        if ! grep -Fq "test ${t} ... ok" "$log_file"; then
            echo "FAIL: $name did NOT run required test: test ${t} ... ok"
            tail -n 40 "$log_file"
            exit 1
        fi
    done
    echo "PASS: $name (${expected_passed} passed; 0 failed; 0 ignored)"
}

assert_tlc_passes() {
    local name="$1"
    local expected_summary_regex="$2"
    shift 2
    local log_file="$TMP_ROOT/control.log"
    echo "--- Running $name ---"
    if ! "$@" >"$log_file" 2>&1; then
        echo "FAIL: $name FAILED unexpectedly!"
        tail -n 60 "$log_file"
        exit 1
    fi
    if ! grep -Fq "Model checking completed. No error has been found." "$log_file" \
        || ! grep -Eq "$expected_summary_regex" "$log_file"; then
        echo "FAIL: $name exited 0, but did NOT match exact anchored TLC summary!"
        echo "  expected regex: ${expected_summary_regex}"
        tail -n 60 "$log_file"
        exit 1
    fi
    echo "PASS: $name (anchored TLC summary verified)"
}

assert_cargo_killed() {
    local name="$1"
    local expected_test="$2"
    local pat1="$3"
    local pat2="$4"
    shift 4
    local log_file="$TMP_ROOT/mutant.log"
    echo "--- Running $name ---"
    if "$@" >"$log_file" 2>&1; then
        if grep -Fq "test ${expected_test} ... ok" "$log_file"; then
            echo "FAIL: $name SURVIVED (command unexpectedly succeeded!)"
        else
            echo "FAIL: $name was not checked: the command ran no test named ${expected_test}"
        fi
        tail -n 40 "$log_file"
        exit 1
    fi
    if ! grep -Fq "test ${expected_test} ... FAILED" "$log_file" \
        || ! grep -Fq "test result: FAILED. 0 passed; 1 failed; 0 ignored;" "$log_file" \
        || ! grep -Fq "$pat1" "$log_file" \
        || [[ -n "$pat2" && ! "$(grep -Fq "$pat2" "$log_file" && echo ok)" == "ok" ]]; then
        echo "FAIL: $name failed, but did NOT match expected test & diagnostic!"
        echo "  expected test: ${expected_test} ... FAILED (0 passed; 1 failed; 0 ignored)"
        echo "  expected pat1: ${pat1}"
        [[ -n "$pat2" ]] && echo "  expected pat2: ${pat2}"
        tail -n 60 "$log_file"
        exit 1
    fi
    echo "KILLED: $name (test=${expected_test}, matched=${pat1}${pat2:+ + $pat2})"
}

assert_tlc_killed() {
    local name="$1"
    local pat1="$2"
    local pat2="$3"
    shift 3
    local log_file="$TMP_ROOT/mutant.log"
    echo "--- Running $name ---"
    if "$@" >"$log_file" 2>&1; then
        echo "FAIL: $name SURVIVED (TLC unexpectedly succeeded!)"
        tail -n 40 "$log_file"
        exit 1
    fi
    if ! grep -Fq "$pat1" "$log_file" \
        || [[ -n "$pat2" && ! "$(grep -Fq "$pat2" "$log_file" && echo ok)" == "ok" ]]; then
        echo "FAIL: $name failed, but NOT with expected TLC diagnostic!"
        echo "  expected pat1: ${pat1}"
        [[ -n "$pat2" ]] && echo "  expected pat2: ${pat2}"
        tail -n 60 "$log_file"
        exit 1
    fi
    echo "KILLED: $name (TLC matched: ${pat1}${pat2:+ + $pat2})"
}

echo "=== Planted-Bug Mutation Gate (isolated temp workspace: $TMP_ROOT) ==="

HAS_TLC=0
set +e
bash "$RUN_TLC" --probe >/dev/null
PROBE_RC=$?
set -e
if [[ "$PROBE_RC" -eq 0 ]]; then
    HAS_TLC=1
elif [[ "$PROBE_RC" -eq 2 ]]; then
    echo "ERROR: Invalid explicit TLC configuration (TLC_BIN / TLA2TOOLS_JAR)." >&2
    exit 2
elif [[ "$REQUIRE_TLC" == "1" ]]; then
    echo "ERROR: REQUIRE_TLC=1 but no TLC installation was found via $RUN_TLC" >&2
    exit 1
fi

# ---------------------------------------------------------------------------
# Controls: Unmodified isolated workspace MUST pass with exact named tests!
# ---------------------------------------------------------------------------
CTRL="$TMP_ROOT/control"
setup_isolated_repo "$CTRL"

assert_cargo_passes \
    "Control 1 (drift_guard ordering + TLA+ lock)" 2 \
    "protocol_ordering_anchors_new_payload_persistence_and_reorg,bidirectional_tla_spec_and_rust_registry_lock" \
    cargo test --locked --manifest-path "$CTRL/soundness/Cargo.toml" \
        -p ethrex-soundness-drift-guard --test drift_guard \
        -- protocol_ordering_anchors_new_payload_persistence_and_reorg bidirectional_tla_spec_and_rust_registry_lock

assert_cargo_passes \
    "Control 2 (Rust TLA+ full suite: BFS + trace + invariant + P0.C7/P0.C8/P0.C9/P0.C10 regression tests)" 7 \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence,tests::trace_validation_engine_api_and_reorg_coherence_exercises_all_actions,tests::invariant_checker_kills_planted_safety_violations,tests::regression_p0_c7_unpruned_recovery_fails_via_fcu_3,tests::regression_p0_c8_nested_overlay_abort_preserves_head_readability,tests::regression_p0_c9_post_abort_commit_clears_stale_marker,tests::regression_p0_c10_deep_reorg_marker_pins_flushed_upto_floor" \
    cargo test --locked --manifest-path "$CTRL/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib

assert_cargo_passes \
    "Control 3 (parallel_equiv Prague Block N + N+1)" 1 \
    "prague_optimized_pipeline_matches_naive_serial_across_block_n_and_n_plus_1" \
    cargo test --locked --manifest-path "$CTRL/soundness/Cargo.toml" \
        -p ethrex-soundness-parallel-equiv --test parallel_equiv \
        -- --exact prague_optimized_pipeline_matches_naive_serial_across_block_n_and_n_plus_1

if [[ "$HAS_TLC" == "1" ]]; then
    assert_tlc_passes \
        "Control 4 (Real TLC EngineApiAndReorgCoherence.tla)" \
        "^356156654 states generated, 52214775 distinct states found, 0 states left on queue\\.$" \
        bash "$RUN_TLC" "$CTRL/soundness/tla/EngineApiAndReorgCoherence.tla" "$CTRL/soundness/tla/EngineApiAndReorgCoherence.cfg"
fi

# ---------------------------------------------------------------------------
# Control 5: EIP-6110 deposit offset/size word test (root workspace). requests.rs is
# copied, not linked, so its fresh mtime forces a rebuild: a persistent target dir
# must never hand this control the Mutant 5 build of ethrex-common.
# ---------------------------------------------------------------------------
CTRL5="$TMP_ROOT/control5"
setup_isolated_repo "$CTRL5"
materialize_crate_file "$CTRL5" "common/types/requests.rs"

assert_cargo_passes \
    "Control 5 (ethrex-common EIP-6110 deposit offset/size word test)" 1 \
    "types::requests::tests::deposit_event_with_any_bit_flipped_in_an_offset_or_size_word_is_rejected" \
    cargo test --locked --manifest-path "$CTRL5/Cargo.toml" \
        -p ethrex-common --lib \
        -- --exact types::requests::tests::deposit_event_with_any_bit_flipped_in_an_offset_or_size_word_is_rejected

# ---------------------------------------------------------------------------
# Control 6: branch-replay finalized-block test (root workspace). fork_choice.rs is
# copied, not linked, so its fresh mtime forces a rebuild: a persistent target dir must
# never hand this control the Mutant 6 build of ethrex-blockchain.
# ---------------------------------------------------------------------------
CTRL6="$TMP_ROOT/control6"
setup_isolated_repo "$CTRL6"
materialize_crate_file "$CTRL6" "blockchain/fork_choice.rs"

assert_cargo_passes \
    "Control 6 (ethrex-blockchain branch-replay finalized-block test)" 1 \
    "fork_choice::fork_choice_soundness_tests::branch_replay_rejects_a_finalized_block_stored_on_another_branch_during_the_replay" \
    cargo test --locked --manifest-path "$CTRL6/Cargo.toml" \
        -p ethrex-blockchain --lib \
        -- --exact fork_choice::fork_choice_soundness_tests::branch_replay_rejects_a_finalized_block_stored_on_another_branch_during_the_replay

# ---------------------------------------------------------------------------
# Control 7: system-call SLOTNUM test (root workspace). mod.rs is copied, not linked,
# so its fresh mtime forces a rebuild: a persistent target dir must never hand this
# control the Mutant 7 build of ethrex-vm.
# ---------------------------------------------------------------------------
CTRL7="$TMP_ROOT/control7"
setup_isolated_repo "$CTRL7"
materialize_crate_file "$CTRL7" "vm/backends/levm/mod.rs"

assert_cargo_passes \
    "Control 7 (ethrex-vm system-call SLOTNUM test)" 1 \
    "backends::levm::system_call_environment_tests::system_call_slotnum_reads_header_slot_number" \
    cargo test --locked --manifest-path "$CTRL7/Cargo.toml" \
        -p ethrex-vm --lib \
        -- --exact backends::levm::system_call_environment_tests::system_call_slotnum_reads_header_slot_number

# ---------------------------------------------------------------------------
# Control 8: ethrex-common gas limit bounds + access list item count (root workspace)
# ---------------------------------------------------------------------------
GAS_LIMIT_TEST="types::block::test::check_gas_limit_is_defined_for_every_pair"
ITEM_COUNT_TEST="types::block_access_list::checkpoint_restore_tests::item_count_follows_any_sequence_of_accesses"
assert_cargo_passes \
    "Control 8 (ethrex-common gas limit bounds + access list item count)" 2 \
    "$GAS_LIMIT_TEST,$ITEM_COUNT_TEST" \
    run_common_unit_tests "$CTRL" "$GAS_LIMIT_TEST" "$ITEM_COUNT_TEST"

# ---------------------------------------------------------------------------
# Control 9: consensus arithmetic, witness attacks and blob base fee past 256 bits, compared
# between the node and both stateless guests
# ---------------------------------------------------------------------------
BLOB_BASE_FEE_TEST="blob_base_fee_past_256_bits_is_one_rule_for_the_node_and_both_guests"
assert_cargo_passes \
    "Control 9 (guest_stateless_and_consensus_math arithmetic oracle + witness attacks + blob base fee past 256 bits)" 3 \
    "p0c6_consensus_arithmetic_exhaustive_boundary_and_fuzz_oracle,p0c6_full_stack_prague_and_osaka_ethrex_guest_revm_parity_and_witness_attacks,$BLOB_BASE_FEE_TEST" \
    cargo test --locked --manifest-path "$CTRL/soundness/Cargo.toml" \
        -p ethrex-soundness-backend-equiv --test guest_stateless_and_consensus_math \
        -- --exact p0c6_consensus_arithmetic_exhaustive_boundary_and_fuzz_oracle \
        p0c6_full_stack_prague_and_osaka_ethrex_guest_revm_parity_and_witness_attacks \
        "$BLOB_BASE_FEE_TEST"

# ---------------------------------------------------------------------------
# Mutant 1a: Protocol-ordering regression in classify_execution InvalidBlock arm
# ---------------------------------------------------------------------------
M1A="$TMP_ROOT/m1a"
setup_isolated_repo "$M1A"
materialize_crate_file "$M1A" "networking/rpc/engine/payload.rs"

python3 - "$M1A/crates/networking/rpc/engine/payload.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        Err(error) if error.is_invalid_block() => {
            warn!(%block_hash, %block_number, "Error executing block: {error}");
            storage
                .set_latest_valid_ancestor(block_hash, latest_valid_hash)
                .await?;
            storage.add_bad_block(rebuild_bad_block()?).await?;"""
new = """        Err(error) if error.is_invalid_block() => {
            warn!(%block_hash, %block_number, "Error executing block: {error}");
            storage.add_bad_block(rebuild_bad_block()?).await?;
            storage
                .set_latest_valid_ancestor(block_hash, latest_valid_hash)
                .await?;"""
assert src.count(old) == 1, f"expected unique InvalidBlock arm in payload.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 1a (Engine API protocol-ordering regression in classify_execution)" \
    "protocol_ordering_anchors_new_payload_persistence_and_reorg" \
    "DRIFT DETECTED (ORDERING VIOLATION)" \
    "crates/networking/rpc/engine/payload.rs::classify_execution" \
    cargo test --locked --manifest-path "$M1A/soundness/Cargo.toml" \
        -p ethrex-soundness-drift-guard --test drift_guard \
        -- --exact protocol_ordering_anchors_new_payload_persistence_and_reorg

# ---------------------------------------------------------------------------
# Mutant 1b: Conditional rollback regression in Store::apply_updates_inner (!wait_for_flush)
# ---------------------------------------------------------------------------
M1B="$TMP_ROOT/m1b"
setup_isolated_repo "$M1B"
materialize_crate_file "$M1B" "storage/store.rs"

python3 - "$M1B/crates/storage/store.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                if let PersistMessage::Block(returned_job) = e.0 {
                    let _ = mutate_block_buffer(&self.block_data_buffer, |b| {
                        b.rollback_staged(&returned_job.staged_entries);
                    });
                }
                self.pending_trie_roots.clear(last_state_root);"""
new = """                if let PersistMessage::Block(returned_job) = e.0 {
                    let _ = mutate_block_buffer(&self.block_data_buffer, |b| {
                        b.rollback_staged(&returned_job.staged_entries);
                    });
                }
                if tracked {
                    self.pending_trie_roots.clear(last_state_root);
                }"""
assert src.count(old) == 1, f"expected unique rollback_staged block in store.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 1b (Conditional pending_trie_roots.clear regression in Store::apply_updates_inner)" \
    "protocol_ordering_anchors_new_payload_persistence_and_reorg" \
    "DRIFT DETECTED (MISSING/CONDITIONAL/DEFERRED ANCHOR)" \
    "crates/storage/store.rs::apply_updates_inner" \
    cargo test --locked --manifest-path "$M1B/soundness/Cargo.toml" \
        -p ethrex-soundness-drift-guard --test drift_guard \
        -- --exact protocol_ordering_anchors_new_payload_persistence_and_reorg

# ---------------------------------------------------------------------------
# Mutant 1c: Conditional rollback hidden INSIDE mutate_block_buffer closure!
# ---------------------------------------------------------------------------
M1C="$TMP_ROOT/m1c"
setup_isolated_repo "$M1C"
materialize_crate_file "$M1C" "storage/store.rs"

python3 - "$M1C/crates/storage/store.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                    let _ = mutate_block_buffer(&self.block_data_buffer, |b| {
                        b.rollback_staged(&returned_job.staged_entries);
                    });"""
new = """                    let _ = mutate_block_buffer(&self.block_data_buffer, |b| {
                        if tracked {
                            b.rollback_staged(&returned_job.staged_entries);
                        }
                    });"""
assert src.count(old) == 1, f"expected unique mutate_block_buffer closure in store.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 1c (Conditional rollback inside mutate_block_buffer closure)" \
    "protocol_ordering_anchors_new_payload_persistence_and_reorg" \
    "DRIFT DETECTED (MISSING/CONDITIONAL/DEFERRED ANCHOR)" \
    "mutate_block_buffer" \
    cargo test --locked --manifest-path "$M1C/soundness/Cargo.toml" \
        -p ethrex-soundness-drift-guard --test drift_guard \
        -- --exact protocol_ordering_anchors_new_payload_persistence_and_reorg

# ---------------------------------------------------------------------------
# Mutant 1d: Reversed branch precedence inside ParentStateNotFound arm!
# ---------------------------------------------------------------------------
M1D="$TMP_ROOT/m1d"
setup_isolated_repo "$M1D"
materialize_crate_file "$M1D" "networking/rpc/engine/payload.rs"

python3 - "$M1D/crates/networking/rpc/engine/payload.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        Err(ChainError::ParentStateNotFound | ChainError::EvmError(EvmError::MissingState(_))) => {
            if reexecuting_canonical_block {
                // Return VALID without touching witness storage inside the shared classifier so
                // neither a witness cache miss nor a witness read/decode failure can fail plain
                // `newPayload` followers; witness callers resolve their witness in their own
                // `try_execute_payload` handler above.
                return Ok(PayloadStatus::valid_with_hash(block_hash));
            }
            if storage
                .get_block_header_by_hash(latest_valid_hash)?
                .is_some()
            {
                debug!(
                    %block_hash,
                    %block_number,
                    parent_hash = %latest_valid_hash,
                    "Parent state unavailable at execution pin; stashing payload as ACCEPTED"
                );
                storage.stash_accepted_block(rebuild_bad_block()?).await?;
                return not_executed_payload_status(&storage, latest_valid_hash).await;
            }"""
new = """        Err(ChainError::ParentStateNotFound | ChainError::EvmError(EvmError::MissingState(_))) => {
            if storage
                .get_block_header_by_hash(latest_valid_hash)?
                .is_some()
            {
                debug!(
                    %block_hash,
                    %block_number,
                    parent_hash = %latest_valid_hash,
                    "Parent state unavailable at execution pin; stashing payload as ACCEPTED"
                );
                storage.stash_accepted_block(rebuild_bad_block()?).await?;
                return not_executed_payload_status(&storage, latest_valid_hash).await;
            }
            if reexecuting_canonical_block {
                return Ok(PayloadStatus::valid_with_hash(block_hash));
            }"""
assert src.count(old) == 1, f"expected unique ParentStateNotFound arm in payload.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 1d (Reversed ParentStateNotFound branch precedence in classify_execution)" \
    "protocol_ordering_anchors_new_payload_persistence_and_reorg" \
    "DRIFT DETECTED (ORDERING VIOLATION)" \
    "ParentStateNotFound precedence" \
    cargo test --locked --manifest-path "$M1D/soundness/Cargo.toml" \
        -p ethrex-soundness-drift-guard --test drift_guard \
        -- --exact protocol_ordering_anchors_new_payload_persistence_and_reorg

# ---------------------------------------------------------------------------
# Mutant 2: Missing TLA+ safety invariant in EngineApiAndReorgCoherence.cfg
# ---------------------------------------------------------------------------
M2="$TMP_ROOT/m2"
setup_isolated_repo "$M2"
grep -Fv 'NeverValidBeforeVerifiedRoot' "$M2/soundness/tla/EngineApiAndReorgCoherence.cfg" > "$M2/soundness/tla/EngineApiAndReorgCoherence.cfg.tmp"
mv "$M2/soundness/tla/EngineApiAndReorgCoherence.cfg.tmp" "$M2/soundness/tla/EngineApiAndReorgCoherence.cfg"

assert_cargo_killed \
    "Mutant 2 (Missing TLA+ safety invariant in .cfg)" \
    "bidirectional_tla_spec_and_rust_registry_lock" \
    "DRIFT DETECTED: INVARIANT set" \
    "" \
    cargo test --locked --manifest-path "$M2/soundness/Cargo.toml" \
        -p ethrex-soundness-drift-guard --test drift_guard \
        -- --exact bidirectional_tla_spec_and_rust_registry_lock

# ---------------------------------------------------------------------------
# Mutant 3a: Drop ONLY the live/staging/submission prerequisite from ReturnValid in Rust BFS
# ---------------------------------------------------------------------------
M3A="$TMP_ROOT/m3a"
setup_isolated_repo "$M3A"
python3 - "$M3A/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                if !self.active_submitted && !materialized_validated && !canonical_fallback {
                    return None;
                }"""
new = """                let _ = (materialized_validated, canonical_fallback);
                if (self.verified_history & bm) == 0 {
                    return None;
                }"""
assert src.count(old) == 1, f"expected unique ReturnValid guard in soundness/tla/src/lib.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3a (ReturnValid without submission/layer proof in Rust TLA+ BFS)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (NeverValidBeforeVerifiedRoot)" \
    "" \
    cargo test --locked --manifest-path "$M3A/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3e-1: Drop ONLY pending_fill_epoch == cache_epoch (keep pending_fill_valid!)
#              Proves epoch check is non-redundant on unsaturated 0->1 bumps!
# ---------------------------------------------------------------------------
M3E1="$TMP_ROOT/m3e1"
setup_isolated_repo "$M3E1"
python3 - "$M3E1/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                if self.flat_cache_valid
                    && self.pending_fill_epoch == self.cache_epoch
                    && self.pending_fill_valid
                {
                    next.flat_cache_slot_val = self.pending_fill_val;
                }"""
new = """                if self.flat_cache_valid && self.pending_fill_valid {
                    next.flat_cache_slot_val = self.pending_fill_val;
                }"""
assert src.count(old) == 1, f"expected unique FinishCacheFill guard in soundness/tla/src/lib.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3e-1 (Epoch-only guard removed in FinishCacheFill while keeping pending_fill_valid)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (ReorgNeverLeaksStaleState)" \
    "after FinishCacheFill" \
    cargo test --locked --manifest-path "$M3E1/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3e-2: Drop ONLY pending_fill_valid (keep pending_fill_epoch == cache_epoch!)
#              Proves saturation ABA guard is non-redundant at MAX_EPOCH!
# ---------------------------------------------------------------------------
M3E2="$TMP_ROOT/m3e2"
setup_isolated_repo "$M3E2"
python3 - "$M3E2/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                if self.flat_cache_valid
                    && self.pending_fill_epoch == self.cache_epoch
                    && self.pending_fill_valid
                {
                    next.flat_cache_slot_val = self.pending_fill_val;
                }"""
new = """                if self.flat_cache_valid && self.pending_fill_epoch == self.cache_epoch {
                    next.flat_cache_slot_val = self.pending_fill_val;
                }"""
assert src.count(old) == 1, f"expected unique FinishCacheFill guard in soundness/tla/src/lib.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3e-2 (Saturation ABA guard removed in FinishCacheFill while keeping epoch check)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (ReorgNeverLeaksStaleState)" \
    "after FinishCacheFill" \
    cargo test --locked --manifest-path "$M3E2/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3f-1: Drop overlay ONLY in DeepReorgComplete -> killed at DeepReorgComplete!
# ---------------------------------------------------------------------------
M3F1="$TMP_ROOT/m3f1"
setup_isolated_repo "$M3F1"
python3 - "$M3F1/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                    next.reorg_overlay_active = true;
                    next.reorg_marker_active = true;"""
new = """                    next.reorg_overlay_active = false;
                    next.reorg_marker_active = true;"""
assert src.count(old) == 1, f"expected unique DeepReorgComplete overlay assignment, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3f-1 (Missing overlay in DeepReorgComplete ONLY)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (HeadAlwaysReadable)" \
    "after DeepReorgComplete" \
    cargo test --locked --manifest-path "$M3F1/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3f-2: Drop overlay restoration ONLY in Recover -> killed at Recover!
# ---------------------------------------------------------------------------
M3F2="$TMP_ROOT/m3f2"
setup_isolated_repo "$M3F2"
python3 - "$M3F2/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                next.reorg_overlay_active = marker_valid;"""
new = """                next.reorg_overlay_active = false;"""
assert src.count(old) == 1, f"expected unique Recover overlay assignment, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3f-2 (Missing overlay restoration in Recover ONLY)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (HeadAlwaysReadable)" \
    "after Recover" \
    cargo test --locked --manifest-path "$M3F2/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3g: Wrong recovery head (`disk_trie_root`) in Recover -> killed non-circularly!
# ---------------------------------------------------------------------------
M3G="$TMP_ROOT/m3g"
setup_isolated_repo "$M3G"
python3 - "$M3G/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """            EngineApiAction::Recover => {
                if !self.crashed {
                    return None;
                }
                let rec_head = self.walk_durable_head();"""
new = """            EngineApiAction::Recover => {
                if !self.crashed {
                    return None;
                }
                let rec_head = self.disk_trie_root;"""
assert src.count(old) == 1, f"expected unique Recover rec_head binding, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3g (Non-circular recovery head bug selecting disk_trie_root in Recover)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (CrashRecoversExactLastDurableHead)" \
    "after Recover" \
    cargo test --locked --manifest-path "$M3G/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3h: Omit durable flushed_upto rewrite in Recover -> killed by recovery postcondition!
# ---------------------------------------------------------------------------
M3H="$TMP_ROOT/m3h"
setup_isolated_repo "$M3H"
python3 - "$M3H/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                next.flushed_upto = rec_h;"""
new = """                next.flushed_upto = self.flushed_upto;"""
assert src.count(old) == 1, f"expected unique Recover flushed_upto rewrite, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3h (Omitted durable flushed_upto rewrite in Recover)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (CrashRecoversExactLastDurableHead)" \
    "after Recover" \
    cargo test --locked --manifest-path "$M3H/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3i: Simulate the real production bug at crates/storage/store.rs:11652
#            (`abort_reorg` early-returns on Ping's deferred flush error BEFORE
#            clearing TrieLayerCache -> leftover unmarkered volatile overlay +
#            layer lets shallow FCU canonicalize without DeepReorgMarker -> crash
#            violates HeadAlwaysReadable after Recover!)
# ---------------------------------------------------------------------------
M3I="$TMP_ROOT/m3i"
setup_isolated_repo "$M3I"
python3 - "$M3I/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                if self.reorg_is_overlay {
                    let ne = self.next_epoch(max_epoch);
                    if self.reorg_marker_active
                        && !is_ancestor(self.disk_trie_root, self.canon_head())
                    {
                        next.reorg_overlay_active = true;
                        next.reorg_pivot = self.marker_pivot;
                    } else {
                        next.reorg_overlay_active = false;
                        next.reorg_pivot = 0;
                    }
                    next.layer_order = [0, 0, 0];
                    next.layer_len = 0;
                    next.validated_live = 0;
                    next.cache_epoch = ne;
                    next.flat_cache_valid = false;
                    next.flat_cache_tip = 0;
                    next.flat_cache_slot_val = 0;
                    next.flat_cache_epoch = ne;
                    next.pending_fill_valid = self.next_pending_fill_valid(max_epoch);
                }"""
new = """                if self.reorg_is_overlay {
                    // BUG (exact store.rs:11652 + fork_choice.rs:1057-1060):
                    // abort_reorg early-returns on Ping's deferred flush error BEFORE
                    // wiping TrieLayerCache, while AbortReorgGuard::drop STILL calls
                    // blockchain.clear_flat_state_cache()!
                    let ne = self.next_epoch(max_epoch);
                    next.cache_epoch = ne;
                    next.flat_cache_valid = false;
                    next.flat_cache_tip = 0;
                    next.flat_cache_slot_val = 0;
                    next.flat_cache_epoch = ne;
                    next.pending_fill_valid = self.next_pending_fill_valid(max_epoch);
                }"""
# DeepReorgAbort and DeepReorgAbortOnFlushError share this identical overlay cleanup block;
# replace ONLY the second occurrence (DeepReorgAbortOnFlushError)!
assert src.count(old) == 2, f"expected 2 identical overlay abort blocks, found {src.count(old)}"
first = src.index(old)
second = src.index(old, first + len(old))
open(p, "w").write(src[:second] + new + src[second + len(old):])
PY

assert_cargo_killed \
    "Mutant 3i (Real store.rs:11652 abort_reorg early-return leaving unmarkered overlay live)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (HeadAlwaysReadable)" \
    "after Recover" \
    cargo test --locked --manifest-path "$M3I/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3j: Simulate the real production P0.C7 bug at crates/storage/store.rs:12294-12348
#            + crates/blockchain/fork_choice.rs:18-24, 171, 286-309, 429-459:
#            `anchor_to_durable_head` reanchors `LatestBlockNumber` on crash recovery
#            WITHOUT deleting `CANONICAL_BLOCK_HASHES[(head+1)..=latest]` -> after height-1
#            reorg `FCU(1)` retains `[1, 3, 0]`, once block 3's state is extendable again,
#            shallow `FCU(3)` sees `is_canonical(2, 3)` and advances `LatestBlockNumber = 2`
#            with disjoint canonical chain `[1, 3, 0]`!
# ---------------------------------------------------------------------------
M3J="$TMP_ROOT/m3j"
setup_isolated_repo "$M3J"
python3 - "$M3J/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                let new_canon = [
                    if rec_h >= 1 { self.canonical[0] } else { 0 },
                    if rec_h >= 2 { self.canonical[1] } else { 0 },
                    0,
                ];"""
new = """                // BUG (matching store.rs:12330-12335): retain stale canonical entries > rec_h!
                let new_canon = self.canonical;"""
assert src.count(old) == 1, f"expected unique Recover new_canon cleanup, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3j (Real store.rs:12330-12335 stale canonical retention producing disjoint chain [1,3,0])" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (HeadNeverAdvancesPastUnverifiedBlock)" \
    "after ForkchoiceUpdate(3)" \
    cargo test --locked --manifest-path "$M3J/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3k: Simulate the real production P0.C8 bug at crates/storage/layering.rs:2244-2258
#            + crates/blockchain/fork_choice.rs:809-822 + crates/storage/store.rs:11644-11661:
#            `abort_reorg` unconditionally wipes the overlay to None after an aborted nested
#            deep reorg, leaving CanonHead=2 stranded on disk=3 (`HeadAlwaysReadable` violated)!
# ---------------------------------------------------------------------------
M3K="$TMP_ROOT/m3k"
setup_isolated_repo "$M3K"
python3 - "$M3K/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                    if self.reorg_marker_active
                        && !is_ancestor(self.disk_trie_root, self.canon_head())
                    {
                        next.reorg_overlay_active = true;
                        next.reorg_pivot = self.marker_pivot;
                    } else {
                        next.reorg_overlay_active = false;
                        next.reorg_pivot = 0;
                    }"""
new = """                    // BUG (exact store.rs:11644-11661): unconditionally wipe overlay to None!
                    next.reorg_overlay_active = false;
                    next.reorg_pivot = 0;"""
assert src.count(old) == 2, f"expected 2 P0.C8 overlay-restore blocks, found {src.count(old)}"
# Replace ONLY the first occurrence (DeepReorgAbort) so we isolate the clean abort path!
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3k (Real store.rs:11644-11661 P0.C8 nested overlay abort stranding CanonHead)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (HeadAlwaysReadable)" \
    "after DeepReorgAbort" \
    cargo test --locked --manifest-path "$M3K/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3l: Simulate the real production P0.C9 bug at crates/storage/store.rs:15771-15777,
#            15934-15935, 16444-16450 + crates/storage/reorg_marker.rs:144-150:
#            an ordinary disk-rooted commit after an overlay abort (`trie.overlay().is_none()`)
#            fails to delete durable `DEEP_REORG_MARKER_KEY` (`marker_old_tip = 2`), so disk
#            advances to 3 while marker still names old tip 2 -> `Recover` fails verify!
# ---------------------------------------------------------------------------
M3L="$TMP_ROOT/m3l"
setup_isolated_repo "$M3L"
python3 - "$M3L/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                next.reorg_marker_active = false;
                next.marker_pivot = 0;
                next.marker_old_tip = 0;
                next.reorg_overlay_active = false;
                next.reorg_pivot = 0;"""
new = """                // BUG (exact store.rs:15776, 15934-15935, 16444): only delete durable marker
                // when `trie.overlay().is_some()` (retaining stale marker after overlay abort!).
                if self.reorg_overlay_active {
                    next.reorg_marker_active = false;
                    next.marker_pivot = 0;
                    next.marker_old_tip = 0;
                }
                next.reorg_overlay_active = false;
                next.reorg_pivot = 0;"""
assert src.count(old) == 1, f"expected unique ReconcileReorgMarker cleanup block, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3l (Real store.rs:15776,15934,16444 P0.C9 post-abort commit leaving stale marker)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (CrashRecoversExactLastDurableHead)" \
    "after Recover" \
    cargo test --locked --manifest-path "$M3L/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutant 3m: Simulate the real production P0.C10 bug at crates/storage/store.rs:5250-5261,
#            12337: writing `DEEP_REORG_MARKER_KEY` at `reorg_pivot` without ensuring
#            `flushed_upto >= Height[reorg_pivot]` lets a subsequent crash clamp
#            `rec_head = 0` strictly below `reorg_pivot = 2`, stranding `CanonHead`!
# ---------------------------------------------------------------------------
M3M="$TMP_ROOT/m3m"
setup_isolated_repo "$M3M"
python3 - "$M3M/soundness/tla/src/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                    let pivot_h = height_of(self.reorg_pivot);
                    if next.flushed_upto < pivot_h {
                        next.flushed_upto = pivot_h;
                    }
                    if next.buf_flushed_upto < pivot_h {
                        next.buf_flushed_upto = pivot_h;
                    }"""
new = """                    // BUG (exact store.rs:5250-5261): write marker without pinning flushed_upto >= pivot!"""
assert src.count(old) == 1, f"expected unique P0.C10 flushed_upto floor block, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 3m (Real store.rs:5250-5261,12337 P0.C10 marker written with flushed_upto < pivot)" \
    "tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence" \
    "INVARIANT VIOLATION (HeadAlwaysReadable)" \
    "after Recover" \
    cargo test --locked --manifest-path "$M3M/soundness/Cargo.toml" \
        -p ethrex-soundness-tla --lib \
        -- --exact tests::tla_exhaustive_bfs_engine_api_and_reorg_coherence

# ---------------------------------------------------------------------------
# Mutants 3b, 3c, 3d: Real TLC safety (staging) & ISOLATED temporal properties!
# ---------------------------------------------------------------------------
TLC_MUTANTS_RUN=0
if [[ "$HAS_TLC" == "1" ]]; then
    M3B="$TMP_ROOT/m3b"
    setup_isolated_repo "$M3B"
    python3 - "$M3B/soundness/tla/EngineApiAndReorgCoherence.tla" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    /\\ activePayload = b
    /\\ stagingInFlight # b
    /\\ ( activeSubmitted
         \\/ (HasBlockData(b) /\\ Materialized(b) /\\ b \\notin pendingTrie /\\ BlockValidated(b))
         \\/ (HasBlockData(b) /\\ IsCanonical(canonical, b) /\\ b \\notin pendingTrie /\\ ParentUnavailable(Parent[b])) )"""
new = """    /\\ activePayload = b
    /\\ b \\in verifiedHistory
    /\\ stagingInFlight # b"""
assert src.count(old) == 1, f"expected unique ReturnValid guard in .tla, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY
    assert_tlc_killed \
        "Mutant 3b (ReturnValid without submission/layer proof in TLA+ TLC)" \
        "Invariant NeverValidBeforeVerifiedRoot is violated" \
        "" \
        bash "$RUN_TLC" "$M3B/soundness/tla/EngineApiAndReorgCoherence.tla" "$M3B/soundness/tla/EngineApiAndReorgCoherence.cfg"

    M3C="$TMP_ROOT/m3c"
    setup_isolated_repo "$M3C"
    grep -Fv 'CrashAlwaysRecovers' "$M3C/soundness/tla/EngineApiAndReorgCoherence.cfg" > "$M3C/soundness/tla/EngineApiAndReorgCoherence.cfg.tmp"
    mv "$M3C/soundness/tla/EngineApiAndReorgCoherence.cfg.tmp" "$M3C/soundness/tla/EngineApiAndReorgCoherence.cfg"
    python3 - "$M3C/soundness/tla/EngineApiAndReorgCoherence.tla" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """Fairness ==
    /\\ WF_vars(PersistInstallLayer)
    /\\ WF_vars(PersistFlushHeaders)
    /\\ WF_vars(DeepReorgStep)
    /\\ WF_vars(DeepReorgComplete)
    /\\ WF_vars(DeepReorgAbortOnFlushError)
    /\\ WF_vars(Recover)"""
new = """Fairness ==
    /\\ WF_vars(PersistInstallLayer)
    /\\ WF_vars(PersistFlushHeaders)
    /\\ WF_vars(DeepReorgStep)
    /\\ WF_vars(DeepReorgAbortOnFlushError)
    /\\ WF_vars(Recover)"""
assert src.count(old) == 1, f"expected unique Fairness definition in .tla, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY
    assert_tlc_killed \
        "Mutant 3c (Isolated ReorgAlwaysCompletesOrRecovers without WF_vars(DeepReorgComplete))" \
        "Temporal properties were violated" \
        "reorgInProgress = TRUE" \
        bash "$RUN_TLC" "$M3C/soundness/tla/EngineApiAndReorgCoherence.tla" "$M3C/soundness/tla/EngineApiAndReorgCoherence.cfg"

    M3D="$TMP_ROOT/m3d"
    setup_isolated_repo "$M3D"
    grep -Fv 'ReorgAlwaysCompletesOrRecovers' "$M3D/soundness/tla/EngineApiAndReorgCoherence.cfg" > "$M3D/soundness/tla/EngineApiAndReorgCoherence.cfg.tmp"
    mv "$M3D/soundness/tla/EngineApiAndReorgCoherence.cfg.tmp" "$M3D/soundness/tla/EngineApiAndReorgCoherence.cfg"
    python3 - "$M3D/soundness/tla/EngineApiAndReorgCoherence.tla" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """Fairness ==
    /\\ WF_vars(PersistInstallLayer)
    /\\ WF_vars(PersistFlushHeaders)
    /\\ WF_vars(DeepReorgStep)
    /\\ WF_vars(DeepReorgComplete)
    /\\ WF_vars(DeepReorgAbortOnFlushError)
    /\\ WF_vars(Recover)"""
new = """Fairness ==
    /\\ WF_vars(PersistInstallLayer)
    /\\ WF_vars(PersistFlushHeaders)
    /\\ WF_vars(DeepReorgStep)
    /\\ WF_vars(DeepReorgComplete)
    /\\ WF_vars(DeepReorgAbortOnFlushError)"""
assert src.count(old) == 1, f"expected unique Fairness definition in .tla, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY
    assert_tlc_killed \
        "Mutant 3d (Isolated CrashAlwaysRecovers without WF_vars(Recover))" \
        "Temporal properties were violated" \
        "crashed = TRUE" \
        bash "$RUN_TLC" "$M3D/soundness/tla/EngineApiAndReorgCoherence.tla" "$M3D/soundness/tla/EngineApiAndReorgCoherence.cfg"
    TLC_MUTANTS_RUN=1
else
    echo "SKIPPED: Mutants 3b, 3c, 3d (TLC not found; set REQUIRE_TLC=1 to fail closed)"
fi

# ---------------------------------------------------------------------------
# Mutant 4: Real production FlatStateCache slot corruption in crates/blockchain/flat_state_cache.rs
# ---------------------------------------------------------------------------
M4="$TMP_ROOT/m4"
setup_isolated_repo "$M4"
materialize_crate_file "$M4" "blockchain/flat_state_cache.rs"

python3 - "$M4/crates/blockchain/flat_state_cache.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                let entry = SlotEntry {
                    address: address.0,
                    wipe_gen: gens.get(&address).copied().unwrap_or(0),
                    slot: key.0,
                    value: value.0,
                };"""
new = """                let entry = SlotEntry {
                    address: address.0,
                    wipe_gen: gens.get(&address).copied().unwrap_or(0),
                    slot: key.0,
                    value: (value ^ U256::from(1u64)).0,
                };"""
assert src.count(old) == 1, f"expected unique apply_slots SlotEntry in flat_state_cache.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 4 (Real FlatStateCache slot corruption in crates/blockchain/flat_state_cache.rs)" \
    "prague_optimized_pipeline_matches_naive_serial_across_block_n_and_n_plus_1" \
    "optimized add_block_pipeline N+1 failed" \
    "World State Root does not match" \
    cargo test --locked --manifest-path "$M4/soundness/Cargo.toml" \
        -p ethrex-soundness-parallel-equiv --test parallel_equiv \
        -- --exact prague_optimized_pipeline_matches_naive_serial_across_block_n_and_n_plus_1

# ---------------------------------------------------------------------------
# Mutant 5: EIP-6110 deposit offset/size words compared on their low 4 bytes only
# ---------------------------------------------------------------------------
M5="$TMP_ROOT/m5"
setup_isolated_repo "$M5"
materialize_crate_file "$M5" "common/types/requests.rs"

python3 - "$M5/crates/common/types/requests.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        // An offset or a size is a 32-byte big-endian word, so its high bytes count too.
        let word = |value: u32| {
            let mut word = [0u8; WORD];
            word[U32_TAIL..].copy_from_slice(&value.to_be_bytes());
            word
        };

        // Validate Offsets & Sizes (full 32-byte big-endian uint256 per EIP-6110)
        for (i, (expected_offset, expected_size)) in OFFSETS.into_iter().zip(SIZES).enumerate() {
            let offset = fixed_bytes::<WORD>(data, i * WORD)?;
            let size = fixed_bytes::<WORD>(data, expected_offset as usize)?;
            if offset != word(expected_offset) || size != word(expected_size) {
                return None;
            }
        }"""
new = """        // Validate Offsets & Sizes
        for (i, (expected_offset, expected_size)) in OFFSETS.into_iter().zip(SIZES).enumerate() {
            let offset = fixed_bytes::<WORD>(data, i * WORD)?;
            let size = fixed_bytes::<WORD>(data, expected_offset as usize)?;
            if offset[U32_TAIL..] != expected_offset.to_be_bytes()
                || size[U32_TAIL..] != expected_size.to_be_bytes()
            {
                return None;
            }
        }"""
assert src.count(old) == 1, f"expected unique offset/size word check in requests.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-common"
assert_cargo_killed \
    "Mutant 5 (EIP-6110 deposit offset/size words compared on their low 4 bytes only)" \
    "types::requests::tests::deposit_event_with_any_bit_flipped_in_an_offset_or_size_word_is_rejected" \
    "field 0: offset word with bit 0 flipped" \
    "crates/common/types/requests.rs" \
    cargo test --locked --manifest-path "$M5/Cargo.toml" \
        -p ethrex-common --lib \
        -- --exact types::requests::tests::deposit_event_with_any_bit_flipped_in_an_offset_or_size_word_is_rejected

# ---------------------------------------------------------------------------
# Mutant 6: finality read after a reorg's replay placed on the chain by height alone
# ---------------------------------------------------------------------------
M6="$TMP_ROOT/m6"
setup_isolated_repo "$M6"
materialize_crate_file "$M6" "blockchain/fork_choice.rs"

python3 - "$M6/crates/blockchain/fork_choice.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        let on_chain = if header.number <= pivot_number {
            is_canonical(store, header.number, hash)?
        } else {
            block == head || branch.contains(&block)
        };"""
new = """        let on_chain = header.number <= head.0;"""
assert src.count(old) == 1, f"expected unique replayed-chain membership check in fork_choice.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 6 (finality read after a reorg's replay placed on the chain by height alone)" \
    "fork_choice::fork_choice_soundness_tests::branch_replay_rejects_a_finalized_block_stored_on_another_branch_during_the_replay" \
    "got: Ok(" \
    "fork_choice_soundness_tests.rs" \
    cargo test --locked --manifest-path "$M6/Cargo.toml" \
        -p ethrex-blockchain --lib \
        -- --exact fork_choice::fork_choice_soundness_tests::branch_replay_rejects_a_finalized_block_stored_on_another_branch_during_the_replay

# ---------------------------------------------------------------------------
# Mutant 5a: EthrexDB checkpoint seals its superblock without the archive pre-commit
# ---------------------------------------------------------------------------
M5A="$TMP_ROOT/m5a"
setup_isolated_repo "$M5A"
materialize_crate_file "$M5A" "storage/backend/ethrexdb_hybrid.rs"

python3 - "$M5A/crates/storage/backend/ethrexdb_hybrid.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        let token = archive
            .map(|hook| hook.before_superblock_seal(&seal))
            .transpose()?;"""
new = """        let token = archive.map(|_| crate::api::ArchiveSealToken::default());"""
assert src.count(old) == 1, f"expected unique before_superblock_seal call in ethrexdb_hybrid.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5a (EthrexDB checkpoint seals its superblock without the archive pre-commit)" \
    "archive_protocol_ordering_and_safety_anchors" \
    "DRIFT DETECTED (MISSING ANCHOR)" \
    "before_superblock_seal" \
    cargo test --locked --manifest-path "$M5A/soundness/Cargo.toml" \
        -p ethrex-soundness-drift-guard --test drift_guard \
        -- --exact archive_protocol_ordering_and_safety_anchors

# ---------------------------------------------------------------------------
# Mutant 5b: Missing prefix boundary check in packed_history::delete_legacy_receipts_v2
# ---------------------------------------------------------------------------
M5B="$TMP_ROOT/m5b"
setup_isolated_repo "$M5B"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-storage-"* \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-archive-"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_storage"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_archive"*
materialize_crate_file "$M5B" "storage/packed_history.rs"

python3 - "$M5B/crates/storage/packed_history.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    for result in read.prefix_iterator(RECEIPTS_V2, prefix)? {
        let (key, _) = result?;
        if !key.starts_with(prefix) {
            break;
        }
        tx.delete(RECEIPTS_V2, &key)?;
    }"""
new = """    for result in read.prefix_iterator(RECEIPTS_V2, prefix)? {
        let (key, _) = result?;
        tx.delete(RECEIPTS_V2, &key)?;
    }"""
assert src.count(old) == 1, f"expected unique delete_legacy_receipts_v2 prefix guard, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5b (Missing prefix guard in packed_history::delete_legacy_receipts_v2)" \
    "archive_packed_history_vs_legacy_and_mutations_equiv" \
    "adjacent higher-hash legacy RECEIPTS_V2 sibling MUST NOT be deleted" \
    "" \
    cargo test --locked --manifest-path "$M5B/soundness/Cargo.toml" \
        -p ethrex-soundness-archive-equiv --test archive_equiv \
        -- --exact archive_packed_history_vs_legacy_and_mutations_equiv

# ---------------------------------------------------------------------------
# Mutant 5c: Missing pruned-block stop guard in RLPx fetch_receipts_bounded_sync
# ---------------------------------------------------------------------------
M5C="$TMP_ROOT/m5c"
setup_isolated_repo "$M5C"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-p2p-"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_p2p"*
materialize_crate_file "$M5C" "networking/p2p/rlpx/connection/server.rs"

python3 - "$M5C/crates/networking/p2p/rlpx/connection/server.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        if block_receipts.is_empty()
            && payload_pruned_sync(storage, *hash).map_err(BlockingRunError::Work)?
        {
            break;
        }"""
new = """        let _ = payload_pruned_sync(storage, *hash);"""
assert src.count(old) == 1, f"expected unique payload_pruned_sync guard in fetch_receipts_bounded_sync, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-p2p"
assert_cargo_killed \
    "Mutant 5c (Missing pruned-block stop guard in RLPx fetch_receipts_bounded_sync)" \
    "archive_post_merge_retention_and_rlpx_pruned_boundary_equiv" \
    "eth/68 receipts must stop before pruned block 2" \
    "" \
    cargo test --locked --manifest-path "$M5C/soundness/Cargo.toml" \
        -p ethrex-soundness-archive-equiv --test archive_equiv \
        -- --exact archive_post_merge_retention_and_rlpx_pruned_boundary_equiv

# ---------------------------------------------------------------------------
# Mutant 5d: Skip SHA-256 verification before atomic publish in snapshot_sync.rs
# ---------------------------------------------------------------------------
M5D="$TMP_ROOT/m5d"
setup_isolated_repo "$M5D"
forget_builds_of ethrex-archive
materialize_repo_file "$M5D" "tooling" "archive/src/snapshot_sync.rs"

python3 - "$M5D/tooling/archive/src/snapshot_sync.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        if actual_sha != expected_sha_for_thread {"""
new = """        if false { // planted bug: skip SHA-256 verification before atomic rename"""
assert src.count(old) == 1, f"expected unique SHA-256 check in snapshot_sync.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-archive"
assert_cargo_killed \
    "Mutant 5d (Missing SHA-256 verification before atomic publish in snapshot_sync.rs)" \
    "snapshot_sync::tests::a_replaced_file_is_whole_and_a_wrong_one_replaces_nothing" \
    "wrong digest" \
    "" \
    cargo test --locked --manifest-path "$M5D/Cargo.toml" \
        -p ethrex-archive --lib \
        -- --exact snapshot_sync::tests::a_replaced_file_is_whole_and_a_wrong_one_replaces_nothing

# ---------------------------------------------------------------------------
# Mutant 5e: Skip bytecode Keccak check in HyperSync witness verifier
# ---------------------------------------------------------------------------
M5E="$TMP_ROOT/m5e"
setup_isolated_repo "$M5E"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-archive-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-archive"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_archive"*
materialize_repo_file "$M5E" "tooling" "archive/src/hypersync/witness.rs"

python3 - "$M5E/tooling/archive/src/hypersync/witness.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """            if actual_hash != acct.code_hash {"""
new = """            if false { // planted bug: accept forged contract bytecode"""
assert src.count(old) == 1, f"expected unique code_hash check in witness.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-archive"
assert_cargo_killed \
    "Mutant 5e (Missing bytecode Keccak check in HyperSync witness.rs)" \
    "hypersync_verified_remote_witness_failover_and_hybrid_view" \
    "corrupt_code MUST be rejected fail-closed" \
    "" \
    cargo test --locked --manifest-path "$M5E/Cargo.toml" \
        -p ethrex-archive --test hypersync \
        -- --exact hypersync_verified_remote_witness_failover_and_hybrid_view

# ---------------------------------------------------------------------------
# Mutant 5f: Skip full 32-byte tx_hash verification in CompactTxLocator::locate_verified
# ---------------------------------------------------------------------------
M5F="$TMP_ROOT/m5f"
setup_isolated_repo "$M5F"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-archive-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-archive"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_archive"*
materialize_repo_file "$M5F" "tooling" "archive/src/hypersync/tx_locator.rs"

python3 - "$M5F/tooling/archive/src/hypersync/tx_locator.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """            if let Some(actual_hash) = fetch_tx_hash(cand.block_number, cand.tx_index)?
                && actual_hash == tx_hash
            {"""
new = """            if fetch_tx_hash(cand.block_number, cand.tx_index)?.is_some() { // planted bug: skip 32-byte hash check"""
assert src.count(old) == 1, f"expected unique full-hash check in tx_locator.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-archive"
assert_cargo_killed \
    "Mutant 5f (Missing full 32-byte hash verification in CompactTxLocator::locate_verified)" \
    "hypersync_compact_tx_locator_and_72bit_collision_defense" \
    "assertion" \
    "" \
    cargo test --locked --manifest-path "$M5F/Cargo.toml" \
        -p ethrex-archive --test hypersync \
        -- --exact hypersync_compact_tx_locator_and_72bit_collision_defense

# ---------------------------------------------------------------------------
# Mutant 5g: Skip frame SHA-256 check in HistoryFileReader (crates/storage/history_file.rs)
# ---------------------------------------------------------------------------
M5G="$TMP_ROOT/m5g"
setup_isolated_repo "$M5G"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-storage-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-storage"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_storage"*
materialize_crate_file "$M5G" "storage/history_file.rs"

python3 - "$M5G/crates/storage/history_file.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        if actual_sha.as_slice() != entry.frame_sha256 {"""
new = """        if false { // planted bug: skip HistoryFileV1 compressed frame SHA-256 verification"""
assert src.count(old) == 1, f"expected unique frame_sha256 check in history_file.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5g (Missing frame SHA-256 check in HistoryFileReader)" \
    "history_file::tests::history_file_v1_rejects_bitflip_and_truncation_fail_closed" \
    "expected frame SHA-256 mismatch" \
    "" \
    cargo test --locked --manifest-path "$M5G/Cargo.toml" \
        -p ethrex-storage --lib \
        -- --exact history_file::tests::history_file_v1_rejects_bitflip_and_truncation_fail_closed

# ---------------------------------------------------------------------------
# Mutant 5h: Skip page CRC32 check in CompactTxLocatorV2 (crates/storage/tx_locator_v2.rs)
# ---------------------------------------------------------------------------
M5H="$TMP_ROOT/m5h"
setup_isolated_repo "$M5H"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-storage-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-storage"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_storage"*
materialize_crate_file "$M5H" "storage/tx_locator_v2.rs"

python3 - "$M5H/crates/storage/tx_locator_v2.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    if actual_crc != fence.page_crc32 {"""
new = """    if false { // planted bug: skip 16 KiB page CRC32 verification on pread lookup"""
assert src.count(old) == 1, f"expected unique page_crc32 check in tx_locator_v2.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5h (Missing 16 KiB page CRC32 check in CompactTxLocatorV2)" \
    "tx_locator_v2::tests::locator_v2_rejects_missing_block_and_page_bitflip_fail_closed" \
    "assertion" \
    "" \
    cargo test --locked --manifest-path "$M5H/Cargo.toml" \
        -p ethrex-storage --lib \
        -- --exact tx_locator_v2::tests::locator_v2_rejects_missing_block_and_page_bitflip_fail_closed

# ---------------------------------------------------------------------------
# Mutant 5i: Drop parent_hash seam check in HistorySegmentRouter (history_router.rs)
# ---------------------------------------------------------------------------
M5I="$TMP_ROOT/m5i"
setup_isolated_repo "$M5I"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-storage-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-storage"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_storage"*
materialize_crate_file "$M5I" "storage/history_router.rs"

python3 - "$M5I/crates/storage/history_router.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """            if seg.parent_hash != prev.last_hash {"""
new = """            if false { // planted bug: allow disjoint history segment seam with mismatched parent_hash"""
assert src.count(old) == 1, f"expected unique parent_hash seam check in history_router.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5i (Missing parent_hash seam check in HistorySegmentRouter)" \
    "history_router::tests::router_rejects_swapped_or_gapped_segments_fail_closed" \
    "assertion failed: publish_history_generation(dir.path(), &broken, false).is_err()" \
    "" \
    cargo test --locked --manifest-path "$M5I/Cargo.toml" \
        -p ethrex-storage --lib \
        -- --exact history_router::tests::router_rejects_swapped_or_gapped_segments_fail_closed

# ---------------------------------------------------------------------------
# Mutant 5j: Drop genesis #0 protection during O(1) history pruning (history_router.rs)
# ---------------------------------------------------------------------------
M5J="$TMP_ROOT/m5j"
setup_isolated_repo "$M5J"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-storage-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-storage"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_storage"*
materialize_crate_file "$M5J" "storage/history_router.rs"

python3 - "$M5J/crates/storage/history_router.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        if seg.first_block >= LOWEST_PRUNABLE_BLOCK && seg.last_block < effective_barrier {"""
new = """        if seg.last_block < effective_barrier { // planted bug: allow pruning genesis segment #0"""
assert src.count(old) == 1, f"expected unique LOWEST_PRUNABLE_BLOCK guard in history_router.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5j (Missing genesis #0 preservation guard in prune_mounted_segments_below)" \
    "history_router::tests::router_mounts_disjoint_segments_and_prunes_with_o1_unlink_preserving_genesis" \
    'left: ["seg0", "seg1"]' \
    'right: ["seg1"]' \
    cargo test --locked --manifest-path "$M5J/Cargo.toml" \
        -p ethrex-storage --lib \
        -- --exact history_router::tests::router_mounts_disjoint_segments_and_prunes_with_o1_unlink_preserving_genesis

# ---------------------------------------------------------------------------
# Mutant 5k: Skip receipts_root verification in verify_block_and_receipts (erae.rs)
# ---------------------------------------------------------------------------
M5K="$TMP_ROOT/m5k"
setup_isolated_repo "$M5K"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-archive-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-archive"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_archive"*
materialize_repo_file "$M5K" "tooling" "archive/src/erae.rs"

python3 - "$M5K/tooling/archive/src/erae.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    if receipts_root != header.receipts_root {"""
new = """    if false { // planted bug: skip consensus receipts_root commitment verification"""
assert src.count(old) == 1, f"expected unique receipts_root check in erae.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-archive"
assert_cargo_killed \
    "Mutant 5k (Missing receipts_root verification in verify_block_and_receipts)" \
    "erae::tests::verify_block_and_receipts_rejects_corrupted_tx_receipt_ommer_and_withdrawals" \
    "assertion" \
    "" \
    cargo test --locked --manifest-path "$M5K/Cargo.toml" \
        -p ethrex-archive --lib \
        -- --exact erae::tests::verify_block_and_receipts_rejects_corrupted_tx_receipt_ommer_and_withdrawals

# ---------------------------------------------------------------------------
# Mutant 5l: Drop --below-cl-window opt-in guard in resolve_prune_barrier (history_sync.rs)
# ---------------------------------------------------------------------------
M5L="$TMP_ROOT/m5l"
setup_isolated_repo "$M5L"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-archive-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-archive"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_archive"*
materialize_repo_file "$M5L" "tooling" "archive/src/history_sync.rs"

python3 - "$M5L/tooling/archive/src/history_sync.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    if !allow_below_cl_window && profile.is_below_cl_window(head, chain_config, manifest_forks)? {"""
new = """    if false { // planted bug: silently allow pruning below cl-window without opt-in"""
assert src.count(old) == 1, f"expected unique below-cl-window guard in history_sync.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-archive"
assert_cargo_killed \
    "Mutant 5l (Missing --below-cl-window guard in resolve_prune_barrier)" \
    "history_sync::tests::retention_profile_parsing_and_cl_window_barrier_parity" \
    "assertion" \
    "" \
    cargo test --locked --manifest-path "$M5L/Cargo.toml" \
        -p ethrex-archive --lib \
        -- --exact history_sync::tests::retention_profile_parsing_and_cl_window_barrier_parity

# ---------------------------------------------------------------------------
# Mutant 5m: Drop max_bytes cap in read_bounded_body (snapshot_sync.rs)
# ---------------------------------------------------------------------------
M5M="$TMP_ROOT/m5m"
setup_isolated_repo "$M5M"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-archive-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-archive"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_archive"*
materialize_repo_file "$M5M" "tooling" "archive/src/snapshot_sync.rs"

python3 - "$M5M/tooling/archive/src/snapshot_sync.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        if buf.len().saturating_add(part.len()) > max_bytes {"""
new = """        if false { // planted bug: allow unbounded HTTP body allocation in snapshot-sync"""
assert src.count(old) == 1, f"expected unique max_bytes guard in snapshot_sync.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-archive"
assert_cargo_killed \
    "Mutant 5m (Unbounded HTTP body read in snapshot_sync read_bounded_body)" \
    "snapshot_sync::tests::read_bounded_body_aborts_oversized_chunked_response" \
    "oversized chunked body must fail closed" \
    "" \
    cargo test --locked --manifest-path "$M5M/Cargo.toml" \
        -p ethrex-archive --lib \
        -- --exact snapshot_sync::tests::read_bounded_body_aborts_oversized_chunked_response

# ---------------------------------------------------------------------------
# Mutant 5n: Seal although the archive could not commit (crates/storage/v6_archive.rs)
# ---------------------------------------------------------------------------
M5N="$TMP_ROOT/m5n"
setup_isolated_repo "$M5N"
rm -rf \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-storage-"* \
    "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-archive-"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-storage"* \
    "$PLANTED_TARGET_DIR/debug/build/ethrex-archive"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_storage"* \
    "$PLANTED_TARGET_DIR/debug/deps/libethrex_archive"*
materialize_crate_file "$M5N" "storage/v6_archive.rs"

python3 - "$M5N/crates/storage/v6_archive.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        self.archive.on_before_commit_with_native_merkle(
            None,
            &layers,
            Some(durable_number),
            Some(target_number),
            native_merkle.as_ref(),
        )?;"""
new = """        // planted bug: seal although the archive could not commit
        let _ = self.archive.on_before_commit_with_native_merkle(
            None,
            &layers,
            Some(durable_number),
            Some(target_number),
            native_merkle.as_ref(),
        );"""
assert src.count(old) == 1, f"expected unique archive commit in v6_archive.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5n (EthrexDB checkpoint sealed although the archive could not commit)" \
    "a_failed_archive_commit_never_advances_the_durable_head" \
    "the checkpoint thread sealed ahead of the archive" \
    "" \
    cargo test --locked --manifest-path "$M5N/Cargo.toml" \
        -p ethrex-archive --test async_checkpoint \
        -- --exact a_failed_archive_commit_never_advances_the_durable_head

# ---------------------------------------------------------------------------
# Mutant 5o: The store schema version stops at 5 (crates/storage/lib.rs, migrations.rs)
# ---------------------------------------------------------------------------
M5O="$TMP_ROOT/m5o"
setup_isolated_repo "$M5O"
forget_builds_of ethrex-storage
materialize_repo_file "$M5O" "crates" "storage/lib.rs"
materialize_sibling_file "$M5O" "crates/storage/migrations.rs"

python3 - "$M5O/crates/storage/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """pub const STORE_SCHEMA_VERSION: u64 = 6;"""
new = """pub const STORE_SCHEMA_VERSION: u64 = 5; // planted bug: v35 opens the new format with EthrexDB"""
assert src.count(old) == 1, f"expected unique anchor in lib.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

python3 - "$M5O/crates/storage/migrations.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    migrate_4_to_5,
    migrate_5_to_6,
"""
new = """    migrate_4_to_5,
"""
assert src.count(old) == 1, f"expected unique anchor in migrations.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5o (Store schema version not raised for the new tables)" \
    "store::schema_version_guard_tests::an_older_rocksdb_database_reopens_as_v6_with_its_receipts" \
    "a new database" \
    "right: 6" \
    cargo test --locked --manifest-path "$M5O/Cargo.toml" \
        -p ethrex-storage --features rocksdb --lib \
        -- --exact store::schema_version_guard_tests::an_older_rocksdb_database_reopens_as_v6_with_its_receipts

# ---------------------------------------------------------------------------
# Mutant 5p: Go on committing after the archive failed to apply a reorg (crates/storage/store.rs)
# ---------------------------------------------------------------------------
M5P="$TMP_ROOT/m5p"
setup_isolated_repo "$M5P"
forget_builds_of ethrex-storage ethrex-archive
materialize_repo_file "$M5P" "crates" "storage/store.rs"

python3 - "$M5P/crates/storage/store.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                    if result.is_err() {
                        commits.mark_indeterminate();
                    }
                }
                drop(_outcome_guard);"""
new = """                    // planted bug: later commits are let through
                }
                drop(_outcome_guard);"""
assert src.count(old) == 1, f"expected unique anchor in store.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5p (Trie commits not fenced after a deep reorg the archive could not apply)" \
    "nothing_is_committed_after_the_archive_failed_to_apply_a_reorg" \
    "commits reached the archive after it failed to apply the reorg" \
    "" \
    cargo test --locked --manifest-path "$M5P/Cargo.toml" \
        -p ethrex-archive --test deep_reorg \
        -- --exact nothing_is_committed_after_the_archive_failed_to_apply_a_reorg

# ---------------------------------------------------------------------------
# Mutant 5q: Apply a reorg to the archive before its commit is durable (crates/storage/store.rs)
# ---------------------------------------------------------------------------
M5Q="$TMP_ROOT/m5q"
setup_isolated_repo "$M5Q"
forget_builds_of ethrex-storage
materialize_repo_file "$M5Q" "crates" "storage/store.rs"

python3 - "$M5Q/crates/storage/store.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    if reorg_heights.is_some() {
        backend.sync_wal()?;
    }
    archive.on_after_commit(reorg_heights)"""
new = """    let _ = backend; // planted bug: the commit may still be lost
    archive.on_after_commit(reorg_heights)"""
assert src.count(old) == 1, f"expected unique anchor in store.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5q (Archive applies a deep reorg before the commit is synced)" \
    "store::reorg_known_bugs_tests::a_deep_reorg_is_durable_before_the_archive_applies_it" \
    ": a reorg" \
    "" \
    cargo test --locked --manifest-path "$M5Q/Cargo.toml" \
        -p ethrex-storage --lib \
        -- --exact store::reorg_known_bugs_tests::a_deep_reorg_is_durable_before_the_archive_applies_it

# ---------------------------------------------------------------------------
# Mutant 5r: Delete pruned history before the floors are raised (crates/storage/history_router.rs)
# ---------------------------------------------------------------------------
M5R="$TMP_ROOT/m5r"
setup_isolated_repo "$M5R"
forget_builds_of ethrex-storage
materialize_repo_file "$M5R" "crates" "storage/history_router.rs"

python3 - "$M5R/crates/storage/history_router.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    raise_floors(floor)?;
    activate_history_generation(datadir, next_manifest.generation)?;
    retire_superseded_generations(datadir, &next_manifest)?;
"""
new = """    // planted bug: pruned blocks are gone while they are still advertised
    activate_history_generation(datadir, next_manifest.generation)?;
    retire_superseded_generations(datadir, &next_manifest)?;
    raise_floors(floor)?;
"""
assert src.count(old) == 1, f"expected unique anchor in history_router.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5r (Pruned history unlinked before the retention floors are raised)" \
    "history_router::tests::nothing_is_unlinked_before_the_floors_are_raised" \
    "assertion failed: objects.join" \
    "seg-10.bodies" \
    cargo test --locked --manifest-path "$M5R/Cargo.toml" \
        -p ethrex-storage --lib \
        -- --exact history_router::tests::nothing_is_unlinked_before_the_floors_are_raised

# ---------------------------------------------------------------------------
# Mutant 5s: Keep the floor at genesis when only its segment is left (crates/storage/history_router.rs)
# ---------------------------------------------------------------------------
M5S="$TMP_ROOT/m5s"
setup_isolated_repo "$M5S"
forget_builds_of ethrex-storage
materialize_repo_file "$M5S" "crates" "storage/history_router.rs"

python3 - "$M5S/crates/storage/history_router.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    raise_floors(floor)?;
"""
new = """    // planted bug: pruned blocks read as unknown, not as pruned
    raise_floors(if next_manifest.segments.is_empty() { 0 } else { floor })?;
"""
assert src.count(old) == 1, f"expected unique anchor in history_router.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5s (Retention floor left at genesis when every other segment is pruned)" \
    "history_router::tests::pruning_all_but_the_genesis_segment_raises_the_floor_above_what_is_gone" \
    "left: [0]" \
    "right: [20]" \
    cargo test --locked --manifest-path "$M5S/Cargo.toml" \
        -p ethrex-storage --lib \
        -- --exact history_router::tests::pruning_all_but_the_genesis_segment_raises_the_floor_above_what_is_gone

# ---------------------------------------------------------------------------
# Mutant 5t: Never evict from the history frame cache (crates/storage/history_file.rs)
# ---------------------------------------------------------------------------
M5T="$TMP_ROOT/m5t"
setup_isolated_repo "$M5T"
forget_builds_of ethrex-storage
materialize_repo_file "$M5T" "crates" "storage/history_file.rs"

python3 - "$M5T/crates/storage/history_file.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        while frames.bytes.saturating_add(frame.len()) > self.max_bytes {"""
new = """        while false { // planted bug: decompressed frames pile up"""
assert src.count(old) == 1, f"expected unique anchor in history_file.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5t (Unbounded cache of decompressed history frames)" \
    "history_file::tests::frames_of_all_files_together_stay_within_the_cache_size" \
    "bytes cached, over" \
    "" \
    cargo test --locked --manifest-path "$M5T/Cargo.toml" \
        -p ethrex-storage --lib \
        -- --exact history_file::tests::frames_of_all_files_together_stay_within_the_cache_size

# ---------------------------------------------------------------------------
# Mutant 5u: Drop the transaction locator when pruning (crates/storage/history_router.rs)
# ---------------------------------------------------------------------------
M5U="$TMP_ROOT/m5u"
setup_isolated_repo "$M5U"
forget_builds_of ethrex-storage
materialize_repo_file "$M5U" "crates" "storage/history_router.rs"

python3 - "$M5U/crates/storage/history_router.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """    let has_locator = !retained.is_empty() && manifest.locator_dir.is_some();"""
new = """    let has_locator = false; // planted bug: retained transactions are no longer found by hash"""
assert src.count(old) == 1, f"expected unique anchor in history_router.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5u (Transaction locator not carried over to the pruned generation)" \
    "mounted_history_serves_bodies_receipts_txs_bals_and_survives_restart" \
    "transaction 0 of block 6" \
    "" \
    cargo test --locked --manifest-path "$M5U/Cargo.toml" \
        -p ethrex-storage --features rocksdb --test mounted_history_integration \
        -- --exact mounted_history_serves_bodies_receipts_txs_bals_and_survives_restart

# ---------------------------------------------------------------------------
# Mutant 5v: Restore a snapshot over an existing database (tooling/archive/src/snapshot_sync.rs)
# ---------------------------------------------------------------------------
M5V="$TMP_ROOT/m5v"
setup_isolated_repo "$M5V"
forget_builds_of ethrex-archive
materialize_repo_file "$M5V" "tooling" "archive/src/snapshot_sync.rs"

python3 - "$M5V/tooling/archive/src/snapshot_sync.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """        if let Some(found) = find_database(self.datadir, self.archive_dir)? {"""
new = """        if let Some(found) = find_database(self.datadir, self.archive_dir)?.filter(|_| false) { // planted bug"""
assert src.count(old) == 1, f"expected unique anchor in snapshot_sync.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-archive"
assert_cargo_killed \
    "Mutant 5v (Snapshot restored over an existing database)" \
    "v6_snapshot_restore_never_touches_an_existing_database" \
    "archive already holds blocks up to Some(10)" \
    "" \
    cargo test --locked --manifest-path "$M5V/Cargo.toml" \
        -p ethrex-archive --test v6_sparse \
        -- --exact v6_snapshot_restore_never_touches_an_existing_database

# ---------------------------------------------------------------------------
# Mutant 5w: Unpack any file a snapshot tar holds (tooling/archive/src/snapshot_sync.rs)
# ---------------------------------------------------------------------------
M5W="$TMP_ROOT/m5w"
setup_isolated_repo "$M5W"
forget_builds_of ethrex-archive
materialize_repo_file "$M5W" "tooling" "archive/src/snapshot_sync.rs"

python3 - "$M5W/tooling/archive/src/snapshot_sync.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = """                if !contents.allows(&rel) {"""
new = """                if false { // planted bug: a snapshot can plant node.key or chain_history/"""
assert src.count(old) == 1, f"expected unique anchor in snapshot_sync.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-archive"
assert_cargo_killed \
    "Mutant 5w (Snapshot tar entries not checked against the expected file names)" \
    "snapshot_sync::tests::a_tar_with_a_file_that_does_not_belong_in_it_is_refused" \
    "accepted" \
    "" \
    cargo test --locked --manifest-path "$M5W/Cargo.toml" \
        -p ethrex-archive --lib \
        -- --exact snapshot_sync::tests::a_tar_with_a_file_that_does_not_belong_in_it_is_refused

# ---------------------------------------------------------------------------
# Mutant 5x: EthrexDB datadirs stay at the version v35 opens (crates/storage/lib.rs)
# ---------------------------------------------------------------------------
M5X="$TMP_ROOT/m5x"
setup_isolated_repo "$M5X"
forget_builds_of ethrex-storage
materialize_repo_file "$M5X" "crates" "storage/lib.rs"

python3 - "$M5X/crates/storage/lib.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
for old, new in [
    ("pub const STORE_SCHEMA_VERSION: u64 = 6;", None),
    ("pub const ETHREXDB_STORE_SCHEMA_VERSION: u64 = 7;", "pub const ETHREXDB_STORE_SCHEMA_VERSION: u64 = 5; // planted bug: v35 opens the new format"),
    ("    ETHREXDB_STORE_SCHEMA_VERSION > STORE_SCHEMA_VERSION,", "    ETHREXDB_STORE_SCHEMA_VERSION != STORE_SCHEMA_VERSION,"),
    ("    ETHREXDB_STORE_SCHEMA_VERSION == 7,", "    ETHREXDB_STORE_SCHEMA_VERSION == 5,"),
]:
    assert src.count(old) == 1, f"expected unique anchor in lib.rs, found {src.count(old)}: {old}"
    src = src.replace(old, new or old, 1)
open(p, "w").write(src)
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-storage"
assert_cargo_killed \
    "Mutant 5x (EthrexDB schema version not raised for the new tables)" \
    "store::schema_version_guard_tests::an_ethrexdb_database_of_v35_reopens_as_v7_with_its_receipts" \
    "a new database" \
    "right: 7" \
    cargo test --locked --manifest-path "$M5X/Cargo.toml" \
        -p ethrex-storage --features rocksdb,ethrexdb --lib \
        -- --exact store::schema_version_guard_tests::an_ethrexdb_database_of_v35_reopens_as_v7_with_its_receipts

# ---------------------------------------------------------------------------
# Mutant 7: System-call Environment without the header slot number (EIP-7843). Only the
# slot_number field changes; the other fields of the Environment keep their values.
# ---------------------------------------------------------------------------
M7="$TMP_ROOT/m7"
setup_isolated_repo "$M7"
materialize_crate_file "$M7" "vm/backends/levm/mod.rs"

python3 - "$M7/crates/vm/backends/levm/mod.rs" <<'PY'
import re
import sys
p = sys.argv[1]
src = open(p).read()
start = src.index("pub fn generic_system_contract_levm(")
end = src.index("\n}\n", start)
body, count = re.subn(
    r"slot_number:\s*block_header\s*\.slot_number\s*\.map\(U256::from\)\s*\.unwrap_or\(U256::zero\(\)\),",
    "slot_number: U256::zero(),",
    src[start:end],
)
assert count == 1, f"expected one system-call slot_number in levm/mod.rs, found {count}"
open(p, "w").write(src[:start] + body + src[end:])
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-vm"
assert_cargo_killed \
    "Mutant 7 (System-call Environment without the header slot number)" \
    "backends::levm::system_call_environment_tests::system_call_slotnum_reads_header_slot_number" \
    "SLOTNUM in a system call must read the block header's slot number" \
    "crates/vm/backends/levm/mod.rs" \
    cargo test --locked --manifest-path "$M7/Cargo.toml" \
        -p ethrex-vm --lib \
        -- --exact backends::levm::system_call_environment_tests::system_call_slotnum_reads_header_slot_number

# ---------------------------------------------------------------------------
# Mutant 8a: Gas limits past 2^63 - 1 in crates/common/types/block.rs
# ---------------------------------------------------------------------------
M8A="$TMP_ROOT/m8a"
setup_isolated_repo "$M8A"
materialize_crate_file "$M8A" "common/types/block.rs"

python3 - "$M8A/crates/common/types/block.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = "    let highest = center.saturating_add(max_change).min(MAX_GAS_LIMIT.into());"
new = "    let highest = center.saturating_add(max_change).min(u64::MAX.into());"
assert src.count(old) == 1, f"expected unique child_gas_limits cap in block.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 8a (child gas limit past 2^63 - 1 in crates/common/types/block.rs)" \
    "$GAS_LIMIT_TEST" \
    "limit 9223372036854775808, parent 9223372036854775807" \
    "" \
    run_common_unit_tests "$M8A" "$GAS_LIMIT_TEST"

# ---------------------------------------------------------------------------
# Mutant 8b: Access list item counted twice in crates/common/types/block_access_list.rs
# ---------------------------------------------------------------------------
M8B="$TMP_ROOT/m8b"
setup_isolated_repo "$M8B"
materialize_crate_file "$M8B" "common/types/block_access_list.rs"

python3 - "$M8B/crates/common/types/block_access_list.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = "        if prev_len == 0 && !was_read {"
new = "        if prev_len == 0 {"
assert src.count(old) == 1, f"expected unique new-slot check in block_access_list.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

assert_cargo_killed \
    "Mutant 8b (access list item counted twice in crates/common/types/block_access_list.rs)" \
    "$ITEM_COUNT_TEST" \
    "items counted and items listed" \
    "" \
    run_common_unit_tests "$M8B" "$ITEM_COUNT_TEST"

# ---------------------------------------------------------------------------
# Mutant 9a: Unchecked witness headers in crates/common/types/block_execution_witness.rs
# ---------------------------------------------------------------------------
M9A="$TMP_ROOT/m9a"
setup_isolated_repo "$M9A"
materialize_crate_file "$M9A" "common/types/block_execution_witness.rs"

python3 - "$M9A/crates/common/types/block_execution_witness.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = "        validate_witness_headers_chain(&block_headers, crypto)?;\n"
assert src.count(old) == 1, f"expected unique from_witness header check, found {src.count(old)}"
open(p, "w").write(src.replace(old, "", 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-common"
assert_cargo_killed \
    "Mutant 9a (unchecked witness headers in crates/common/types/block_execution_witness.rs)" \
    "p0c6_full_stack_prague_and_osaka_ethrex_guest_revm_parity_and_witness_attacks" \
    "Attack 2: expected NoncontiguousBlockHeaders, got InvalidBlockHash(1)" \
    "" \
    cargo test --locked --manifest-path "$M9A/soundness/Cargo.toml" \
        -p ethrex-soundness-backend-equiv --test guest_stateless_and_consensus_math \
        -- --exact p0c6_full_stack_prague_and_osaka_ethrex_guest_revm_parity_and_witness_attacks

# ---------------------------------------------------------------------------
# Mutant 9b: EIP-7918 reserve price past U256::MAX in crates/common/types/block.rs
# ---------------------------------------------------------------------------
M9B="$TMP_ROOT/m9b"
setup_isolated_repo "$M9B"
materialize_crate_file "$M9B" "common/types/block.rs"

python3 - "$M9B/crates/common/types/block.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = "        .is_some_and(|blob_price| execution_price > blob_price);"
new = "        .is_none_or(|blob_price| execution_price > blob_price);"
assert src.count(old) == 1, f"expected unique EIP-7918 comparison in block.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-common"
assert_cargo_killed \
    "Mutant 9b (EIP-7918 reserve price past U256::MAX in crates/common/types/block.rs)" \
    "p0c6_consensus_arithmetic_exhaustive_boundary_and_fuzz_oracle" \
    "excess_blob_gas boundary mismatch: fork=Osaka" \
    "" \
    cargo test --locked --manifest-path "$M9B/soundness/Cargo.toml" \
        -p ethrex-soundness-backend-equiv --test guest_stateless_and_consensus_math \
        -- --exact p0c6_consensus_arithmetic_exhaustive_boundary_and_fuzz_oracle

# ---------------------------------------------------------------------------
# Mutant 9c: No transactions past a 256-bit blob base fee in crates/vm/levm/src/utils.rs
# ---------------------------------------------------------------------------
M9C="$TMP_ROOT/m9c"
setup_isolated_repo "$M9C"
materialize_crate_file "$M9C" "vm/levm/src/utils.rs"

python3 - "$M9C/crates/vm/levm/src/utils.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = "        Err(_) => Ok(None),\n"
new = "        Err(err) => Err(InternalError::FakeExponentialError(err).into()),\n"
assert src.count(old) == 1, f"expected unique fee past 256 bits in utils.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-levm"
assert_cargo_killed \
    "Mutant 9c (no transactions past a 256-bit blob base fee in crates/vm/levm/src/utils.rs)" \
    "$BLOB_BASE_FEE_TEST" \
    "ordinary block: " \
    "FakeExponentialError" \
    cargo test --locked --manifest-path "$M9C/soundness/Cargo.toml" \
        -p ethrex-soundness-backend-equiv --test guest_stateless_and_consensus_math \
        -- --exact "$BLOB_BASE_FEE_TEST"

# ---------------------------------------------------------------------------
# Mutant 9d: BLOBBASEFEE of a fee past 256 bits in crates/vm/levm/src/opcode_handlers/block.rs
# ---------------------------------------------------------------------------
M9D="$TMP_ROOT/m9d"
setup_isolated_repo "$M9D"
materialize_crate_file "$M9D" "vm/levm/src/opcode_handlers/block.rs"

python3 - "$M9D/crates/vm/levm/src/opcode_handlers/block.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = "            .ok_or(InternalError::Overflow)?;\n        vm.current_call_frame.stack.push(fee)?;"
new = "            .unwrap_or_default();\n        vm.current_call_frame.stack.push(fee)?;"
assert src.count(old) == 1, f"expected unique BLOBBASEFEE check in block.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-levm"
assert_cargo_killed \
    "Mutant 9d (BLOBBASEFEE of a fee past 256 bits in crates/vm/levm/src/opcode_handlers/block.rs)" \
    "$BLOB_BASE_FEE_TEST" \
    "builder: BLOBBASEFEE, excess blob gas" \
    "" \
    cargo test --locked --manifest-path "$M9D/soundness/Cargo.toml" \
        -p ethrex-soundness-backend-equiv --test guest_stateless_and_consensus_math \
        -- --exact "$BLOB_BASE_FEE_TEST"

# ---------------------------------------------------------------------------
# Mutant 9e: Blob base fee of system calls in crates/vm/backends/levm/mod.rs
# ---------------------------------------------------------------------------
M9E="$TMP_ROOT/m9e"
setup_isolated_repo "$M9E"
materialize_crate_file "$M9E" "vm/backends/levm/mod.rs"

python3 - "$M9E/crates/vm/backends/levm/mod.rs" <<'PY'
import sys
p = sys.argv[1]
src = open(p).read()
old = "        base_blob_fee_per_gas,\n        gas_price: base_fee_per_gas,\n"
new = "        base_blob_fee_per_gas: base_blob_fee_per_gas.and(Some(U256::zero())),\n        gas_price: base_fee_per_gas,\n"
assert src.count(old) == 1, f"expected unique system call blob base fee in mod.rs, found {src.count(old)}"
open(p, "w").write(src.replace(old, new, 1))
PY

touch "$PLANTED_TARGET_DIR/.mutated-ethrex-vm"
assert_cargo_killed \
    "Mutant 9e (blob base fee of system calls in crates/vm/backends/levm/mod.rs)" \
    "$BLOB_BASE_FEE_TEST" \
    "BLOBBASEFEE in a system call, excess blob gas 0" \
    "" \
    cargo test --locked --manifest-path "$M9E/soundness/Cargo.toml" \
        -p ethrex-soundness-backend-equiv --test guest_stateless_and_consensus_math \
        -- --exact "$BLOB_BASE_FEE_TEST"

if [[ "$TLC_MUTANTS_RUN" == "1" ]]; then
    echo "=== ALL 55 PLANTED MUTANTS KILLED (incl. EIP-6110 deposit word bounds, replayed-chain finality, system-call SLOTNUM, gas limit bounds, access list item count, guest witness headers, EIP-7918 reserve price, blob base fee past 256 bits, Chain History HistoryFileV1/TxLocatorV2/Router/Genesis/ReceiptsRoot/CL-Window, Snapshot Sync SHA-256 & HTTP Range OOM gates, HyperSync witness & tx-locator collision defense, archive 3-DB ordering & commit-failure fencing, packed-history prefix isolation, RLPx pruned stop, closure control-flow, precedence, epoch/saturation fills, split overlays, recovery head + watermark rewrite, real upstream bugs, TLC safety & isolated fairness)! Working tree untouched. ==="
else
    echo "=== 52/52 RUST PLANTED MUTANTS KILLED (3 TLC mutants skipped; set REQUIRE_TLC=1 to require TLC). Working tree untouched. ==="
fi
