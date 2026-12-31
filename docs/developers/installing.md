# Setting up a development environment for ethrex

## Prerequisites

- [Rust](https://www.rust-lang.org/tools/install)
- [Git](https://git-scm.com/downloads)
- [Docker](https://www.docker.com/get-started/)

## Cloning the repo

The full code of ethrex is available at [GitHub](https://github.com/lambdaclass/ethrex) and can be cloned using git

```
git clone https://github.com/lambdaclass/ethrex && cd ethrex
```

## Building the ethrex binary

Ethrex can be built using cargo

To build the client run
```
cargo build --release --bin ethrex
```

the following features can be enabled with `--features <features>`

|Feature|Description|
|-------|-----------|
|**default**|Enables `ethrexdb`, `c-kzg`, `secp256k1`, `metrics`, `jemalloc`, `dev`, `rayon`, `nightly-tco` and `fork`|
|debug|Enables [debug mode](../vm/levm/debug.md) for LEVM|
|**dev**|Makes the [--dev](./l1/dev-mode.md) flag available|
|**metrics**|Enables metrics gathering for use with a monitoring stack|
|**c-kzg**|Enables the c-kzg crate instead of kzg-rs|
|**ethrexdb**|Enables EthrexDB, the database of the Ethereum state and the chain history|
|l2-sql|Enables sql as the database for the L2 batch data|
|sp1|Enables the sp1 backend for the L2 prover|
|risc0|Enables the risc0 backend for the L2 prover|
|gpu|Enables CUDA support for the zk backends risc0 and sp1|

**Bolded** are features enabled by default

Additionally the environment variable `COMPILE_CONTRACTS` can be set to `true` to enable embedding the solidity contracts used by the rollup, into the binary to enable the [L2 dev mode](../developers/l2/dev-mode.md).

## Using the Nix dev shell

As an alternative to installing the prerequisites by hand, you can use the dev shell in `flake.nix`. With [Nix](https://nixos.org/download/) installed and [flakes](https://wiki.nixos.org/wiki/Flakes) enabled, run this from the repository root:

```
nix develop
```

The shell provides the toolchain from `rust-toolchain.toml`, the native build dependencies and `solc`. On Linux it also provides a static `liburing` for the `rocksdb-io-uring` feature. It is available on `x86_64-linux`, `aarch64-linux` and `aarch64-darwin`.

`nix develop .#perf` adds `llvm-tools` (for `llvm-profdata`) and, on `x86_64-linux`, LLVM 20 BOLT.

The shell turns off Nix's `fortify` hardening, because it breaks the `jemalloc` build in unoptimized profiles. This also applies to release builds made inside the shell.

The shell does not include Docker or the zkVM prover toolchains.

## Building the docker image

The Dockerfile is located at the root of the repository and can be built by running

```
docker build -t ethrex .
```

Build arguments:
- `PROFILE`: Cargo profile to use (default: `release`). Example: `release-with-debug-assertions`
- `BUILD_FLAGS`: Additional cargo flags (features, etc.)

```
# Custom profile
docker build -t ethrex --build-arg PROFILE="release-with-debug-assertions" .

# With features
docker build -t ethrex --build-arg BUILD_FLAGS="--features l2" .

# Both
docker build -t ethrex --build-arg PROFILE="release-with-debug-assertions" --build-arg BUILD_FLAGS="--features l2" .
```
