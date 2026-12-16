SHELL := /usr/bin/env bash
.PHONY: help fmt-check drift-guard discovery tla parallel-equiv backend-equiv vopr vopr-sim vopr-soak planted unsafe-inventory miri fuzz-diff clippy check-all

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
	@echo "  drift-guard       Run compile-time enum/constant locks, syn protocol-ordering anchors (incl. discovery bounds and ordering), TLA+ registry lock, and unsafe-inventory check"
	@echo "  discovery         Run the discovery ingress, correlation, response-budget, session and admission suites (unit, real-socket and external) plus the independent allocation ceiling"
	@echo "  tla               Run Rust BFS & trace validation tests + real TLA+ TLC model checker (set REQUIRE_TLC=1 to fail closed)"
	@echo "  parallel-equiv    Run Optimized (pipeline / FlatStateCache / BAL) == Naive Serial equivalence & live reorg suite (incl. RocksDB)"
	@echo "  backend-equiv     Run 6-way Cross-Backend Metamorphic Equivalence (P0.G2) & 6-dimension Optimization-Independence Matrix (P0.G3)"
	@echo "  vopr              Run TigerBeetle-style multi-node deterministic VOPR integration tests & 5/5 planted-bug gate"
	@echo "  vopr-sim          Run spawned 0.9.2 --cfg spawned_sim deterministic L2<->L1 actor simulation tests"
	@echo "  vopr-soak         Run 200-seed release ethrex-vopr soak + planted-bug + determinism verification"
	@echo "  planted           Run isolated planted-bug mutation checks proving tests kill 39 injected regressions (incl. 18 discovery and 3 TLC mutants; set REQUIRE_TLC=1)"
	@echo "  clippy            Run clippy -D warnings across all soundness targets"
	@echo "  unsafe-inventory  Verify .github/unsafe-inventory.txt matches crates/"
	@echo "  miri              Run repo Miri suite (.github/scripts/miri.sh)"
	@echo "  fuzz-diff         Opt-in wrapper for upstream fuzz-diff planted check (requires ALLOW_IN_PLACE_MUTATION=1; not part of check-all)"
	@echo "  check-all         Run fmt-check, drift-guard, discovery, tla, parallel-equiv, backend-equiv, vopr, vopr-sim, planted, and clippy"

fmt-check:
	@$(TOOLCHAIN_ENV); cargo fmt --manifest-path "$(MANIFEST)" -p ethrex-soundness-drift-guard -p ethrex-soundness-tla -p ethrex-soundness-parallel-equiv -p ethrex-soundness-backend-equiv -p ethrex-soundness-vopr --check

drift-guard:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-drift-guard.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-drift-guard --test drift_guard | tee "$$log"; \
	grep -Fq "test result: ok. 8 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: drift-guard did not run all 8 expected tests!" >&2; exit 1; }; \
	for t in \
		compile_time_exhaustive_enum_and_struct_surface_lock \
		protocol_constants_and_fingerprint_lock \
		protocol_ordering_anchors_new_payload_persistence_and_reorg \
		sanitizer_and_tla_parser_self_tests \
		bidirectional_tla_spec_and_rust_registry_lock \
		unsafe_inventory_exists_and_passes_verification \
		discovery_protocol_bounds_lock \
		discovery_protocol_ordering_lock; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required drift_guard test did not pass: $$t" >&2; exit 1; }; \
	done

# The discovery gate: every listed unit test must run and succeed by exact identity, and
# the socket, external and allocation suites must run exactly their expected tests.
discovery:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-discovery.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-p2p --lib | tee "$$log"; \
	grep -Eq "^test result: ok\. [0-9]+ passed; 0 failed; [0-9]+ ignored;" "$$log" || { echo "ERROR: ethrex-p2p unit tests did not all pass!" >&2; exit 1; }; \
	count=0; \
	for t in \
		discovery::address::tests::mapped_ipv4_is_the_ipv4_address \
		discovery::address::tests::ipv4_prefix_is_a_slash_24 \
		discovery::address::tests::ipv6_prefix_is_a_slash_48 \
		discovery::address::tests::compatible_and_nat64_addresses_stay_ipv6 \
		discovery::address::tests::endpoint_keeps_the_port_and_prefix_ignores_it \
		discovery::address::tests::subnet_edge_addresses_are_not_blanket_rejected \
		discovery::address::tests::relay_policy_keeps_public_peers_away_from_local_targets \
		discovery::address::tests::every_ipv4_registry_block_has_its_scope \
		discovery::address::tests::every_ipv6_registry_block_has_its_scope \
		discovery::address::tests::private_hosts_are_counted_one_by_one_and_public_ones_by_network \
		discovery::address::tests::special_purpose_space_never_gets_private_network_privileges \
		discovery::admission::tests::referrals_cannot_point_public_peers_at_local_targets \
		discovery::admission::tests::counters_track_live_entries_and_drop_empty_keys \
		discovery::admission::tests::neighbors_candidates_need_a_valid_curve_point \
		discovery::admission::tests::a_flat_private_network_fits_and_one_private_host_does_not \
		discovery::admission::tests::protection_follows_the_live_proof \
		discovery::codec::tests::size_boundaries_have_the_intended_outcomes \
		discovery::codec::tests::ingress_owns_tight_payload \
		discovery::codec::tests::saturation_drops_without_admitting_and_recovers \
		discovery::codec::tests::oversized_input_is_cleared_and_the_next_packet_decodes \
		discovery::codec::tests::the_smallest_signed_discv4_message_is_admitted \
		discovery::ip_predictor::tests::three_votes_cannot_finalize \
		discovery::ip_predictor::tests::ipv4_prefix_votes_once \
		discovery::ip_predictor::tests::ipv6_prefix_votes_once \
		discovery::ip_predictor::tests::a_tie_or_a_minority_never_wins \
		discovery::ip_predictor::tests::contradictory_observations_from_one_prefix_count_once \
		discovery::ip_predictor::tests::non_public_sources_candidates_and_family_mismatches_are_ignored \
		discovery::ip_predictor::tests::an_expired_round_is_finalized_before_a_new_observation \
		discovery::ip_predictor::tests::the_voter_map_is_bounded \
		discovery::ip_predictor::tests::timeout_cleanup_clears_the_round \
		discovery::server::tests::apply_predicted_ip_updates_shared_arc \
		discovery::server::tests::apply_predicted_ip_noop_when_locked \
		discovery::server::tests::ingress_holds_permit \
		discovery::server::tests::oversized_outbound_datagrams_are_refused \
		discovery::server::tests::locked_address_collects_no_observations \
		discovery::server::tests::a_public_quorum_upgrades_a_private_start_once \
		discovery::server::tests::startup_pings_only_admitted_bootnodes_and_survives_a_failed_ping \
		discovery::discv5_handlers::tests::find_node_distances_stay_within_the_log_distance_range \
		discovery::discv5_handlers::tests::nodes_answers_fit_five_packets_and_count_what_is_sent \
		discovery::discv5_handlers::tests::a_handshake_retry_keeps_the_request_and_never_reopens_it \
		discovery::discv5_handlers::tests::a_challenge_from_another_endpoint_is_ignored \
		discovery::discv5_handlers::tests::a_nodes_response_reaches_only_the_lookup_that_asked \
		discovery::discv5_handlers::tests::a_findnode_answer_leaves_out_records_nobody_verified \
		discovery::discv5_handlers::tests::a_handshake_that_fails_to_leave_keeps_the_working_session \
		discovery::discv5_handlers::tests::an_unanswered_handshake_keeps_the_working_session \
		discovery::discv5_handlers::tests::an_answer_under_the_handshake_keys_makes_them_the_session \
		discovery::discv5_handlers::tests::a_newer_endpointless_record_refreshes_a_known_node_only \
		discovery::discv5_handlers::tests::a_newer_record_with_only_an_ipv6_port_moves_the_node_there \
		discovery::discv5_handlers::tests::ordinary_traffic_stays_on_the_working_session_while_a_handshake_is_unanswered \
		discovery::discv5_handlers::tests::a_session_the_peer_opens_retires_the_handshake_it_crossed \
		discovery::discv5_handlers::tests::a_contact_bonded_only_at_its_old_port_is_pinged_after_its_handshake \
		discovery::discv5_handlers::tests::a_new_contact_is_pinged_as_soon_as_its_handshake_completes \
		discovery::discv5_handlers::tests::a_late_handshake_or_challenge_is_refused_at_use \
		discovery::discv5_handlers::tests::every_challenge_sent_is_counted_and_names_the_packet_it_answers \
		discovery::discv5_handlers::tests::only_a_message_that_authenticates_changes_session_state \
		discovery::discv5_handlers::tests::without_a_session_only_random_bytes_are_sent \
		discv4::server::tests::neighbors_packet_budget \
		discv4::server::tests::neighbors_record_budget_is_atomic \
		discv4::server::tests::neighbors_must_come_from_the_queried_socket_in_time \
		discv4::server::tests::neighbors_drop_duplicates_self_entries_and_unusable_entries \
		discv4::server::tests::one_find_node_per_node_and_a_cooldown_after_completion \
		discv5::server::tests::update_local_ip_preserves_entries_it_does_not_touch \
		discv5::server::tests::update_local_ip_bumps_seq_exactly_once \
		discv5::server::tests::update_local_ip_clears_the_address_family_it_moves_away_from \
		discv5::server::tests::test_next_nonce_counter \
		discv5::server::tests::nodes_zero_requires_sender \
		discv5::server::tests::nodes_require_requested_distance \
		discv5::server::tests::nodes_packet_budget \
		discv5::server::tests::nodes_record_budget \
		discv5::server::tests::nodes_totals_must_be_positive_and_consistent \
		discv5::server::tests::an_empty_answer_completes_and_duplicates_are_refused \
		discv5::server::tests::unrelated_or_expired_packets_leave_legitimate_requests_alone \
		discv5::server::tests::a_forged_record_ends_the_request_and_the_local_node_is_never_learned \
		discv5::server::tests::findnode_registrations_are_bounded_and_never_overwritten \
		discv5::server::tests::sessions_are_bound_to_their_endpoint_and_expire_when_idle \
		discv5::server::tests::a_challenge_is_answered_once_and_in_time \
		discv5::server::tests::a_challenged_message_is_delivered_once_in_time_and_only_if_still_wanted \
		discv5::server::tests::only_authenticated_use_keeps_a_session_from_eviction \
		discv5::server::tests::staged_keys_become_the_session_only_when_a_packet_authenticates_under_them \
		discv5::server::tests::staged_keys_carry_traffic_only_without_a_session_and_never_outlive_a_newer_one \
		discovery::discv4_handlers::tests::a_ping_from_elsewhere_is_bonded_at_the_retained_endpoint \
		discovery::discv4_handlers::tests::neighbors_go_to_the_socket_that_asked \
		discovery::lookup::tests::feed_results_deduplicates \
		discovery::lookup::tests::is_finished_when_all_queried \
		discovery::lookup::tests::new_sorts_by_distance_and_truncates \
		discovery::lookup::tests::next_to_query_returns_alpha_entries \
		discv4::codec::tests::an_oversized_message_is_refused_and_leaves_the_buffer_alone \
		discv5::messages::authdata_tests::ordinary_src_id_accepts_32_byte_authdata \
		discv5::messages::authdata_tests::ordinary_src_id_rejects_short_authdata \
		discv5::messages::authdata_tests::who_are_you_decode_rejects_over_length_authdata \
		discv5::messages::authdata_tests::who_are_you_decode_rejects_short_authdata \
		peer_table::tests::v4_pong_requires_hash \
		peer_table::tests::v5_pong_requires_endpoint \
		peer_table::tests::pong_without_request_expired_or_replayed_is_rejected \
		peer_table::tests::discv4_and_discv5_pings_are_acknowledged_independently \
		peer_table::tests::a_new_ping_neither_proves_nor_voids_a_live_proof \
		peer_table::tests::discv4_proof_lasts_exactly_twelve_hours_for_its_identity_and_ip \
		peer_table::tests::an_endpoint_change_voids_proofs_and_socket_bound_requests \
		peer_table::tests::enr_response_requires_request \
		peer_table::tests::enr_responses_never_go_back_in_sequence \
		peer_table::tests::a_rejected_request_does_not_block_the_next_one \
		peer_table::tests::pool_limits_referrer \
		peer_table::tests::pool_limits_source_and_endpoint_prefixes \
		peer_table::tests::referrals_cannot_introduce_local_targets_from_public_peers \
		peer_table::tests::bucket_limits_prefix \
		peer_table::tests::bucket_limits_referrer \
		peer_table::tests::pool_preserves_verified_entries \
		peer_table::tests::unverified_referral_cannot_evict_live_entries \
		peer_table::tests::expired_entries_are_pruned_and_counters_follow \
		peer_table::tests::repeated_referrals_neither_refresh_nor_move_attribution \
		peer_table::tests::a_newer_record_moves_the_endpoint_and_its_accounting \
		peer_table::tests::a_filter_rejection_survives_the_loss_of_bucket_membership \
		peer_table::tests::a_validated_replacement_is_never_evicted_by_an_unverified_newcomer \
		peer_table::tests::a_discv4_enr_response_is_run_through_the_filter \
		peer_table::tests::an_unsolicited_enr_response_does_not_set_the_verdict \
		peer_table::tests::a_discv4_enr_response_naming_another_node_is_not_stored \
		peer_table::tests::a_discv4_enr_response_with_a_bad_signature_is_not_stored \
		peer_table::tests::snap_enr_contacts_are_prioritized_for_outbound_dialing \
		peer_table::tests::a_pooled_node_gets_a_routing_contact_once_it_contacts_us \
		peer_table::tests::a_flat_private_network_fills_buckets_freely \
		peer_table::tests::a_reciprocal_ping_targets_the_retained_endpoint_and_bonds \
		peer_table::tests::a_record_is_relayed_only_while_its_own_endpoint_is_proven \
		peer_table::tests::a_restored_contact_carries_the_exact_pooled_record \
		peer_table::tests::a_tcp_port_change_allows_an_immediate_redial \
		peer_table::tests::a_udp_port_change_keeps_the_protection_the_bond_still_gives \
		peer_table::tests::an_enr_response_naming_a_malformed_port_is_refused \
		peer_table::tests::an_enr_response_never_rolls_back_the_pooled_record \
		peer_table::tests::an_expired_proof_no_longer_protects_an_entry \
		peer_table::tests::an_unwanted_node_stays_excluded_without_its_routing_contact \
		peer_table::tests::concentrated_claims_stay_within_every_bound_up_to_a_full_pool \
		peer_table::tests::each_transport_is_used_only_when_advertised \
		peer_table::tests::eviction_and_a_lost_capability_clear_every_dialing_index \
		peer_table::tests::one_private_host_cannot_fill_a_bucket \
		peer_table::tests::only_an_unproven_claim_of_a_third_party_follows_a_ping \
		peer_table::tests::a_dual_stack_record_is_not_relayed_on_the_proof_of_one_address \
		peer_table::tests::an_endpoint_the_node_was_seen_at_stays_put_through_repeated_restorations \
		peer_table::tests::an_endpointless_record_updates_only_a_known_node \
		peer_table::tests::a_ping_pins_the_referred_endpoint_it_came_from_while_the_contact_exists \
		peer_table::tests::a_ping_pins_the_referred_endpoint_it_came_from_even_without_bucket_room \
		peer_table::tests::only_a_record_naming_an_endpoint_settles_a_referred_one \
		types::tests::a_local_record_never_exceeds_the_size_peers_accept \
		types::tests::a_malformed_port_is_not_a_missing_one \
		types::tests::a_record_is_verified_and_relayed_as_its_owner_signed_it \
		types::tests::each_port_stands_for_its_own_transport \
		types::tests::node_record_with_unsorted_or_repeated_keys_does_not_decode \
		types::tests::every_endpoint_entry_of_a_dual_stack_record_is_checked \
		types::tests::an_address_without_a_port_leaves_the_endpoint_to_the_other_family \
		rlpx::initiator::tests::discovery_only_nodes_are_not_dialed; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required discovery test did not pass: $$t" >&2; exit 1; }; \
		count=$$((count + 1)); \
	done; \
	[ "$$count" -eq 148 ] || { echo "ERROR: discovery manifest ran $$count of 148 tests!" >&2; exit 1; }; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-p2p --features test-utils --test discovery_ingress | tee "$$log"; \
	grep -Fq "test result: ok. 4 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: discovery_ingress did not run all 4 expected tests!" >&2; exit 1; }; \
	for t in \
		saturated_listener_recovers_current_thread \
		saturated_listener_recovers_multi_thread \
		saturated_actor_recovers_current_thread \
		saturated_actor_recovers_multi_thread; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required discovery_ingress test did not pass: $$t" >&2; exit 1; }; \
	done; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-test --test ethrex_tests p2p::discovery:: | tee "$$log"; \
	grep -Fq "test result: ok. 65 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: ethrex_tests did not run all 65 expected p2p::discovery tests!" >&2; exit 1; }; \
	cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-drift-guard --test discovery_memory -- --nocapture 2>&1 | tee "$$log"; \
	grep -Fq "test result: ok. 2 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: discovery_memory did not run all 2 expected tests!" >&2; exit 1; }; \
	for t in \
		holding_the_full_budget_of_maximum_frames_stays_below_the_ceiling \
		saturated_input_allocates_nothing_and_release_restores_capacity; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required discovery_memory test did not pass: $$t" >&2; exit 1; }; \
	done

tla:
	@$(TOOLCHAIN_ENV); REQUIRE_TLC=$(REQUIRE_TLC) bash "$(CURDIR)/tla/verify_tla.sh"

parallel-equiv:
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
		live_rocksdb_one_block_reorg_survives_shutdown_reopen_and_n_plus_2 \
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

backend-equiv:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-backend-equiv.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	ETHREXDB_CODE_SLAB=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test backend_equiv -- --test-threads=1 | tee "$$log"; \
	grep -Fq "test result: ok. 4 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: backend-equiv did not run all 4 expected tests!" >&2; exit 1; }; \
	for t in \
		six_way_cross_backend_metamorphic_equivalence_prague \
		ira_read_arena_on_vs_off_and_codeslab_metadata_parity_on_ethrexdb \
		ethrexdb_amsterdam_bal_pipeline_matches_rocksdb_and_stateless_guest \
		ethrexdb_rejects_corrupted_state_root_and_preserves_canonical_state; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required backend-equiv test did not pass: $$t" >&2; exit 1; }; \
	done; \
	ETHREXDB_CODE_SLAB=1 cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-backend-equiv --test optimization_independence -- --test-threads=1 | tee "$$log"; \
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
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-storage --features ethrexdb --lib ira_arena::tests::ira_arena_singleflight_coalesces_publishes_and_never_deadlocks | tee "$$log"; \
	grep -Fq "test backend::ira_arena::tests::ira_arena_singleflight_coalesces_publishes_and_never_deadlocks ... ok" "$$log" || { echo "ERROR: deterministic IraReadArena single-flight test did not pass!" >&2; exit 1; }; \
	cargo test --locked --manifest-path "$(ROOT_DIR)/Cargo.toml" -p ethrex-vm --lib -- backends::levm::read_ahead_retry_tests::site_oracle_ignores_varying_linked_list_pointers backends::levm::read_ahead_retry_tests::site_observations_state_machine_and_self_pointer_guard | tee "$$log"; \
	grep -Fq "test result: ok. 2 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: Tier-3 Varying/self-pointer site-oracle tests did not pass!" >&2; exit 1; }; \
	for t in \
		backends::levm::read_ahead_retry_tests::site_oracle_ignores_varying_linked_list_pointers \
		backends::levm::read_ahead_retry_tests::site_observations_state_machine_and_self_pointer_guard; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required site-oracle test did not pass: $$t" >&2; exit 1; }; \
	done

# NOTE: Every new soundness integration test (including VOPR and future Block-STM
# adversarial suites) MUST be explicitly listed by exact test identity in its gate
# target below so no test can ever sit unrun or be silently skipped by env overrides.
SIM_ENV_SANITIZE := env -u SPAWNED_SIM_SEED -u SPAWNED_SIM_SEEDS -u SPAWNED_SIM_STRATEGY -u SPAWNED_SIM_ITERATIONS -u SPAWNED_SIM_TAPE -u SPAWNED_SIM_FAIR_AFTER -u SPAWNED_SIM_MAX_STEPS -u SPAWNED_SIM_SPIN -u SPAWNED_SIM_POLL_TIMEOUT -u SPAWNED_SIM_TURN_BUDGET -u SPAWNED_SIM_TURN_BUDGET_CONFIRM -u SPAWNED_SIM_STRICT -u SPAWNED_SIM_SHRINK -u SPAWNED_SIM_TAPE_DIR -u CARGO_ENCODED_RUSTFLAGS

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
	done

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
	$(SIM_ENV_SANITIZE) "$$bin" --sweep 1 --count 200 --steps 24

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

check-all: fmt-check drift-guard discovery tla parallel-equiv backend-equiv vopr vopr-sim planted clippy
