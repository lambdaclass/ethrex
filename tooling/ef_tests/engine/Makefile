.PHONY: download-test-vectors clean-vectors test test-rocksdb test-strict hegota-vectors help

VECTORS_ROOT := vectors
FIXTURES_FILE := ../.fixtures_url

# Retrying downloader: release downloads fail transiently often enough to be the
# top cause of red CI. See the script header for what each guard catches.
DOWNLOAD := ../../../.github/scripts/download.sh

SPECTEST_ARTIFACT := tests.tar.gz
SPECTEST_VECTORS_DIR := $(VECTORS_ROOT)/eest
SPECTEST_URL := $(shell cat $(FIXTURES_FILE))

HEGOTA_FIXTURES_FILE := ../.fixtures_url_hegota
HEGOTA_ARTIFACT := hegota-tests.tar.gz
HEGOTA_URL := $(shell cat $(HEGOTA_FIXTURES_FILE))

# Subtrees the Hegota devnet bundle contributes: every fixture filled at Bogota (the
# fixtures' name for Hegota), the test-only BPO forks after it, and the fork-activation
# fixtures from Amsterdam. The bundle also carries every earlier fork, filled from the
# devnet branch rather than from the release `.fixtures_url` pins, so only these
# subtrees are extracted and the mainnet release keeps its own.
HEGOTA_SUBTREES := for_bogota for_bogotabpoincrease for_bogotabpodecrease \
	for_bogotatobpoincreaseattime15k for_bogotatobpodecreaseattime15k \
	for_amsterdamtobogotaattime15k
HEGOTA_STAMP := $(SPECTEST_VECTORS_DIR)/.hegota_overlay

VECTORS_TARGETS := $(SPECTEST_VECTORS_DIR)

$(SPECTEST_ARTIFACT): $(FIXTURES_FILE)
	$(MAKE) clean-vectors
	$(DOWNLOAD) $(SPECTEST_URL) $(SPECTEST_ARTIFACT)

$(SPECTEST_VECTORS_DIR): $(SPECTEST_ARTIFACT)
	rm -rf $(SPECTEST_VECTORS_DIR)
	mkdir -p $(SPECTEST_VECTORS_DIR)
	tar -xzf $(SPECTEST_ARTIFACT) --strip-components=2 -C $(SPECTEST_VECTORS_DIR) fixtures/blockchain_tests_engine

# The overlay is keyed on the release URL it was built from, recorded in
# $(HEGOTA_STAMP). Timestamps cannot express this: a bundle left on disk by another
# branch says nothing in its mtime about which release it came from, so one that
# merely looks newer than the URL file would be re-extracted as if it were the
# requested release. Clearing the subtrees before extracting also drops fixtures that
# upstream renamed or removed, which would otherwise survive and run against the
# current client. $(DOWNLOAD) fetches through a temporary file, so a failed download
# leaves the previous bundle and stamp untouched instead of truncating them. Once the
# bundle is in hand the stamp goes first, before any subtree is touched, and is written
# back only after the extraction succeeds: an extraction that fails partway leaves no
# stamp, so the next run extracts again instead of accepting a partial overlay.
hegota-vectors: | $(SPECTEST_VECTORS_DIR) ## 📥 Overlay Hegota devnet fixtures, re-fetching when the pinned release changed
	@have=$$(cat $(HEGOTA_STAMP) 2>/dev/null); \
	for subtree in $(HEGOTA_SUBTREES); do \
		[ -d $(SPECTEST_VECTORS_DIR)/$$subtree ] || have=; \
	done; \
	if [ "$$have" = "$(HEGOTA_URL)" ]; then \
		echo "Hegota fixtures already overlaid from $(HEGOTA_URL)"; \
	else \
		$(DOWNLOAD) $(HEGOTA_URL) $(HEGOTA_ARTIFACT) && \
		rm -f $(HEGOTA_STAMP) && \
		rm -rf $(addprefix $(SPECTEST_VECTORS_DIR)/,$(HEGOTA_SUBTREES)) && \
		tar -xzf $(HEGOTA_ARTIFACT) --strip-components=2 -C $(SPECTEST_VECTORS_DIR) \
			$(addprefix fixtures/blockchain_tests_engine/,$(HEGOTA_SUBTREES)) && \
		echo "$(HEGOTA_URL)" > $(HEGOTA_STAMP); \
	fi

help: ## 📚 Show help for each Makefile target
	@grep -E '^[a-zA-Z0-9_-]+:.*?## .*$$' $(MAKEFILE_LIST) | sort | awk 'BEGIN {FS = ":.*?## "}; {printf "\033[36m%-30s\033[0m %s\n", $$1, $$2}'

download-test-vectors: $(VECTORS_TARGETS) hegota-vectors ## 📥 Download engine-format test vectors

clean-vectors: ## 🗑️  Clean test vectors
	rm -rf $(VECTORS_ROOT)
	rm -f $(SPECTEST_ARTIFACT) $(HEGOTA_ARTIFACT) $(HEGOTA_ARTIFACT).part

test: $(VECTORS_TARGETS) hegota-vectors ## 🧪 Run engine-format fixture suite (InMemory, release)
	cargo test -p ef_tests-engine --release

test-rocksdb: $(VECTORS_TARGETS) hegota-vectors ## 🧪 Run with RocksDB backend
	cargo test -p ef_tests-engine --release --features rocksdb

test-strict: $(VECTORS_TARGETS) hegota-vectors ## 🧪 Run with strict validationError checking
	ETHREX_ENGINE_STRICT_EXCEPTIONS=1 cargo test -p ef_tests-engine --release
