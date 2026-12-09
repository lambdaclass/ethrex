# syntax=docker/dockerfile:1.10

# --- Chef base ---
# Slim rust image + apt deps needed to compile native crates (rocksdb, openssl-sys, bindgen).
FROM rust:1.93-slim-bookworm AS chef

RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt,sharing=locked \
    apt-get update && apt-get install -y --no-install-recommends \
        build-essential \
        libclang-dev \
        libssl-dev \
        liburing-dev \
        pkg-config \
        ca-certificates \
        curl \
        git

# Stage `liburing.a` and its `.pc` file outside `/usr` so the Rust `pkg-config`
# crate honors `LIBURING_STATIC=1` (it refuses `static=` for search dirs under
# `/usr`). Keeps `libssl`/`libcrypto` dynamic while guaranteeing `ethrex` has no
# `DT_NEEDED` dependency on `liburing.so.2` (required by upstream ethereum/hive,
# which copies `/usr/local/bin/ethrex` into a bare `ubuntu:24.04` image).
RUN set -eux; \
    MULTIARCH="$(dpkg-architecture -qDEB_HOST_MULTIARCH)"; \
    mkdir -p /opt/liburing-static/lib/pkgconfig; \
    cp "/usr/lib/${MULTIARCH}/liburing.a" /opt/liburing-static/lib/liburing.a; \
    sed -e "s|^libdir=.*|libdir=/opt/liburing-static/lib|" \
        -e "s|^Libs:.*|Libs: -L\${libdir} -luring|" \
        "/usr/lib/${MULTIARCH}/pkgconfig/liburing.pc" \
        > /opt/liburing-static/lib/pkgconfig/liburing.pc; \
    PKG_CONFIG_PATH=/opt/liburing-static/lib/pkgconfig pkg-config --libs --static liburing \
        | grep -q -- '-L/opt/liburing-static/lib'
ENV LIBURING_STATIC=1 \
    PKG_CONFIG_PATH=/opt/liburing-static/lib/pkgconfig

# Match rust-toolchain.toml (pinned nightly for `nightly-tco` tail-call EVM interpreter).
# Include `llvm-tools` so version-matched `llvm-profdata` is available for PGO=1 builds.
RUN rustup toolchain install nightly-2026-11-30 --profile minimal --component rustfmt,clippy,llvm-tools \
    && rustup default nightly-2026-11-30

# Force cargo to fetch git deps via the git CLI instead of libgit2. The bundled
# libgit2 hangs on some hosts/networks inside containers; the CLI also supports
# single-commit fetches for rev-pinned deps.
ENV CARGO_NET_GIT_FETCH_WITH_CLI=true

# Install cargo-chef via prebuilt binary (cargo-binstall) — avoids ~2 min source build.
# cargo-binstall pinned for reproducibility; bump deliberately.
ARG CARGO_BINSTALL_VERSION=v1.19.1
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    # uname -m (NOT $TARGETARCH): cargo-chef is a build-platform tool, must match
    # the stage's execution arch, not the target image arch.
    curl -fsSL --retry 5 --retry-all-errors --retry-connrefused --connect-timeout 30 \
      https://github.com/cargo-bins/cargo-binstall/releases/download/${CARGO_BINSTALL_VERSION}/cargo-binstall-$(uname -m)-unknown-linux-musl.tgz \
      | tar -xz -C /usr/local/cargo/bin \
    && cargo binstall --no-confirm cargo-chef

WORKDIR /ethrex


# --- Planner ---
# Compute the dependency recipe. Fast, invalidated on any source change.
FROM chef AS planner

COPY --link benches ./benches
COPY --link crates ./crates
COPY --link metrics ./metrics
COPY --link cmd ./cmd
COPY --link test ./test
COPY --link tooling/repl ./tooling/repl
COPY --link tooling/monitor ./tooling/monitor
COPY --link tooling/runner ./tooling/runner
COPY --link tooling/history_validator ./tooling/history_validator
COPY --link tooling/partial ./tooling/partial
COPY --link Cargo.toml Cargo.lock ./
COPY --link .cargo ./.cargo

RUN cargo chef prepare --recipe-path recipe.json


# --- Builder ---
# Cook deps first on plain builds (PGO=0, cached unless recipe.json changes),
# or run reproducible 2-pass Rust PGO on release builds (PGO=1).
FROM chef AS builder

ARG PROFILE=release
ARG BUILD_FLAGS=""
# Enable RocksDB io_uring batched async I/O by default on Linux Docker builds
# (`liburing.a` is linked statically via `LIBURING_STATIC=1` above so the binary
# has zero runtime dependency on `liburing.so.2`; RocksDB falls back silently to
# synchronous `pread` when a container's seccomp profile blocks `io_uring_setup`).
# Pass `--build-arg IO_URING_FLAGS=""` to opt out.
ARG IO_URING_FLAGS="--features rocksdb-io-uring"
ARG TARGETARCH

# Fetch solc using buildx's TARGETARCH (no shell uname).
# Placed before GIT_SHA/GIT_BRANCH/PGO so this layer is cached across commits and modes.
RUN case "$TARGETARCH" in \
        arm64) SOLC_URL=https://github.com/ethereum/solidity/releases/download/v0.8.31/solc-static-linux-arm ;; \
        amd64) SOLC_URL=https://github.com/ethereum/solidity/releases/download/v0.8.31/solc-static-linux ;; \
        *) echo "unsupported TARGETARCH=$TARGETARCH" >&2; exit 1 ;; \
    esac \
    # --retry-all-errors: github.com release downloads serve bursts of 503s and
    # drop connections mid-transfer. Plain --retry ignores both.
    && curl -fsSL --retry 5 --retry-all-errors --retry-connrefused --connect-timeout 30 \
        -o /usr/bin/solc "$SOLC_URL" \
    && chmod +x /usr/bin/solc

# vergen-git2 reads .git unless these env vars are set. Pass via build args
# so we don't ship the 1 GB .git directory into the build context.
ARG GIT_BRANCH=unknown
ARG GIT_SHA=unknown
ENV VERGEN_GIT_BRANCH=$GIT_BRANCH \
    VERGEN_GIT_SHA=$GIT_SHA \
    VERGEN_IDEMPOTENT=1

COPY --from=planner --link /ethrex/recipe.json recipe.json

# Set PGO=1 to run reproducible 2-pass Rust PGO (used by release Docker builds).
# Validated strictly in shell (never via dynamic `FROM`) so invalid values fail
# fast without triggering external image lookups. Skips `cargo chef cook` when
# PGO=1 to avoid a redundant third full dependency compile and extra peak disk.
ARG PGO=0

RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/ethrex/target,id=ethrex-target-${TARGETARCH},sharing=locked \
    <<'EOF'
set -eu
case "$PGO" in
    0)
        cargo chef cook --profile "$PROFILE" --recipe-path recipe.json ${IO_URING_FLAGS:-} ${BUILD_FLAGS:-}
        ;;
    1)
        ;;
    *)
        echo "unsupported PGO=$PGO (expected 0 or 1)" >&2
        exit 1
        ;;
esac
EOF

COPY --link benches ./benches
COPY --link crates ./crates
COPY --link cmd ./cmd
COPY --link metrics ./metrics
COPY --link test ./test
COPY --link tooling/repl ./tooling/repl
COPY --link tooling/monitor ./tooling/monitor
COPY --link tooling/runner ./tooling/runner
COPY --link tooling/history_validator ./tooling/history_validator
COPY --link tooling/partial ./tooling/partial
COPY --link Cargo.toml Cargo.lock ./
COPY --link .cargo ./.cargo
# Only these fixture subdirs are needed at build time: genesis/ and keys/ are
# embedded via include_str!/include_bytes!, and fixtures/pgo/ (544 KB, non-LFS)
# provides the Osaka base genesis + system contracts used by `ethrex pgo-train`
# (and the post-build smoke test).
COPY --link fixtures/genesis ./fixtures/genesis
COPY --link fixtures/keys ./fixtures/keys
COPY --link fixtures/pgo ./fixtures/pgo

ENV COMPILE_CONTRACTS=true

# Combine build + extract in one RUN so the target cache mount is still mounted.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    --mount=type=cache,target=/ethrex/target,id=ethrex-target-${TARGETARCH},sharing=locked \
    <<'EOF'
set -eu

case "$PROFILE" in
    dev|test) PROFILE_DIR="debug" ;;
    bench)    PROFILE_DIR="release" ;;
    *)        PROFILE_DIR="$PROFILE" ;;
esac

mkdir -p /ethrex/bin

case "$PGO" in
    0)
        cargo build --profile "$PROFILE" ${IO_URING_FLAGS:-} ${BUILD_FLAGS:-}
        cp "/ethrex/target/${PROFILE_DIR}/ethrex" /ethrex/bin/ethrex
        ;;
    1)
        HOST_TRIPLE="$(rustc -vV | awk '/^host: / {print $2}')"
        if [ -z "$HOST_TRIPLE" ]; then
            echo "failed to determine rustc host triple" >&2
            exit 1
        fi
        LLVM_PROFDATA="$(rustc --print sysroot)/lib/rustlib/${HOST_TRIPLE}/bin/llvm-profdata"
        if [ ! -x "$LLVM_PROFDATA" ]; then
            echo "missing executable llvm-profdata at $LLVM_PROFDATA" >&2
            exit 1
        fi

        # Prevent ambient RUSTFLAGS from overriding target.<triple>.rustflags in .cargo/config.toml.
        unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS

        cleanup() {
            rm -rf /tmp/pgo-target /tmp/pgo-raw /tmp/pgo-seed-raw /tmp/pgo-db /tmp/pgo.profdata /tmp/pgo-seed.log /tmp/pgo-train.log
        }
        trap cleanup EXIT
        cleanup
        mkdir -p /tmp/pgo-raw /tmp/pgo-seed-raw

        # Pass 1: build instrumented binary in an isolated target dir so /ethrex/target
        # is untouched. Passing --target and --config target.<triple>.rustflags=[...]
        # appends to .cargo/config.toml (preserving amd64 x86-64-v3/+avx2 without
        # duplicating flags, and adding no x86 flags on arm64) while keeping build
        # scripts & proc-macros uninstrumented on host.
        CARGO_TARGET_DIR=/tmp/pgo-target \
            cargo build \
                --target "$HOST_TRIPLE" \
                --profile "$PROFILE" \
                --config "target.${HOST_TRIPLE}.rustflags=[\"-Cprofile-generate=/tmp/pgo-raw\"]" \
                ${IO_URING_FLAGS:-} ${BUILD_FLAGS:-}

        # Belt-and-suspenders: clear /tmp/pgo-raw before training so only the
        # steady-state training run's profiles can be merged.
        rm -rf /tmp/pgo-raw /tmp/pgo-seed-raw
        mkdir -p /tmp/pgo-raw /tmp/pgo-seed-raw

        # Phase 1 (unmerged seed): materialize two SST-backed Osaka DBs (complete FlatKeyValue,
        # L0 Bloom + L6 Ribbon SSTs, BlobDB, LZ4 block SSTs): (1) SST-backed fixtures/pgo/chain.rlp
        # and (2) deep 8,192-account / 24,576-slot multi-shard SST + full TCO corpus. Discard seed
        # .profraw so cold-genesis / SST=0 / fkv_complete=false samples never pollute PGO weights.
        if ! RAYON_NUM_THREADS=4 \
            TOKIO_WORKER_THREADS=4 \
            LLVM_PROFILE_FILE="/tmp/pgo-seed-raw/seed-%p-%m.profraw" \
            "/tmp/pgo-target/${HOST_TRIPLE}/${PROFILE_DIR}/ethrex" \
                --network /ethrex/fixtures/pgo/genesis.json \
                pgo-train --dir /tmp/pgo-db --chain /ethrex/fixtures/pgo/chain.rlp --phase seed > /tmp/pgo-seed.log 2>&1; then
            cat /tmp/pgo-seed.log >&2
            exit 1
        fi
        cat /tmp/pgo-seed.log
        rm -rf /tmp/pgo-seed-raw

        # Phase 2 (profiled steady-state training): reopen both SST-backed DBs with cold
        # HyperClockCache & active FlatStateCache, replay mainnet-mix fixtures/pgo/chain.rlp
        # blocks 7..=24 (4 via loopback Auth-RPC + PrewarmedTrieHandoff, 14 via bounded pipeline
        # at mainnet DB_COMMIT_THRESHOLD) plus 12 lean deep-SST/full-TCO/BlobDB/eth_call blocks.
        if ! RAYON_NUM_THREADS=4 \
            TOKIO_WORKER_THREADS=4 \
            LLVM_PROFILE_FILE="/tmp/pgo-raw/ethrex-%p-%m.profraw" \
            "/tmp/pgo-target/${HOST_TRIPLE}/${PROFILE_DIR}/ethrex" \
                --network /ethrex/fixtures/pgo/genesis.json \
                pgo-train --dir /tmp/pgo-db --chain /ethrex/fixtures/pgo/chain.rlp --phase train > /tmp/pgo-train.log 2>&1; then
            cat /tmp/pgo-train.log >&2
            exit 1
        fi
        cat /tmp/pgo-train.log
        if ! grep -qF "chain_final_block=24 chain_final_hash=0x19ae782d3d95a8c1b692799d8962b5f1ee17da718974b5277e416eb16def1008 " /tmp/pgo-train.log \
            || ! grep -qF "final_block=20 final_hash=0x186ec723272ae1f917d85516c4365071d1578a85668afb12e1dd7e1fa09f55d4 " /tmp/pgo-train.log \
            || ! grep -qF "PGO train completed chain_blocks=18 " /tmp/pgo-train.log \
            || ! grep -qF "fkv_complete=true " /tmp/pgo-train.log; then
            echo "expected SST-backed PGO training canonical tips 0x19ae782d... and 0x186ec723... with fkv_complete=true" >&2
            exit 1
        fi

        set -- /tmp/pgo-raw/ethrex-*.profraw
        if [ ! -f "$1" ]; then
            echo "PGO training produced no .profraw files in /tmp/pgo-raw" >&2
            exit 1
        fi
        "$LLVM_PROFDATA" merge -o /tmp/pgo.profdata "$@"
        if [ ! -s /tmp/pgo.profdata ]; then
            echo "merged /tmp/pgo.profdata is empty" >&2
            exit 1
        fi

        # Wipe Pass 1 target artifacts (reclaiming disk space and preventing stale
        # instrumented objects) while retaining compiled host proc-macros/build scripts.
        rm -rf "/tmp/pgo-target/${HOST_TRIPLE}" /tmp/pgo-raw /tmp/pgo-db

        # Pass 2: build final PGO-optimized binary using the merged profile.
        CARGO_TARGET_DIR=/tmp/pgo-target \
            cargo build \
                --target "$HOST_TRIPLE" \
                --profile "$PROFILE" \
                --config "target.${HOST_TRIPLE}.rustflags=[\"-Cprofile-use=/tmp/pgo.profdata\"]" \
                ${IO_URING_FLAGS:-} ${BUILD_FLAGS:-}

        cp "/tmp/pgo-target/${HOST_TRIPLE}/${PROFILE_DIR}/ethrex" /ethrex/bin/ethrex
        ;;
    *)
        echo "unsupported PGO=$PGO (expected 0 or 1)" >&2
        exit 1
        ;;
esac

# Fail closed if liburing ever regresses to dynamic linking in either PGO=0 or PGO=1.
DYNAMIC_OUT="$(LC_ALL=C readelf -d /ethrex/bin/ethrex)"
if printf '%s\n' "$DYNAMIC_OUT" | grep -q '(NEEDED).*liburing'; then
    echo "ERROR: ethrex dynamically links liburing; expected static liburing.a" >&2
    exit 1
fi
EOF


# --- Runtime ---
# ubuntu:24.04 keeps glibc + libssl3 available. Network genesis/bootnodes are
# embedded into the binary via include_str!, so no extra files are needed.
FROM ubuntu:24.04

ARG GIT_SHA=unknown
ARG VERSION=dev
ARG PGO=0

LABEL org.opencontainers.image.title="ethrex" \
      org.opencontainers.image.description="Rust Ethereum execution client" \
      org.opencontainers.image.source="https://github.com/lambdaclass/ethrex" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.revision="${GIT_SHA}" \
      org.opencontainers.image.version="${VERSION}" \
      org.ethrex.pgo="${PGO}"

RUN --mount=type=cache,target=/var/cache/apt,sharing=locked \
    --mount=type=cache,target=/var/lib/apt,sharing=locked \
    apt-get update && apt-get install -y --no-install-recommends \
        libssl3 \
        ca-certificates

WORKDIR /usr/local/bin

COPY --from=builder --link /ethrex/bin/ethrex /usr/local/bin/ethrex

# Common ports:
# -  8545: RPC
# -  8551: EngineAPI
# - 30303: Discovery (tcp+udp)
# -  9090: Metrics
# -  1729: L2 RPC
# -  3900: L2 Proof Coordinator
EXPOSE 8545 8551 9090 1729 3900 30303/tcp 30303/udp

ENTRYPOINT ["ethrex"]
