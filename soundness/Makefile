SHELL := /usr/bin/env bash
.PHONY: help fmt-check drift-guard tla parallel-equiv planted unsafe-inventory miri fuzz-diff clippy check-all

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
	@echo "  parallel-equiv    Run Optimized (pipeline / FlatStateCache / BAL) == Naive Serial equivalence & live reorg suite (incl. RocksDB)"
	@echo "  planted           Run isolated planted-bug mutation checks proving tests kill 21 injected regressions (incl. 3 TLC mutants; set REQUIRE_TLC=1)"
	@echo "  clippy            Run clippy -D warnings across all soundness targets"
	@echo "  unsafe-inventory  Verify .github/unsafe-inventory.txt matches crates/"
	@echo "  miri              Run repo Miri suite (.github/scripts/miri.sh)"
	@echo "  fuzz-diff         Opt-in wrapper for upstream fuzz-diff planted check (requires ALLOW_IN_PLACE_MUTATION=1; not part of check-all)"
	@echo "  check-all         Run fmt-check, drift-guard, tla, parallel-equiv, planted, and clippy"

fmt-check:
	@$(TOOLCHAIN_ENV); cargo fmt --manifest-path "$(MANIFEST)" -p ethrex-soundness-drift-guard -p ethrex-soundness-tla -p ethrex-soundness-parallel-equiv --check

drift-guard:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-drift-guard.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-drift-guard --test drift_guard | tee "$$log"; \
	grep -Fq "test result: ok. 6 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: drift-guard did not run all 6 expected tests!" >&2; exit 1; }; \
	for t in \
		compile_time_exhaustive_enum_and_struct_surface_lock \
		protocol_constants_and_fingerprint_lock \
		protocol_ordering_anchors_new_payload_persistence_and_reorg \
		sanitizer_and_tla_parser_self_tests \
		bidirectional_tla_spec_and_rust_registry_lock \
		unsafe_inventory_exists_and_passes_verification; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required drift_guard test did not pass: $$t" >&2; exit 1; }; \
	done

tla:
	@$(TOOLCHAIN_ENV); REQUIRE_TLC=$(REQUIRE_TLC) bash "$(CURDIR)/tla/verify_tla.sh"

parallel-equiv:
	@set -euo pipefail; $(TOOLCHAIN_ENV); \
	log=$$(mktemp "$${TMPDIR:-/tmp}/ethrex-parallel-equiv.XXXXXX"); \
	trap 'rm -f "$$log"' EXIT; \
	cargo test --locked --manifest-path "$(MANIFEST)" -p ethrex-soundness-parallel-equiv --test parallel_equiv | tee "$$log"; \
	grep -Fq "test result: ok. 7 passed; 0 failed; 0 ignored;" "$$log" || { echo "ERROR: parallel-equiv did not run all 7 expected tests!" >&2; exit 1; }; \
	for t in \
		independent_mpt_reconstruction_catches_unwatched_leaf_corruption \
		prague_optimized_pipeline_matches_naive_serial_across_block_n_and_n_plus_1 \
		amsterdam_parallel_bal_pipeline_matches_naive_serial_across_block_n_and_n_plus_1 \
		both_paths_reject_corrupted_state_root \
		live_one_block_reorg_matches_clean_serial_chain_with_zero_stale_state \
		live_multi_block_reorg_a1_a3_to_b1_b4_matches_clean_serial_chain \
		live_rocksdb_one_block_reorg_survives_shutdown_reopen_and_n_plus_2; do \
		grep -Fq "test $$t ... ok" "$$log" || { echo "ERROR: required parallel_equiv test did not pass: $$t" >&2; exit 1; }; \
	done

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

check-all: fmt-check drift-guard tla parallel-equiv planted clippy
