.PHONY: build lint test clean run-image build-image clean-vectors \
		setup-hive test-pattern-default run-hive run-hive-debug clean-hive-logs run-hive-snap2 \
		load-test-fibonacci load-test-io run-hive-eels-blobs run-hive-eels-amsterdam \
		run-hive-eels-bal-quick run-hive-build-block bench-rlp zkevm-bench-setup

help: ## 📚 Show help for each of the Makefile recipes
	@grep -E '^[a-zA-Z0-9_-]+:.*?## .*$$' $(MAKEFILE_LIST) | sort | awk 'BEGIN {FS = ":.*?## "}; {printf "\033[36m%-30s\033[0m %s\n", $$1, $$2}'

# Frame pointers for profiling (default off, set FRAME_POINTERS=1 to enable)
FRAME_POINTERS ?= 0

ifeq ($(FRAME_POINTERS),1)
PROFILING_CFG := --config .cargo/profiling.toml
endif

build: ## 🔨 Build the client
	cargo build $(PROFILING_CFG) --workspace

lint-l1:
	cargo clippy --lib --bins -F debug,sync-test \
		--release -- -D warnings

lint-l2:
	cargo clippy --all-targets -F debug,sync-test,l2,l2-sql \
		--workspace --exclude ethrex-prover --exclude ethrex-guest-program \
		--release -- -D warnings

lint-gpu:
	cargo clippy --all-targets -F debug,sync-test,l2,l2-sql,,sp1,risc0,gpu \
		--workspace --exclude ethrex-prover --exclude ethrex-guest-program \
		--release -- -D warnings

# Direct Tokio task and timer calls in the crates actors use, which escape
# Spawned's deterministic simulator. Checked in a simulator build, where
# `spawned_rt::tasks` items are distinct from Tokio's; see
# .config/clippy-sim/clippy.toml.
SIM_RUSTFLAGS := --cfg spawned_sim --cfg tokio_unstable
SIM_CRATES := -p ethrex-p2p -p ethrex-rpc -p ethrex-blockchain -p ethrex-storage -p ethrex-dev

lint-sim: ## 🧹 Check that actor crates route Tokio calls through spawned_rt
	CLIPPY_CONF_DIR=$(CURDIR)/.config/clippy-sim CARGO_TARGET_DIR=target/sim \
		RUSTFLAGS="$(SIM_RUSTFLAGS)" \
		cargo clippy $(SIM_CRATES) -F ethrex-p2p/l2 --all-targets -- \
		-A clippy::all -D clippy::disallowed_methods -D clippy::disallowed_types

test-sim: ## 🧪 Run the deterministic simulator tests twice and compare
	./scripts/sim_tests.sh

lint: lint-l1 lint-l2 ## 🧹 Linter check

CRATE ?= *
# CAUTION: It is important that the ethrex-l2 crate remains excluded here,
# as its tests depend on external setup that is not handled by this Makefile.
test: ## 🧪 Run each crate's tests
	cargo test $(PROFILING_CFG) -p '$(CRATE)' --workspace --exclude ethrex-l2

clean: clean-vectors ## 🧹 Remove build artifacts
	cargo clean
	rm -rf hive

# Docker image tag (override with `make build-image TAG=foo`).
TAG ?= local
IMAGE := ethrex:$(TAG)

# Git metadata baked into the image via Dockerfile ARGs. Falls back to "unknown"
# / "dev" if not in a git checkout.
GIT_SHA    := $(shell git rev-parse HEAD 2>/dev/null || echo unknown)
GIT_BRANCH := $(shell git rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)
VERSION    := $(shell git describe --tags --always --dirty 2>/dev/null || echo dev)

# Always invoke docker build; BuildKit's layer cache makes a no-op rebuild
# sub-second, and GIT_SHA/VERSION are late-stage ARGs, so this keeps the baked
# git metadata accurate without a stamp file that can't see commit/branch changes.
build-image: ## 🐳 Build the Docker image (override tag with TAG=foo)
	docker build \
		--build-arg GIT_SHA=$(GIT_SHA) \
		--build-arg GIT_BRANCH=$(GIT_BRANCH) \
		--build-arg VERSION=$(VERSION) \
		-t $(IMAGE) .

# Enables the `sync-test` feature, which lets MIN_FULL_BLOCKS, SNAP_LIMIT and
# SECONDS_PER_BLOCK be set from the environment. A devnet cannot reach snap
# sync at their production values. Never deploy this image.
build-image-sync-test: ## 🐳 Build a Docker image whose sync thresholds can be overridden
	docker build \
		--build-arg GIT_SHA=$(GIT_SHA) \
		--build-arg GIT_BRANCH=$(GIT_BRANCH) \
		--build-arg VERSION=$(VERSION) \
		--build-arg BUILD_FLAGS="--features sync-test" \
		-t ethrex:sync-test .

run-image: build-image ## 🏃 Run the Docker image
	docker run --rm -p 127.0.0.1:8545:8545 $(IMAGE) --http.addr 0.0.0.0

dev: ## 🏃 Run the ethrex client in DEV_MODE with the InMemory Engine
	cargo run $(PROFILING_CFG) --release -- \
		--dev \
		--datadir memory

ETHEREUM_PACKAGE_REVISION := d47e98799c84a71d94371472e05f5e93030b3a7b
ETHEREUM_PACKAGE_DIR := ethereum-package

checkout-ethereum-package: ## 📦 Checkout specific Ethereum package revision
	@if [ ! -d "$(ETHEREUM_PACKAGE_DIR)" ]; then \
		echo "Cloning ethereum-package repository..."; \
		git clone --quiet https://github.com/ethpandaops/ethereum-package $(ETHEREUM_PACKAGE_DIR); \
	fi
	@cd $(ETHEREUM_PACKAGE_DIR) && \
	CURRENT_REV=$$(git rev-parse HEAD) && \
	if [ "$$CURRENT_REV" != "$(ETHEREUM_PACKAGE_REVISION)" ]; then \
		echo "Current HEAD ($$CURRENT_REV) is not the target revision. Checking out $(ETHEREUM_PACKAGE_REVISION)..."; \
		git fetch --quiet && \
		git checkout --quiet $(ETHEREUM_PACKAGE_REVISION); \
	else \
		echo "ethereum-package is already at the correct revision."; \
	fi

ENCLAVE ?= lambdanet
KURTOSIS_CONFIG_FILE ?= ./fixtures/networks/default.yaml

# If on a Mac, use OrbStack to run Docker containers because Docker Desktop doesn't work well with Kurtosis
localnet: build-image checkout-ethereum-package ## 🌐 Start kurtosis network
	@set -e; \
	trap 'printf "\nStopping localnet...\n"; $(MAKE) stop-localnet || true; exit 0' INT TERM HUP QUIT; \
	cp metrics/provisioning/grafana/dashboards/common_dashboards/ethrex_l1_perf.json ethereum-package/src/grafana/ethrex_l1_perf.json; \
	kurtosis run --enclave $(ENCLAVE) ethereum-package --args-file $(KURTOSIS_CONFIG_FILE); \
	CID=$$(docker ps -q --filter ancestor=$(IMAGE) | head -n1); \
	if [ -n "$$CID" ]; then docker logs -f $$CID || true; else echo "No ethrex container found; skipping logs."; fi

stop-localnet: ## 🛑 Stop local network
	kurtosis enclave stop $(ENCLAVE)
	kurtosis enclave rm $(ENCLAVE) --force

# Local hive runs read the same pins CI does, so a bump lands in one place and
# the two can't drift. Each pin is a plain scalar, so `sed` extracts it without
# making the Makefile depend on `yq`.
HIVE_PINS := .github/config/hive/pins.yaml
hive_pin = $(shell sed -n 's/^$(1): *//p' $(HIVE_PINS))
# The hive commit CI runs. Override with a branch or another commit to try one.
# rpc-compat has its own hive commit and execution-apis commit, and
# consume-wirex its own hive commit and image, as in CI; the pin file says why.
# The simulator is the one `run-hive` (SIMULATION) or `run-hive-eels` (EELS_SIM)
# is given.
HIVE_SIM := $(or $(SIMULATION),$(EELS_SIM))
ifeq ($(HIVE_SIM),ethereum/rpc-compat)
HIVE_BRANCH ?= $(call hive_pin,rpc_compat_hive_version)
SIM_BUILDARG_FLAG = --sim.buildarg "branch=$(call hive_pin,rpc_compat_branch)"
else ifeq ($(HIVE_SIM),ethereum/eels/consume-wirex)
HIVE_BRANCH ?= $(call hive_pin,consume_wirex_hive_version)
HIVE_EELS_TAG ?= $(call hive_pin,consume_wirex_tag)
else
HIVE_BRANCH ?= $(call hive_pin,hive_version)
endif
# An EELS simulator takes its image tag also when `run-hive` runs it.
ifneq ($(filter ethereum/eels/%,$(SIMULATION)),)
SIM_BUILDARG_FLAG = --sim.buildarg "tag=$(HIVE_EELS_TAG)"
endif

# Fetching the ref and checking out FETCH_HEAD works for a commit and for a
# branch alike, which `git clone --branch` and `git pull` do not. An empty ref
# would make `git fetch` take the default branch and build a hive other than
# the pinned one without saying so, hence the check.
setup-hive: ## 🐝 Set up Hive testing framework
	@test -n "$(HIVE_BRANCH)" || { echo "setup-hive: no hive commit for this simulation in $(HIVE_PINS)"; exit 1; }
	if [ ! -d "hive" ]; then git clone https://github.com/ethereum/hive; fi
	cd hive && \
		git fetch origin "$(HIVE_BRANCH)" && \
		git checkout --detach FETCH_HEAD && \
		go build .

TEST_PATTERN ?= /
SIM_LOG_LEVEL ?= 3
SIM_PARALLELISM ?= 16

# Runs a Hive testing suite. A web interface showing the results is available at http://127.0.0.1:8080 via the `view-hive` target.
# The endpoints tested can be filtered by supplying a test pattern in the form "/endpoint_1|endpoint_2|..|endpoint_n".
# For example, to run the rpc-compat suites for eth_chainId & eth_blockNumber, you should run:
# `make run-hive SIMULATION=ethereum/rpc-compat TEST_PATTERN="/eth_chainId|eth_blockNumber"`
# The simulation log level can be set using SIM_LOG_LEVEL (from 1 up to 4).

HIVE_CLIENT_FILE := ../fixtures/hive/clients.yaml

run-hive: build-image setup-hive ## 🧪 Run Hive testing suite
	- cd hive && ./hive --client-file $(HIVE_CLIENT_FILE) --client ethrex --sim $(SIMULATION) --sim.limit "$(TEST_PATTERN)" --sim.parallelism $(SIM_PARALLELISM) --sim.loglevel $(SIM_LOG_LEVEL) $(SIM_BUILDARG_FLAG)
	$(MAKE) view-hive

run-hive-all: build-image setup-hive ## 🧪 Run all Hive testing suites
	- cd hive && ./hive --client-file $(HIVE_CLIENT_FILE) --client ethrex --sim ".*" --sim.parallelism $(SIM_PARALLELISM) --sim.loglevel $(SIM_LOG_LEVEL)
	$(MAKE) view-hive

run-hive-debug: build-image setup-hive ## 🐞 Run Hive testing suite in debug mode
	cd hive && ./hive --sim $(SIMULATION) --client-file $(HIVE_CLIENT_FILE)  --client ethrex --sim.loglevel 4 --sim.limit "$(TEST_PATTERN)" --sim.parallelism "$(SIM_PARALLELISM)" --docker.output $(SIM_BUILDARG_FLAG)

# EELS Hive
TEST_PATTERN_EELS ?= .*fork_Paris.*|.*fork_Shanghai.*|.*fork_Cancun.*|.*fork_Prague.*
run-hive-eels: build-image setup-hive ## 🧪 Generic command for running Hive EELS tests. Specify EELS_SIM
	- cd hive && ./hive --client-file $(HIVE_CLIENT_FILE) --client ethrex --sim $(EELS_SIM) --sim.limit "$(TEST_PATTERN_EELS)" --sim.parallelism $(SIM_PARALLELISM) --sim.loglevel $(SIM_LOG_LEVEL) --sim.buildarg tag=$(HIVE_EELS_TAG)

run-hive-snap2: build-image ## 🧪 Run the hive devp2p snap/2 (EIP-8189) conformance suite
	cd hive && ./hive --client-file $(HIVE_CLIENT_FILE) --client ethrex --sim devp2p --sim.limit "snap2" --sim.loglevel $(SIM_LOG_LEVEL)

run-hive-eels-engine: ## Run hive EELS Engine tests
	$(MAKE) run-hive-eels EELS_SIM=ethereum/eels/consume-engine

run-hive-eels-rlp: ## Run hive EELS RLP tests
	$(MAKE) run-hive-eels EELS_SIM=ethereum/eels/consume-rlp

run-hive-eels-blobs: ## Run hive EELS Blobs tests
	$(MAKE) run-hive-eels EELS_SIM=ethereum/eels/execute-blobs

# `tag` is the EELS simulator image tag of the pinned fixture release, which hive
# takes as `--sim.buildarg tag=`.
HIVE_EELS_TAG ?= $(call hive_pin,tag)
# `fork_.*Amsterdam` rather than `fork_Amsterdam` so the BPO2->Amsterdam activation
# fixtures (`fork_BPO2ToAmsterdamAtTime15k`) are swept alongside the Amsterdam ones.
# The daily report's Amsterdam jobs use `fork_Amsterdam` instead, because there
# those fixtures run in the Osaka and BPO jobs.
AMSTERDAM_FORK_PATTERN ?= .*fork_.*Amsterdam.*
run-hive-eels-amsterdam: build-image setup-hive ## 🧪 Run hive EELS Amsterdam Engine tests
	- cd hive && ./hive --client-file $(HIVE_CLIENT_FILE) --client ethrex --sim ethereum/eels/consume-engine --sim.limit "$(AMSTERDAM_FORK_PATTERN)" --sim.parallelism $(SIM_PARALLELISM) --sim.loglevel $(SIM_LOG_LEVEL) --sim.buildarg tag=$(HIVE_EELS_TAG)

run-hive-eels-bal-quick: build-image setup-hive ## 🧪 Run hive EELS quick tests for the Amsterdam EIPs
	- cd hive && ./hive --client-file $(HIVE_CLIENT_FILE) --client ethrex --sim ethereum/eels/consume-engine --sim.limit ".*(2780|7708|7732|7778|7843|7928|7954|7975|7976|7981|7997|8024|8037|8038|8045|8061|8070|8159|8246|8282).*" --sim.parallelism $(SIM_PARALLELISM) --sim.loglevel $(SIM_LOG_LEVEL) --sim.buildarg tag=$(HIVE_EELS_TAG)

# Block-building simulator (execution-specs PR #2679). Not yet upstream in Hive,
# so we install the simulator Dockerfile into the hive clone and patch the
# ethrex hive client to expose the `testing` namespace (testing_buildBlockV1
# lives on the public HTTP port). Defaults to the Amsterdam/BAL fixtures.
# Defaults to the EIPs whose block-building behaviour this simulator exercises, rather
# than every Amsterdam fixture, which pulls in ~21k cross-fork cases. Override with
# BUILD_BLOCK_TEST_PATTERN=$(AMSTERDAM_FORK_PATTERN) for the full sweep.
BUILD_BLOCK_TEST_PATTERN ?= .*(7708|7778|7843|7928|7954|7976|7981|8024|8037).*
# This simulator is still built from source (fixtures/hive/build-block.Dockerfile),
# so it takes the release's fixture bundle and git tag, both derived from the
# image tag, rather than the image tag itself.
BUILD_BLOCK_FIXTURES_URL ?= https://github.com/ethereum/execution-specs/releases/download/tests%40$(HIVE_EELS_TAG)/fixtures.tar.gz
BUILD_BLOCK_EELS_REF ?= tests@$(HIVE_EELS_TAG)
run-hive-build-block: build-image setup-hive ## 🧱 Run hive build-block simulator (testing_buildBlockV1)
	mkdir -p hive/simulators/ethereum/eels/build-block
	cp fixtures/hive/build-block.Dockerfile hive/simulators/ethereum/eels/build-block/Dockerfile
	cd hive && git checkout -- clients/ethrex/ethrex.sh
	sed -i 's/\(--http.api=[a-z0-9,]*\)"/\1,testing"/' hive/clients/ethrex/ethrex.sh
	- cd hive && ./hive --client-file $(HIVE_CLIENT_FILE) --client ethrex --sim ethereum/eels/build-block --sim.limit "$(BUILD_BLOCK_TEST_PATTERN)" --sim.parallelism $(SIM_PARALLELISM) --sim.loglevel $(SIM_LOG_LEVEL) --sim.buildarg fixtures=$(BUILD_BLOCK_FIXTURES_URL) --sim.buildarg branch=$(BUILD_BLOCK_EELS_REF)

clean-hive-logs: ## 🧹 Clean Hive logs
	rm -rf ./hive/workspace/logs

view-hive: ## 🛠️ Builds hiveview with the logs from the hive execution
	cd hive && go build ./cmd/hiveview && ./hiveview --serve --logdir ./workspace/logs

start-node-with-flamegraph: rm-test-db ## 🚀🔥 Starts an ethrex client used for testing
	echo "Running the test-node with LEVM"; \

	sudo -E CARGO_PROFILE_RELEASE_DEBUG=true cargo flamegraph \
	--bin ethrex \
	-- \
	--network fixtures/genesis/l2.json \
	--http.port 1729 \
	--dev \
	--datadir test_ethrex

load-test: ## 🚧 Runs a load-test. Run make start-node-with-flamegraph and in a new terminal make load-node
	cargo run $(PROFILING_CFG) --release --manifest-path ./tooling/load_test/Cargo.toml -- -k ./fixtures/keys/private_keys.txt -t eth-transfers

load-test-erc20:
	cargo run $(PROFILING_CFG) --release --manifest-path ./tooling/load_test/Cargo.toml -- -k ./fixtures/keys/private_keys.txt -t erc20

load-test-fibonacci:
	cargo run $(PROFILING_CFG) --release --manifest-path ./tooling/load_test/Cargo.toml -- -k ./fixtures/keys/private_keys.txt -t fibonacci

load-test-io:
	cargo run $(PROFILING_CFG) --release --manifest-path ./tooling/load_test/Cargo.toml -- -k ./fixtures/keys/private_keys.txt -t io-heavy

rm-test-db:  ## 🛑 Removes the DB used by the ethrex client used for testing
	sudo cargo run --release --bin ethrex -- removedb --force --datadir test_ethrex

fixtures/ERC20/ERC20.bin: ## 🔨 Build the ERC20 contract for the load test
	solc ./fixtures/contracts/ERC20/ERC20.sol -o $@

sort-genesis-files:
	cd ./tooling/genesis && cargo run

bench-rlp: ## ⚡ Bench the RLP decoder/encoder
	cd ./crates/common/rlp && cargo bench

zkevm-bench-setup: ## Install ZisK v1.1.0-alpha toolchain for the zkEVM benchmark (Linux)
	sudo apt-get update
	sudo apt-get install -y xz-utils jq curl build-essential qemu-system libomp-dev libgmp-dev nlohmann-json3-dev protobuf-compiler uuid-dev libgrpc++-dev libsecp256k1-dev libsodium-dev libpqxx-dev nasm libopenmpi-dev openmpi-bin openmpi-common libclang-dev clang gcc-riscv64-unknown-elf
	mkdir -p $(HOME)/.zisk/bin
	curl -fsSL "https://raw.githubusercontent.com/0xPolygonHermez/zisk/v1.1.0-alpha/ziskup/ziskup" -o $(HOME)/.zisk/bin/ziskup
	chmod +x $(HOME)/.zisk/bin/ziskup
	$(HOME)/.zisk/bin/ziskup -v 1.1.0-alpha --nokey -y
	# ziskup installs whatever Rust toolchain release is latest; pin it to the same
	# one CI uses so a guest built here links the same way. See the comment in
	# .github/actions/install-zisk/action.yml for why the two versions are coupled.
	ZISK_HOME=$(HOME)/.zisk $(HOME)/.zisk/bin/cargo-zisk toolchain install -t zisk-3.0.0
	@echo "Add $(HOME)/.zisk/bin to PATH (e.g. export PATH=$(HOME)/.zisk/bin:$$PATH). --nokey skips the (large) proving key — emulation doesn't need it."

# Using & so make calls this recipe only once per run
mermaid-init.js mermaid.min.js &:
	@# Required for mdbook-mermaid to work
	@mdbook-mermaid install . \
		|| (echo "mdbook-mermaid invocation failed, remember to install docs dependencies first with \`make docs-deps\`" \
		&& exit 1)

docs-deps: ## 📦 Install dependencies for generating the documentation
	cargo install --locked --version 0.10.0-alpha mdbook-katex
	cargo install --locked --version 0.12.0 mdbook-linkcheck2
	cargo install --locked --version 0.17.0 mdbook-mermaid

docs: mermaid-init.js mermaid.min.js ## 📚 Generate the documentation
	mdbook build

docs-serve: mermaid-init.js mermaid.min.js ## 📚 Generate and serve the documentation
	mdbook serve --open

update-cargo-lock: ## 📦 Update Cargo.lock files
	cargo tree
	cargo tree --manifest-path crates/guest-program/bin/sp1/Cargo.toml
	# risc0 temporarily skipped: c-kzg 2.1.8 floor exceeds the highest risc0 c-kzg fork tag
	# (v2.1.7-risczero.0), so its lockfile can't resolve. Re-add once a >=2.1.8 tag exists.
	cargo tree --manifest-path crates/guest-program/bin/zisk/Cargo.toml
	cargo tree --manifest-path crates/guest-program/bin/openvm/Cargo.toml
	cargo tree --manifest-path crates/guest-program/stateless-validator/Cargo.toml
	cargo tree --manifest-path crates/guest-program/stateless-validator/bin/sp1/Cargo.toml
	cargo tree --manifest-path crates/guest-program/stateless-validator/bin/zisk/Cargo.toml
	cargo tree --manifest-path crates/guest-program/stateless-validator/bin/openvm/Cargo.toml
	cargo tree --manifest-path crates/l2/tee/quote-gen/Cargo.toml
	cargo tree --manifest-path crates/vm/levm/bench/revm_comparison/Cargo.toml
	cargo tree --manifest-path tooling/zkevm_bench/Cargo.toml
	cargo tree --manifest-path tooling/Cargo.toml
	cargo tree --manifest-path tooling/ef_tests/state/Cargo.toml

# Advisories, duplicate/banned crates and dependency sources, for every lockfile
# that ships in a binary. Keep this list in sync with the matrix in
# .github/workflows/pr-daily_cargo_deny.yaml. The guest locks use their own
# config because bumping them changes the verification keys. Unmaintained and
# unsound advisories are reported as warnings; vulnerabilities fail.
# Needs cargo-deny: `cargo install --locked cargo-deny`.
DENY_CHECK := check -W unmaintained -W unsound advisories bans sources
GUEST_DENY := --config crates/guest-program/deny.toml
deny: ## 🛡️ Check dependency advisories and sources with cargo-deny
	cargo deny --locked --config deny.toml $(DENY_CHECK)
	cargo deny --locked --config deny.toml --manifest-path crates/l2/tee/quote-gen/Cargo.toml $(DENY_CHECK)
	cargo deny --locked $(GUEST_DENY) --manifest-path crates/guest-program/bin/sp1/Cargo.toml $(DENY_CHECK)
	cargo deny --locked $(GUEST_DENY) --manifest-path crates/guest-program/bin/zisk/Cargo.toml $(DENY_CHECK)
	cargo deny --locked $(GUEST_DENY) --manifest-path crates/guest-program/bin/openvm/Cargo.toml $(DENY_CHECK)
	cargo deny --locked $(GUEST_DENY) --manifest-path crates/guest-program/stateless-validator/bin/sp1/Cargo.toml $(DENY_CHECK)
	cargo deny --locked $(GUEST_DENY) --manifest-path crates/guest-program/stateless-validator/bin/zisk/Cargo.toml $(DENY_CHECK)
	cargo deny --locked $(GUEST_DENY) --manifest-path crates/guest-program/stateless-validator/bin/openvm/Cargo.toml $(DENY_CHECK)
	cargo deny --locked $(GUEST_DENY) --manifest-path crates/guest-program-v2/bin/zisk/Cargo.toml $(DENY_CHECK)

check-ere-pins: ## 🔍 Check the stateless-validator guests agree on one ere release
	# Prints the tag on success. Fails if any manifest has moved off it, including
	# to a bare rev -- a rev cannot be matched against the ere compiler/server
	# image tags the release workflow pulls.
	@tag=$$(.github/scripts/zkvm-version.sh --ere-tag) && echo "ere pins agree: $$tag"

check-fixture-pins: ## 🔍 Check the EF fixtures, the hive image tag and the docs name one fixture release
	@.github/scripts/check-fixture-pins.sh

check-cargo-lock: ## 🔍 Check Cargo.lock files are up to date
	cargo metadata --locked > /dev/null
	cargo metadata --locked --manifest-path crates/guest-program/bin/sp1/Cargo.toml > /dev/null
	# risc0 temporarily skipped: c-kzg 2.1.8 floor exceeds the highest risc0 c-kzg fork tag
	# (v2.1.7-risczero.0), so its lockfile can't resolve. Re-add once a >=2.1.8 tag exists.
	# We use metadata so we don't need to have the ZisK toolchain installed and verify compilation
	# if changes made to the source code CI will run with the toolchain
	cargo metadata --locked --manifest-path crates/guest-program/bin/zisk/Cargo.toml > /dev/null
	cargo metadata --locked --manifest-path crates/guest-program/bin/openvm/Cargo.toml > /dev/null
	# The stateless-validator crate and guest bins are each their own workspace, and
	# tag_release builds + signs them with `--guest-dir`. Without a committed
	# lock the published ELF/VK bytes are not pinned. openvm is checked too:
	# `cargo metadata` only resolves, so the newer-rustc requirement that keeps
	# it out of the pr_nostd build matrix does not apply here.
	cargo metadata --locked --manifest-path crates/guest-program/stateless-validator/Cargo.toml > /dev/null
	cargo metadata --locked --manifest-path crates/guest-program/stateless-validator/bin/sp1/Cargo.toml > /dev/null
	cargo metadata --locked --manifest-path crates/guest-program/stateless-validator/bin/zisk/Cargo.toml > /dev/null
	cargo metadata --locked --manifest-path crates/guest-program/stateless-validator/bin/openvm/Cargo.toml > /dev/null
	cargo metadata --locked --manifest-path crates/l2/tee/quote-gen/Cargo.toml > /dev/null
	cargo metadata --locked --manifest-path crates/vm/levm/bench/revm_comparison/Cargo.toml > /dev/null
	# zkevm_bench is a standalone workspace (x86-64-only zisk dep); metadata avoids needing the toolchain
	cargo metadata --locked --manifest-path tooling/zkevm_bench/Cargo.toml > /dev/null
	cargo metadata --locked --manifest-path tooling/Cargo.toml > /dev/null
	cargo metadata --locked --manifest-path tooling/ef_tests/state/Cargo.toml > /dev/null
