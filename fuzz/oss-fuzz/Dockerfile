# Draft of projects/ethrex/Dockerfile for google/oss-fuzz. Not submitted: see README.md.
FROM gcr.io/oss-fuzz-base/base-builder-rust
# ethrex-rpc reaches OpenSSL through reqwest, and c-kzg and the secp256k1 bindings build
# C code; the base image brings clang.
RUN apt-get update && apt-get install -y pkg-config libssl-dev zip
RUN git clone --depth 1 https://github.com/lambdaclass/ethrex ethrex
WORKDIR $SRC/ethrex
COPY build.sh $SRC/
