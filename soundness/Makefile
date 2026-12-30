SHELL := /usr/bin/env bash
.PHONY: help fmt-check drift-guard tla bounded-proofs kani parallel-equiv backend-equiv vopr vopr-sweep vopr-sim vopr-soak planted unsafe-inventory miri fuzz-diff clippy check-all

ROOT_DIR := $(abspath $(CURDIR)/..)
MANIFEST := $(CURDIR)/Cargo.toml
REQUIRE_TLC ?= 0

# Auto-detect ethrex's pinned nightly toolchain if rustup is not on PATH,
# and NixOS OpenSSL / libclang paths when not on default search paths.
TOOLCHAIN_ENV := \
	if [ -f "$(ROOT_DIR)/rust-toolchain.toml" ] && ! command -v rustup >/dev/null 2>&1; then \
		ch=$$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$(ROOT_DIR)/rust-toolchain.toml" | head -n 1); \
		cand=$$(ls -d "$$HOME/.rustup/toolchains/$${ch}"*/bin 2>/dev/null | head -n 1 || true); \
		[ -n "$$cand" ] && export PATH="$$cand:$$PATH"; \
	fi; \
	if command -v pkg-config >/dev/null 2>&1 && ! pkg-config --exists openssl 2>/dev/null; then \
		nix_ssl=$$(ls -d /nix/store/*openssl*-dev/lib/pkgconfig 2>/dev/null | head -n 1 || true); \
		[ -n "$$nix_ssl" ] && export PKG_CONFIG_PATH="$$nix_ssl$${PKG_CONFIG_PATH:+:$$PKG_CONFIG_PATH}"; \
	fi; \
	if [ -z "$${LIBCLANG_PATH:-}" ] && ! command -v llvm-config >/dev/null 2>&1; then \
		nix_clang=$$(ls -d /nix/store/*clang-18*-lib/lib /nix/store/*clang*-lib/lib 2>/dev/null | head -n 1 || true); \
		if [ -n "$$nix_clang" ] && [ -f "$$nix_clang/libclang.so" ]; then \
			export LIBCLANG_PATH="$$nix_clang"; \
			clang_inc=$$(ls -d "$$nix_clang"/clang/*/include 2>/dev/null | head -n 1 || true); \
			glibc_inc=$$(ls -d /nix/store/*glibc*-dev/include 2>/dev/null | head -n 1 || true); \
			if [ -z "$${BINDGEN_EXTRA_CLANG_ARGS:-}" ] && [ -n "$$clang_inc" ] && [ -n "$$glibc_inc" ]; then \
				export BINDGEN_EXTRA_CLANG_ARGS="-isystem $$clang_inc -isystem $$glibc_inc"; \
			fi; \
		fi; \
	fi

help:
	@echo "ethrex Zero-Drift Soundness Suite (standalone workspace: soundness/Cargo.toml)"
	@echo ""
	@echo "Targets:"
	@echo "  fmt-check         Check rustfmt formatting across the soundness workspace"
	@echo "  drift-guard       Run compile-time enum/constant locks, syn protocol-ordering anchors, TLA+ registry lock, and unsafe-inventory check"
	@echo "  tla               Run Rust BFS & trace validation tests + real TLA+ TLC model checker (set REQUIRE_TLC=1 to fail closed)"
	@echo "  bounded-proofs    Run P1.1 bounded arithmetic (u256_div / BN254 Barrett / CLZ / SDIV / EXP) & LEVM BB-IR translation validation suite"
	@echo "  kani              Run #[cfg(kani)] formal CBMC harnesses in soundness/kani (requires cargo-kani)"
	@echo "  parallel-equiv    Run P1.1 bounded-proofs + Optimized (pipeline / FlatStateCache / BAL) == Naive Serial equivalence & live reorg suite"
	@echo "  backend-equiv     Run Cross-Backend Metamorphic Equivalence (P0.G2), Optimization-Independence Matrix (P0.G3), & Real OS SIGKILL Crash Suite (P0.G4)"
	@echo "  history-power-loss Run 1,000 lost-WAL images and 1,000 real process kills"
	@echo "  vopr              Run TigerBeetle-style multi-node deterministic VOPR integration tests, 5/5 planted-bug gate, corpus replay, delta-shrinker proof, & bounded vopr-sweep"
	@echo "  vopr-sweep        Run parallel deterministic multi-seed VOPR sweep (VOPR_SEEDS, VOPR_START_SEED, VOPR_THREADS, VOPR_STEPS, VOPR_CORPUS_DIR, VOPR_RELEASE=0|1)"
	@echo "  vopr-sim          Run spawned 0.9.2 --cfg spawned_sim deterministic L2<->L1 actor simulation tests"
	@echo "  vopr-soak         Run 200-seed release ethrex-vopr soak + planted-bug + determinism verification"
	@echo "  planted           Run isolated planted-bug mutation checks proving tests kill 31 injected regressions (incl. 3 TLC mutants; set REQUIRE_TLC=1)"
	@echo "  clippy            Run clippy -D warnings across all soundness targets"
	@echo "  unsafe-inventory  Verify .github/unsafe-inventory.txt matches crates/"
	@echo "  miri              Run repo Miri suite (.github/scripts/miri.sh)"
	@echo "  fuzz-diff         Opt-in wrapper for upstream fuzz-diff planted check (requires ALLOW_IN_PLACE_MUTATION=1; not part of check-all)"
	@echo "  check-all         Run fmt-check, drift-guard, tla, parallel-equiv, backend-equiv, vopr, vopr-sim, planted, and clippy"

fmt-check:
	@$(TOOLCHAIN_ENV); cargo fmt --manifest-path "$(MANIFEST)" -p ethrex-soundness-drift-guard -p ethrex-soundness-tla -p ethrex-soundness-parallel-equiv -p ethrex-soundness-backend-equiv -p ethrex-soundness-vopr -p ethrex-soundness-kani --check

drift-guard:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-drift-guard.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-drift-guard --test drift_guard | tee "$$log"; \
	grep -Fq "test result: ok. 7 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: drift-guard did not run all 7 expected tests!" >&2; exit 1; }; \
	for t in \
		compile_time_exhaustive_enum_and_struct_surface_lock \
		protocol_constants_and_fingerprint_lock \
		protocol_ordering_anchors_new_payload_persistence_and_reorg \
		sanitizer_and_tla_parser_self_tests \
		bidirectional_tla_spec_and_rust_registry_lock \
		unsafe_inventory_exists_and_passes_verification \
		ef_eest_hive_skip_inventory_lock; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required drift_guard test did not pass: $$t" >&2; exit 1; }; \
	done

tla:
	@$(TOOLCHAIN_ENV); REQUIRE_TLC=$(REQUIRE_TLC) bash "$(CURDIR)/tla/verify_tla.sh"

bounded-proofs:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-bounded-proofs.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-kani --test bounded_arithmetic_proofs | tee "$$log"; \
	grep -Fq "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: bounded_arithmetic_proofs did not run all 3 expected tests!" >&2; exit 1; }; \
	for t in \
		u256_div_rem_exhaustive_boundaries_and_euclid_identity \
		u256_addmod_mulmod_and_bn254_barrett_exact_512bit_oracle \
		levm_arithmetic_opcodes_vs_independent_oracle_and_revm; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required bounded_arithmetic_proofs test did not pass: $$t" >&2; exit 1; }; \
	done; \
	ETHREX_REQUIRE_BB_IR=1 env -u ETHREX_REQUIRE_TCO cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-kani --test basic_block_translation_validation | tee "$$log"; \
	grep -Fq "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: basic_block_translation_validation (Compiled BB-IR) did not run all 3 expected tests!" >&2; exit 1; }; \
	for t in \
		bb_ir_all_microop_fusions_and_peepholes_translation_validation \
		bb_ir_exact_gas_and_stack_1024_boundary_bailout_parity \
		bb_ir_seeded_random_program_translation_validation; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required Compiled BB-IR test did not pass: $$t" >&2; exit 1; }; \
	done; \
	ETHREX_REQUIRE_TCO=1 env -u ETHREX_REQUIRE_BB_IR cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-kani --features tco --test basic_block_translation_validation | tee "$$log"; \
	grep -Fq "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: basic_block_translation_validation (nightly-tco) did not run all 3 expected tests!" >&2; exit 1; }; \
	for t in \
		bb_ir_all_microop_fusions_and_peepholes_translation_validation \
		bb_ir_exact_gas_and_stack_1024_boundary_bailout_parity \
		bb_ir_seeded_random_program_translation_validation; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required nightly-tco test did not pass: $$t" >&2; exit 1; }; \
	done; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-levm --no-default-features --features secp256k1 --lib basic_block::tests::dispatcher_5way_parity_matrix_proves_bb_ir_and_tco_exact_equivalence | tee "$$log"; \
	grep -Fq "test basic_block::tests::dispatcher_5way_parity_matrix_proves_bb_ir_and_tco_exact_equivalence ... ok" "$$log" || { echo "ERROR: instrumented Compiled BB-IR execution-counter witness test did not pass!" >&2; exit 1; }; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-levm --lib -- memory::miri_growth_tests::mstore_growth_then_cached_mload_and_mstore tco_dispatch::tests::tco_matches_canonical_on_all_fused_pairs_and_stack_limits | tee "$$log"; \
	grep -Fq "test result: ok. 2 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: TCO probe & fused-pair differential witness tests did not both pass!" >&2; exit 1; }; \
	for t in \
		memory::miri_growth_tests::mstore_growth_then_cached_mload_and_mstore \
		tco_dispatch::tests::tco_matches_canonical_on_all_fused_pairs_and_stack_limits; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required TCO witness test did not pass: $$t" >&2; exit 1; }; \
	done

kani:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	if ! command -v cargo-kani >/dev/null 2>&1; then \
		echo 'ERROR: cargo-kani is not installed on PATH. Install Kani (cargo install --locked kani-verifier && cargo kani setup) to run formal CBMC harnesses.' >&2; \
		exit 2; \
	fi; \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-kani.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	cargo kani --manifest-path "$(MANIFEST)" -p ethrex-soundness-kani | tee "$$log"; \
	arch=$$(uname -m); \
	if [ "$$arch" = "x86_64" ]; then \
		harnesses="proof_u256_mul_mod_bn254_barrett_exact proof_basic_block_analyze_envelope_soundness"; \
		expected_count=2; \
	else \
		harnesses="proof_u256_div_rem_euclid_identity proof_u256_add_mod_bounds_and_commutativity proof_u256_mul_mod_bn254_barrett_exact proof_u256_mul_mod_general_exact proof_basic_block_analyze_envelope_soundness"; \
		expected_count=5; \
	fi; \
	for h in $$harnesses; do \
		grep -Fq "$$h" "$$log" || { echo "ERROR: required Kani harness did not run: $$h" >&2; exit 1; }; \
	done; \
	passed=$$(grep -c "VERIFICATION:- SUCCESSFUL" "$$log" || true); \
	[ "$$passed" -eq "$$expected_count" ] || { echo "ERROR: expected $$expected_count Kani VERIFICATION:- SUCCESSFUL results, got $$passed!" >&2; exit 1; }

parallel-equiv: bounded-proofs
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-parallel-equiv.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-parallel-equiv | tee "$$log"; \
	grep -Fq "test result: ok. 7 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: parallel_equiv did not run all 7 expected tests!" >&2; exit 1; }; \
	grep -Fq "test result: ok. 9 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: block_stm_adversarial_equiv did not run all 9 expected tests!" >&2; exit 1; }; \
	for t in \
		independent_mpt_reconstruction_catches_unwatched_leaf_corruption \
		prague_optimized_pipeline_matches_naive_serial_across_block_n_and_n_plus_1 \
		amsterdam_parallel_bal_pipeline_matches_naive_serial_across_block_n_and_n_plus_1 \
		both_paths_reject_corrupted_state_root \
		live_one_block_reorg_matches_clean_serial_chain_with_zero_stale_state \
		live_multi_block_reorg_a1_a3_to_b1_b4_matches_clean_serial_chain \
		live_ethrexdb_one_block_reorg_survives_shutdown_reopen_and_n_plus_2 \
		block_stm_same_sender_nonce_chains_and_interleaved_transfers_equiv \
		block_stm_coinbase_balance_readers_and_direct_calls_equiv \
		block_stm_selfdestruct_recreate_and_reverted_readsets_equiv \
		block_stm_eip7702_delegation_conflicts_equiv \
		block_stm_hostile_100pct_conflict_circuit_breaker_and_equiv \
		block_stm_padding_bypass_attempts_trip_gas_weighted_circuit_breaker_and_equiv \
		block_stm_randomized_multi_tx_blocks_equiv \
		block_stm_bal_whole_block_planner_amsterdam_equiv \
		block_stm_speculative_reuse_with_compiled_bb_ir_and_tco_fusions_equiv; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required parallel-equiv test did not pass: $$t" >&2; exit 1; }; \
	done; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-vm --no-default-features --features secp256k1,rayon --lib block_stm_compiled_bb_ir_speculative_reuse | tee "$$log"; \
	grep -Fq "test backends::levm::cross_sender_speculative_forwarding_tests::block_stm_compiled_bb_ir_speculative_reuse ... ok" "$$log" || { echo "ERROR: non-TCO Compiled BB-IR + Block-STM cross-feature test did not pass!" >&2; exit 1; }

ETHREXDB_PATH_SANITIZE := env -u ETHREXDB_CODE_SLAB_PATH -u ETHREXDB_SFLT_PATH -u ETHREXDB_LIDX_PATH

backend-equiv:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-backend-equiv.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	$(ETHREXDB_PATH_SANITIZE) ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test backend_equiv -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 4 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: backend-equiv did not run all 4 expected tests!" >&2; exit 1; }; \
	for t in \
		six_way_cross_backend_metamorphic_equivalence_prague \
		ira_read_arena_on_vs_off_and_codeslab_metadata_parity_on_ethrexdb \
		ethrexdb_amsterdam_bal_pipeline_matches_memory_and_stateless_guest \
		ethrexdb_rejects_corrupted_state_root_and_preserves_canonical_state; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required backend-equiv test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test optimization_independence -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 6 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: optimization_independence did not run all 6 expected tests!" >&2; exit 1; }; \
	for t in \
		opt_indep_missing_wrong_and_stale_predictions_produce_exact_canonical_state \
		opt_indep_worker_counts_and_single_flight_concurrency_orders \
		opt_indep_cold_warm_and_partially_populated_caches \
		opt_indep_cancellation_during_speculative_execution_and_prewarm \
		opt_indep_reorg_during_and_after_speculative_work \
		opt_indep_storage_errors_distinguished_from_invalid_blocks_and_recovery; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required optimization_independence test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-storage --features ethrexdb --lib ira_arena::tests::ira_arena_singleflight_coalesces_publishes_and_never_deadlocks | tee "$$log"; \
	grep -Fq "test backend::ira_arena::tests::ira_arena_singleflight_coalesces_publishes_and_never_deadlocks ... ok" "$$log" || { echo "ERROR: deterministic IraReadArena single-flight test did not pass!" >&2; exit 1; }; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-vm --lib -- backends::levm::read_ahead_retry_tests::site_oracle_ignores_varying_linked_list_pointers backends::levm::read_ahead_retry_tests::site_observations_state_machine_and_self_pointer_guard | tee "$$log"; \
	grep -Fq "test result: ok. 2 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: Tier-3 Varying/self-pointer site-oracle tests did not pass!" >&2; exit 1; }; \
	for t in \
		backends::levm::read_ahead_retry_tests::site_oracle_ignores_varying_linked_list_pointers \
		backends::levm::read_ahead_retry_tests::site_observations_state_machine_and_self_pointer_guard; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required site-oracle test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test hybrid_sigkill_crash -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 4 passed; 0 failed; 1 ignored;" "$$log" || { echo "ERROR: hybrid_sigkill_crash did not run all 4 expected tests (plus 1 ignored child dispatcher)!" >&2; exit 1; }; \
	for t in \
		hybrid_sigkill_mid_commit_and_repeated_kill_restart_storm \
		hybrid_sigkill_mid_reorg_prague_and_amsterdam_convergence \
		hybrid_sigkill_auto_sflt_and_corrupt_sidecars_fail_closed_recovery \
		full_block_invalid_rejection_parity_ethrexdb_vs_memory; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required hybrid_sigkill_crash test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) ETHREXDB_LIDX=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test pure_rust_sigkill_and_equiv -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 4 passed; 0 failed; 1 ignored;" "$$log" || { echo "ERROR: pure_rust_sigkill_and_equiv did not run all 4 expected tests (plus 1 ignored child dispatcher)!" >&2; exit 1; }; \
	for t in \
		pure_rust_metamorphic_equiv_vs_memory_and_compatibility_alias \
		journal_sigkill_before_publication_replays_once \
		pure_rust_real_os_sigkill_and_failpoint_reorg_convergence \
		pure_rust_sst_archival_scale_checkpoint_and_reopen_soundness; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required pure_rust_sigkill_and_equiv test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test history_power_loss -- --test-threads=1 | tee "$$log"; \
	grep -Fxq "test torn_batch_recovery ... ok" "$$log" || exit 1; \
	$(ETHREXDB_PATH_SANITIZE) cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-vopr --test pure_history -- --test-threads=1 | tee "$$log"; \
	grep -Fxq "test pure_history_matches_seeded_dag_across_restarts ... ok" "$$log" || exit 1; \
	$(ETHREXDB_PATH_SANITIZE) env -u SKIP_START_SNAP_SYNC -u SNAP_LIMIT -u SECONDS_PER_BLOCK -u EXECUTE_BATCH_SIZE ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 MIN_FULL_BLOCKS=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test snap_sync_metamorphic_equiv -- --test-threads=4 | tee "$$log"; \
	grep -Fq "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: snap_sync_metamorphic_equiv did not run all 4 expected tests!" >&2; exit 1; }; \
	for t in \
		snap1_real_sync_ethrexdb_v6_lidx_vs_full_sync_metamorphic_equiv \
		post_snap_cold_restart_live_blocks_block_stm_guest_and_deep_reorg_equiv \
		mid_sync_pivot_advance_chunked_healing_and_amsterdam_bal_snap2_equiv \
		adversarial_byzantine_snap_proof_bytecode_and_incomplete_pivot_rejection; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required snap_sync_metamorphic_equiv test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) env -u ETHREXDB_TIGHT_STREAM -u ETHREX_STORAGE_BACKEND ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test revm_multitx_diff -- --test-threads=3 | tee "$$log"; \
	grep -Fq "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: revm_multitx_diff did not run all 3 expected tests!" >&2; exit 1; }; \
	for t in \
		prague_multitx_full_block_five_way_differential_vs_revm \
		osaka_multitx_seeded_fuzz_and_clz_five_way_differential_vs_revm \
		mutated_invalid_multitx_blocks_differential_parity_vs_revm; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required revm_multitx_diff test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) env -u ETHREX_STORAGE_BACKEND ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test consensus_metamorphic_invalid_matrix -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: consensus_metamorphic_invalid_matrix did not run all 3 expected tests!" >&2; exit 1; }; \
	for t in \
		p0c2_full_feature_optimization_independence_ethrexdb_vs_cold_serial \
		p0c2_consensus_invalid_block_mutation_matrix_and_recovery \
		p0c2_non_canonical_rlp_and_eip2718_decoder_rejection_matrix; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required consensus_metamorphic_invalid_matrix test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) env -u ETHREX_STORAGE_BACKEND ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test guest_stateless_and_consensus_math -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: guest_stateless_and_consensus_math did not run all 5 expected tests!" >&2; exit 1; }; \
	for t in \
		p0c6_consensus_arithmetic_exhaustive_boundary_and_fuzz_oracle \
		p0c6_full_stack_prague_and_osaka_ethrex_guest_revm_parity_and_witness_attacks \
		p0c6_amsterdam_bal_four_way_parity_and_negative_tampering \
		blob_base_fee_past_256_bits_is_one_rule_for_the_node_and_both_guests \
		system_calls_read_the_environment_of_their_block_in_the_node_and_both_guests; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required guest_stateless_and_consensus_math test did not pass: $$t" >&2; exit 1; }; \
	done; \
	env -u SKIP_START_SNAP_SYNC -u SNAP_LIMIT -u SECONDS_PER_BLOCK -u EXECUTE_BATCH_SIZE cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test control_plane_fault_injection -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: control_plane_fault_injection did not run all 3 expected tests!" >&2; exit 1; }; \
	for t in \
		mc1_kzg_priority_fence_fairness_anti_starvation_and_panic_unwind \
		mc1_kzg_limiter_concurrent_burst_overload_cancel_and_zero_deadlock \
		snap_phase4_pivot_update_fault_injection_and_inconclusive_retention; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required control_plane_fault_injection test did not pass: $$t" >&2; exit 1; }; \
	done; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-blockchain --features c-kzg --lib kzg_verify_limiter_ | tee "$$log"; \
	grep -Fq "test result: ok. 7 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: ethrex-blockchain MC-1 KzgVerifyLimiter unit tests did not run all 7 expected tests!" >&2; exit 1; }; \
	for t in \
		reorg_guard_tests::kzg_verify_limiter_caps_pending_and_releases_on_cancel \
		reorg_guard_tests::kzg_verify_limiter_holds_permit_until_cancelled_job_exits \
		reorg_guard_tests::kzg_verify_limiter_yields_to_active_new_payload_and_resumes_on_drop \
		reorg_guard_tests::kzg_verify_limiter_new_payload_guard_unwinds_cleanly_on_panic \
		reorg_guard_tests::kzg_verify_limiter_new_payload_fence_respects_bounded_safety_timeout \
		reorg_guard_tests::kzg_verify_limiter_fence_cancel_and_uncontended_drop_leave_clean_state \
		reorg_guard_tests::kzg_verify_limiter_fence_respects_deadline_under_repeated_turnover_and_handoff; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required MC-1 KzgVerifyLimiter test did not pass: $$t" >&2; exit 1; }; \
	done; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-p2p --lib -- \
		sync::snap_sync::snap_sync_soundness_tests::competing_target_blocks_superseded_snap_pivot_and_clears_checkpoint \
		sync::snap_sync::snap_sync_soundness_tests::refreshed_pivot_above_target_and_inconclusive_and_mixed_branch_and_recovery_fallback \
		sync::snap_sync::snap_sync_soundness_tests::superseded_snap_pivot_does_not_leave_unexecuted_body_canonicalizable_by_fcu \
		sync::snap_sync::block_sync_state_tests::proactive_storage_pivot_refresh_triggers_at_420s_or_half_window \
		sync::snap_sync::block_sync_state_tests::proactive_pivot_refresh_times_out_cleanly_without_blocking_fresh_pivot \
		sync::snap_sync::block_sync_state_tests::plan_and_apply_header_contiguity_preserves_verified_flag_across_rev_changes | tee "$$log"; \
	grep -Fq "test result: ok. 6 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: ethrex-p2p Snap Phase 4 Inconclusive/pivot-retention unit tests did not run all 6 expected tests!" >&2; exit 1; }; \
	for t in \
		sync::snap_sync::snap_sync_soundness_tests::competing_target_blocks_superseded_snap_pivot_and_clears_checkpoint \
		sync::snap_sync::snap_sync_soundness_tests::refreshed_pivot_above_target_and_inconclusive_and_mixed_branch_and_recovery_fallback \
		sync::snap_sync::snap_sync_soundness_tests::superseded_snap_pivot_does_not_leave_unexecuted_body_canonicalizable_by_fcu \
		sync::snap_sync::block_sync_state_tests::proactive_storage_pivot_refresh_triggers_at_420s_or_half_window \
		sync::snap_sync::block_sync_state_tests::proactive_pivot_refresh_times_out_cleanly_without_blocking_fresh_pivot \
		sync::snap_sync::block_sync_state_tests::plan_and_apply_header_contiguity_preserves_verified_flag_across_rev_changes; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required Snap Phase 4 Inconclusive/pivot test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(ETHREXDB_PATH_SANITIZE) env -u ETHREX_STORAGE_BACKEND -u ETHREXDB_TIGHT_STREAM ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test precompile_and_dos_soundness --no-run; \
	$(ETHREXDB_PATH_SANITIZE) env -u ETHREX_STORAGE_BACKEND -u ETHREXDB_TIGHT_STREAM ETHREXDB_CODE_SLAB=1 ETHREXDB_LIDX=1 timeout --kill-after=10s 180s cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test precompile_and_dos_soundness -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: precompile_and_dos_soundness did not run all 3 expected tests!" >&2; exit 1; }; \
	for t in \
		p0c3_all_18_precompiles_differential_vs_revm_and_cache_parity \
		p0c3_precompile_call_modes_and_eip7702_edge_cases_vs_revm \
		p1s3_adversarial_36m_gas_bomb_dos_blocks_bounded_and_equiv; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required precompile_and_dos_soundness test did not pass: $$t" >&2; exit 1; }; \
	done

# NOTE: Every new soundness integration test (including VOPR and future Block-STM
# adversarial suites) MUST be explicitly listed by exact test identity in its gate
# target below so no test can ever sit unrun or be silently skipped by env overrides.
SIM_ENV_SANITIZE := env -u SPAWNED_SIM_SEED -u SPAWNED_SIM_SEEDS -u SPAWNED_SIM_STRATEGY -u SPAWNED_SIM_ITERATIONS -u SPAWNED_SIM_TAPE -u SPAWNED_SIM_FAIR_AFTER -u SPAWNED_SIM_MAX_STEPS -u SPAWNED_SIM_SPIN -u SPAWNED_SIM_POLL_TIMEOUT -u SPAWNED_SIM_TURN_BUDGET -u SPAWNED_SIM_TURN_BUDGET_CONFIRM -u SPAWNED_SIM_STRICT -u SPAWNED_SIM_SHRINK -u SPAWNED_SIM_TAPE_DIR -u CARGO_ENCODED_RUSTFLAGS

VOPR_START_SEED ?= 1
VOPR_SEEDS ?= 16
VOPR_THREADS ?= 4
VOPR_STEPS ?= 24
VOPR_CORPUS_DIR ?= $(CURDIR)/corpus/vopr
VOPR_RELEASE ?= 0

vopr:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-vopr.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	$(SIM_ENV_SANITIZE) cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-vopr --test vopr_integration | tee "$$log"; \
	grep -Fq "test result: ok. 17 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: vopr did not run all 17 expected tests!" >&2; exit 1; }; \
	for t in \
		vopr_single_seed_and_repeated_reboots_are_bit_for_bit_deterministic \
		vopr_multi_seed_coupled_chaos_sweep_converges \
		vopr_explicit_deep_reorg_and_power_cut_recovery \
		vopr_competing_build_payload_and_stateless_witness_parity \
		vopr_stale_pivot_before_reorg_seed44_is_caught \
		vopr_partitioned_stale_pivot_seed2993_clean_and_mutant \
		vopr_stale_pivot_seed2269_and_higher_side_branch_non_switch \
		vopr_stale_pivot_disconnected_ancestry_seed9471 \
		vopr_fault_storage_transient_write_error_is_atomic_and_retryable \
		vopr_planted_bug_mutation_gate_kills_all_five_bugs \
		vopr_failure_minimizer_shrinks_failing_tape \
		vopr_l2_linearizability_model_rejects_illegal_histories \
		spawned_sim_l2_pct_chaos_linearizable_and_live \
		spawned_sim_l2_bounded_dfs_linearizable \
		spawned_sim_l2_planted_double_commit_is_caught \
		spawned_sim_l2_stalled_actor_is_caught_by_watchdog \
		spawned_sim_l2_beyond_confirmation_reorg_is_detected; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required vopr test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(SIM_ENV_SANITIZE) cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-vopr --test vopr_corpus_and_shrinker | tee "$$log"; \
	grep -Fq "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;" "$$log" || { echo "ERROR: vopr_corpus_and_shrinker did not run all 4 expected tests!" >&2; exit 1; }; \
	for t in \
		vopr_corpus_replays_all_json_fixtures_in_soundness_corpus_vopr \
		vopr_delta_minimizer_catches_shrinks_and_serializes_planted_failures \
		vopr_parallel_seed_sweep_is_thread_count_independent_and_deterministic \
		vopr_sweep_auto_shrinks_and_dumps_failing_seed_to_corpus_dir; do \
		grep -Fxq "test $$t ... ok" "$$log" || { echo "ERROR: required vopr_corpus_and_shrinker test did not pass: $$t" >&2; exit 1; }; \
	done; \
	$(MAKE) --no-print-directory -C "$(CURDIR)" vopr-sweep VOPR_START_SEED=1 VOPR_SEEDS=16 VOPR_THREADS=4 VOPR_STEPS=24 VOPR_RELEASE=0

vopr-sweep:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	if [ "$(VOPR_RELEASE)" = "1" ]; then \
		$(SIM_ENV_SANITIZE) cargo build --locked --release --manifest-path "$(MANIFEST)" -p ethrex-soundness-vopr --bin ethrex-vopr; \
		bin="$${CARGO_TARGET_DIR:-$(CURDIR)/target}/release/ethrex-vopr"; \
	else \
		$(SIM_ENV_SANITIZE) cargo build --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-vopr --bin ethrex-vopr; \
		bin="$${CARGO_TARGET_DIR:-$(CURDIR)/target}/debug/ethrex-vopr"; \
	fi; \
	$(SIM_ENV_SANITIZE) "$$bin" --start-seed "$(VOPR_START_SEED)" --seeds "$(VOPR_SEEDS)" --threads "$(VOPR_THREADS)" --steps "$(VOPR_STEPS)" --corpus-dir "$(VOPR_CORPUS_DIR)"

vopr-sim:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	sim_target="$${CARGO_TARGET_DIR:-$(CURDIR)/target}/sim"; \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-vopr-sim.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	$(SIM_ENV_SANITIZE) RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable" cargo test --locked --target-dir "$$sim_target" --manifest-path "$(MANIFEST)" -p ethrex-soundness-vopr --test vopr_integration spawned_sim_ | tee "$$log"; \
	grep -Fq "test result: ok. 6 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: vopr-sim did not run all 6 expected spawned_sim tests!" >&2; exit 1; }; \
	for t in \
		spawned_sim_l2_pct_chaos_linearizable_and_live \
		spawned_sim_l2_bounded_dfs_linearizable \
		spawned_sim_l2_planted_double_commit_is_caught \
		spawned_sim_l2_stalled_actor_is_caught_by_watchdog \
		spawned_sim_l2_beyond_confirmation_reorg_is_detected \
		spawned_sim_explicit_pct_and_dfs_schedule_count_gate; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required vopr-sim test did not pass: $$t" >&2; exit 1; }; \
	done

vopr-soak:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	$(SIM_ENV_SANITIZE) cargo build --locked --release --manifest-path "$(MANIFEST)" -p ethrex-soundness-vopr --bin ethrex-vopr; \
	bin="$${CARGO_TARGET_DIR:-$(CURDIR)/target}/release/ethrex-vopr"; \
	$(SIM_ENV_SANITIZE) "$$bin" --verify-planted; \
	$(SIM_ENV_SANITIZE) "$$bin" --verify-determinism --seed 0xdead_beef_cafe_2026 --steps 32; \
	$(SIM_ENV_SANITIZE) "$$bin" --replay-corpus "$(CURDIR)/corpus/vopr"; \
	$(SIM_ENV_SANITIZE) "$$bin" --sweep 1 --count 200 --steps 24 --threads "$(VOPR_THREADS)" --corpus-dir "$(VOPR_CORPUS_DIR)"

planted:
	@REQUIRE_TLC=$(REQUIRE_TLC) bash "$(CURDIR)/planted/check_planted.sh"

clippy:
	@$(TOOLCHAIN_ENV); cargo clippy --locked --manifest-path "$(MANIFEST)" --all-targets -- -D warnings

unsafe-inventory:
	python3 "$(ROOT_DIR)/.github/scripts/check_unsafe_inventory.py"

miri:
	cd "$(ROOT_DIR)" && bash .github/scripts/miri.sh

fuzz-diff:
	@if [ "$${ALLOW_IN_PLACE_MUTATION:-0}" != "1" ]; then \
		echo "REFUSING to run upstream crates/guest-program-v2/fuzz-diff/planted/check.sh without ALLOW_IN_PLACE_MUTATION=1"; \
		echo "(upstream script mutates files in-place and restores via git)."; \
		exit 2; \
	elif [ -x "$(ROOT_DIR)/crates/guest-program-v2/fuzz-diff/planted/check.sh" ]; then \
		cd "$(ROOT_DIR)/crates/guest-program-v2/fuzz-diff" && bash planted/check.sh; \
	else \
		echo "fuzz-diff planted check script not found"; exit 1; \
	fi

check-all: fmt-check drift-guard tla bounded-proofs parallel-equiv backend-equiv vopr vopr-sim planted clippy

.PHONY: history-power-loss
history-power-loss:
	$(ETHREXDB_PATH_SANITIZE) cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test history_power_loss -- --include-ignored --skip history_writer --test-threads=1
