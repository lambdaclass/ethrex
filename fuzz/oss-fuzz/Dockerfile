# Draft of projects/ethrex/Dockerfile for google/oss-fuzz. Not submitted: see README.md.
FROM gcr.io/oss-fuzz-base/base-builder-rust
# ethrex-rpc reaches OpenSSL through reqwest, and c-kzg and the secp256k1 bindings build
# C code; the base image brings clang.
RUN apt-get update && apt-get install -y pkg-config libssl-dev zip
RUN git clone --depth 1 https://github.com/lambdaclass/ethrex ethrex
# The base image's nightly (pinned with RUSTUP_TOOLCHAIN) is older than LEVM needs, so the
# repository's pinned nightly is installed and build.sh selects it.
RUN rustup toolchain install "$(sed -n 's/^channel = "\(.*\)"/\1/p' ethrex/rust-toolchain.toml)" \
      --profile minimal --component rust-src
WORKDIR $SRC/ethrex
COPY build.sh $SRC/
