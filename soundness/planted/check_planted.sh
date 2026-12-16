#!/usr/bin/env bash
set -euo pipefail

# Planted-bug mutation gate ("tests that test the tests").
#
# Runs 6 passing controls in an isolated temporary workspace first (verifying exact
# executed test names, counts, and anchored TLC state counts!), then injects 39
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
#     Control 5: drift_guard discovery bounds + ordering locks (exact 2 named tests passed)
#     Control 6: ethrex-p2p discovery regressions (exact 16 named tests passed)
#
#   Mutants (39 total: 36 Rust + 3 TLC):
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
#     Mutants D01-D18 (discovery, one production rule each in `crates/networking/p2p/`):
#         D01 datagram size bound drifts            -> discovery_protocol_bounds_lock
#         D02 ingress permit taken after allocating -> discovery_protocol_ordering_lock
#         D03 decoded frame aliases receive storage -> ingress_owns_tight_payload
#         D04 ingress permit released before routing-> ingress_holds_permit
#         D05 IPv4 /24 vote deduplication regresses -> ipv4_prefix_votes_once
#         D06 IPv6 /48 vote deduplication regresses -> ipv6_prefix_votes_once
#         D07 external-address quorum weakened      -> three_votes_cannot_finalize
#         D08 discv4 PONG hash ignored              -> v4_pong_requires_hash
#         D09 discv5 PONG source socket ignored     -> v5_pong_requires_endpoint
#         D10 distance-zero identity check omitted  -> nodes_zero_requires_sender
#         D11 requested-distance membership omitted -> nodes_require_requested_distance
#         D12 NODES packet limit weakened           -> nodes_packet_budget
#         D13 NODES record limit weakened           -> nodes_record_budget
#         D14 Neighbors packet limit weakened       -> neighbors_packet_budget
#         D15 ENRResponse hash correlation omitted  -> enr_response_requires_request
#         D16 referral sender quota omitted         -> pool_limits_referrer
#         D17 bucket prefix diversity omitted       -> bucket_limits_prefix
#         D18 verified-entry eviction protection weakened -> pool_preserves_verified_entries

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
        "$PLANTED_TARGET_DIR/debug/build/ethrex-soundness-"* \
        "$PLANTED_TARGET_DIR/debug/build/ethrex-blockchain-"* \
        "$PLANTED_TARGET_DIR/debug/deps/libethrex_soundness_"* \
        "$PLANTED_TARGET_DIR/debug/deps/ethrex_soundness_"* \
        "$PLANTED_TARGET_DIR/debug/deps/libethrex_blockchain"* \
        "$PLANTED_TARGET_DIR/debug/.fingerprint/ethrex-p2p-"* \
        "$PLANTED_TARGET_DIR/debug/build/ethrex-p2p-"* \
        "$PLANTED_TARGET_DIR/debug/build/ethrex-p2p" \
        "$PLANTED_TARGET_DIR/debug/build/ethrex-blockchain" \
        "$PLANTED_TARGET_DIR/debug/deps/libethrex_p2p"* \
        "$PLANTED_TARGET_DIR/debug/deps/ethrex_p2p-"*
    ln -s "$REPO_ROOT/crates" "$dst/crates"
}

materialize_crate_file() {
    local dst="$1"
    local rel_path="$2"
    rm -f "$dst/crates"
    local cur_src="$REPO_ROOT/crates"
    local cur_dst="$dst/crates"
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
        echo "FAIL: $name SURVIVED (command unexpectedly succeeded!)"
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
    KILLED_COUNT=$((KILLED_COUNT + 1))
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
    KILLED_COUNT=$((KILLED_COUNT + 1))
    echo "KILLED: $name (TLC matched: ${pat1}${pat2:+ + $pat2})"
}

echo "=== Planted-Bug Mutation Gate (isolated temp workspace: $TMP_ROOT) ==="
KILLED_COUNT=0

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

# Discovery regression tests, by fully qualified identity, with the mutant each one kills.
DISCOVERY_LIB_TESTS=(
    discovery::codec::tests::ingress_owns_tight_payload
    discovery::server::tests::ingress_holds_permit
    discovery::ip_predictor::tests::ipv4_prefix_votes_once
    discovery::ip_predictor::tests::ipv6_prefix_votes_once
    discovery::ip_predictor::tests::three_votes_cannot_finalize
    peer_table::tests::v4_pong_requires_hash
    peer_table::tests::v5_pong_requires_endpoint
    discv5::server::tests::nodes_zero_requires_sender
    discv5::server::tests::nodes_require_requested_distance
    discv5::server::tests::nodes_packet_budget
    discv5::server::tests::nodes_record_budget
    discv4::server::tests::neighbors_packet_budget
    peer_table::tests::enr_response_requires_request
    peer_table::tests::pool_limits_referrer
    peer_table::tests::bucket_limits_prefix
    peer_table::tests::pool_preserves_verified_entries
)

assert_cargo_passes \
    "Control 5 (drift_guard discovery bounds + ordering locks)" 2 \
    "discovery_protocol_bounds_lock,discovery_protocol_ordering_lock" \
    cargo test --locked --manifest-path "$CTRL/soundness/Cargo.toml" \
        -p ethrex-soundness-drift-guard --test drift_guard \
        -- --exact discovery_protocol_bounds_lock discovery_protocol_ordering_lock

assert_cargo_passes \
    "Control 6 (ethrex-p2p discovery regressions)" "${#DISCOVERY_LIB_TESTS[@]}" \
    "$(IFS=,; echo "${DISCOVERY_LIB_TESTS[*]}")" \
    cargo test --locked --manifest-path "$CTRL/Cargo.toml" \
        -p ethrex-p2p --lib -- --exact "${DISCOVERY_LIB_TESTS[@]}"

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
# Mutants D01-D18: one discovery rule each, in its own isolated workspace.
# ---------------------------------------------------------------------------
# Applies discovery mutation `$2` to the materialized copy `$1`. Every anchor must
# occur exactly once.
mutate_discovery() {
    python3 - "$1" "$2" <<'PY'
import sys
path, mutant = sys.argv[1], sys.argv[2]
MUTATIONS = {
    "D01": ("pub const MAX_DISCOVERY_PACKET_SIZE: usize = 1280;",
            "pub const MAX_DISCOVERY_PACKET_SIZE: usize = 1500;"),
    "D02": ("""        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            src.clear();
            return Ok(None);
        };

        let data = Bytes::copy_from_slice(src.as_ref());
        src.clear();""",
            """        let data = Bytes::copy_from_slice(src.as_ref());
        let Ok(permit) = self.permits.clone().try_acquire_owned() else {
            src.clear();
            return Ok(None);
        };

        src.clear();"""),
    "D03": ("""        let data = Bytes::copy_from_slice(src.as_ref());
        src.clear();""",
            """        let data = src.split().freeze();"""),
    "D04": ("""        self.route_packet(&data, from).await;

        drop(permit);""",
            """        drop(permit);

        self.route_packet(&data, from).await;"""),
    "D05": ("pub const IPV4_PREFIX_BITS: usize = 24;", "pub const IPV4_PREFIX_BITS: usize = 32;"),
    "D06": ("pub const IPV6_PREFIX_BITS: usize = 48;", "pub const IPV6_PREFIX_BITS: usize = 64;"),
    "D07": ("pub const IP_VOTE_THRESHOLD: usize = 10;", "pub const IP_VOTE_THRESHOLD: usize = 3;"),
    "D08": ("        if pending.token != *token || pending.endpoint != from {",
            "        if pending.endpoint != from {"),
    "D09": ("        if pending.token != *token || pending.endpoint != from {",
            "        if pending.token != *token {"),
    "D10": ("""    if record_id == sender_id {
        return distances.contains(&0).then_some(record_id);""",
            """    if distances.contains(&0) {
        return distances.contains(&0).then_some(record_id);"""),
    "D11": ("""    if !distances.contains(&log_distance) {
        return None;
    }
""", ""),
    "D12": ("expected_total.min(MAX_NODES_RESPONSES)", "expected_total"),
    "D13": ("        if received_records > MAX_FINDNODE_RECORDS {",
            "        if received_records > MAX_FINDNODE_RECORDS * 4 {"),
    "D14": ("pub const MAX_NEIGHBORS_RESPONSES: usize = 2;",
            "pub const MAX_NEIGHBORS_RESPONSES: usize = 3;"),
    "D15": ("        if pending.endpoint != from || pending.request_hash != request_hash {",
            "        if pending.endpoint != from {"),
    "D16": ("""        if let Some(sender) = origin.referrer()
            && self.sender_count(&sender) >= MAX_POOL_PER_SENDER
        {
            return Err(QuotaRefusal::Sender);
        }
""", ""),
    "D17": ("""        if !self.admits_endpoint(endpoint) {
            return false;
        }
""", ""),
    "D18": ("        self.has_live_proof(now) || self.origin == ContactOrigin::Configured",
            "        self.origin == ContactOrigin::Configured"),
}
old, new = MUTATIONS[mutant]
src = open(path).read()
assert src.count(old) == 1, f"{mutant}: expected a unique anchor in {path}, found {src.count(old)}"
open(path, "w").write(src.replace(old, new, 1))
PY
}

# ID | file under crates/networking/p2p | suite | exact test | diagnostic | second pattern
DISCOVERY_MUTANTS=(
    "D01|discovery/mod.rs|drift|discovery_protocol_bounds_lock|DRIFT DETECTED (DISCOVERY_SIZE_BOUND)|discovery/mod.rs::MAX_DISCOVERY_PACKET_SIZE"
    "D02|discovery/codec.rs|drift|discovery_protocol_ordering_lock|DRIFT DETECTED (ORDERING VIOLATION)|DISCOVERY_ADMISSION_ORDER"
    "D03|discovery/codec.rs|lib|discovery::codec::tests::ingress_owns_tight_payload|INGRESS_STORAGE_ALIAS|Compiling ethrex-p2p"
    "D04|discovery/server.rs|lib|discovery::server::tests::ingress_holds_permit|INGRESS_PERMIT_LIFETIME|Compiling ethrex-p2p"
    "D05|discovery/address.rs|lib|discovery::ip_predictor::tests::ipv4_prefix_votes_once|IP_VOTE_V4_PREFIX|Compiling ethrex-p2p"
    "D06|discovery/address.rs|lib|discovery::ip_predictor::tests::ipv6_prefix_votes_once|IP_VOTE_V6_PREFIX|Compiling ethrex-p2p"
    "D07|discovery/ip_predictor.rs|lib|discovery::ip_predictor::tests::three_votes_cannot_finalize|IP_VOTE_QUORUM|Compiling ethrex-p2p"
    "D08|peer_table.rs|lib|peer_table::tests::v4_pong_requires_hash|V4_PONG_HASH|Compiling ethrex-p2p"
    "D09|peer_table.rs|lib|peer_table::tests::v5_pong_requires_endpoint|V5_PONG_ENDPOINT|Compiling ethrex-p2p"
    "D10|discv5/server.rs|lib|discv5::server::tests::nodes_zero_requires_sender|NODES_ZERO_IDENTITY|Compiling ethrex-p2p"
    "D11|discv5/server.rs|lib|discv5::server::tests::nodes_require_requested_distance|NODES_DISTANCE|Compiling ethrex-p2p"
    "D12|discv5/server.rs|lib|discv5::server::tests::nodes_packet_budget|NODES_PACKET_BUDGET|Compiling ethrex-p2p"
    "D13|discv5/server.rs|lib|discv5::server::tests::nodes_record_budget|NODES_RECORD_BUDGET|Compiling ethrex-p2p"
    "D14|discv4/server.rs|lib|discv4::server::tests::neighbors_packet_budget|V4_NEIGHBORS_BUDGET|Compiling ethrex-p2p"
    "D15|peer_table.rs|lib|peer_table::tests::enr_response_requires_request|V4_ENR_CORRELATION|Compiling ethrex-p2p"
    "D16|discovery/admission.rs|lib|peer_table::tests::pool_limits_referrer|POOL_REFERRER_LIMIT|Compiling ethrex-p2p"
    "D17|peer_table.rs|lib|peer_table::tests::bucket_limits_prefix|BUCKET_PREFIX_LIMIT|Compiling ethrex-p2p"
    "D18|discovery/admission.rs|lib|peer_table::tests::pool_preserves_verified_entries|POOL_VERIFIED_EVICTION|Compiling ethrex-p2p"
)

for spec in "${DISCOVERY_MUTANTS[@]}"; do
    IFS='|' read -r mid rel suite test_name diagnostic second <<< "$spec"
    MD="$TMP_ROOT/$(echo "$mid" | tr '[:upper:]' '[:lower:]')"
    setup_isolated_repo "$MD"
    materialize_crate_file "$MD" "networking/p2p/$rel"
    target="$MD/crates/networking/p2p/$rel"
    resolved="$(cd "$(dirname "$target")" && pwd -P)/$(basename "$target")"
    if [[ -L "$target" || "$resolved" != "$MD"/* ]]; then
        echo "FAIL: $mid mutation target $target resolves outside the isolated workspace ($resolved)"
        exit 1
    fi
    mutate_discovery "$target" "$mid"
    if [[ "$suite" == "drift" ]]; then
        assert_cargo_killed \
            "Mutant $mid (discovery, crates/networking/p2p/$rel)" \
            "$test_name" "$diagnostic" "$second" \
            cargo test --locked --manifest-path "$MD/soundness/Cargo.toml" \
                -p ethrex-soundness-drift-guard --test drift_guard \
                -- --exact "$test_name"
    else
        assert_cargo_killed \
            "Mutant $mid (discovery, crates/networking/p2p/$rel)" \
            "$test_name" "$diagnostic" "$second" \
            cargo test --locked --manifest-path "$MD/Cargo.toml" \
                -p ethrex-p2p --lib \
                -- --exact "$test_name"
    fi
done

if [[ "$TLC_MUTANTS_RUN" == "1" ]]; then
    EXPECTED_KILLS=39
else
    EXPECTED_KILLS=36
fi
if [[ "$KILLED_COUNT" -ne "$EXPECTED_KILLS" ]]; then
    echo "FAIL: $KILLED_COUNT mutants killed, expected $EXPECTED_KILLS"
    exit 1
fi
if [[ "$TLC_MUTANTS_RUN" == "1" ]]; then
    echo "=== 39/39 PLANTED MUTANTS KILLED (36 Rust, incl. 18 discovery rules, and 3 TLC). Working tree untouched. ==="
else
    echo "=== 36/36 RUST PLANTED MUTANTS KILLED (incl. 18 discovery rules; 3 TLC mutants skipped; set REQUIRE_TLC=1 to require TLC). Working tree untouched. ==="
fi
