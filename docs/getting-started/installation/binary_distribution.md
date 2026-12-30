# Install ethrex (binary distribution)

This guide explains how to quickly install the latest pre-built ethrex binary for your operating system.

## Prerequisites

- [curl](https://curl.se/download.html) (for downloading the binary)

## Download the latest release

Download the latest ethrex release for your OS from the <a href="https://github.com/lambdaclass/ethrex/releases/latest" target="_blank">GitHub Releases page</a>.

### Linux x86_64

```sh
curl -L https://github.com/lambdaclass/ethrex/releases/latest/download/ethrex-linux-x86_64 -o ethrex
```

#### Linux x86_64 with GPU support (for L2 prover)

If you want to run an L2 prover with GPU acceleration, download the GPU-enabled L2 binary:

```sh
curl -L https://github.com/lambdaclass/ethrex/releases/latest/download/ethrex-l2-linux-x86_64-gpu -o ethrex
```

### Linux ARM (aarch64)

```sh
curl -L https://github.com/lambdaclass/ethrex/releases/latest/download/ethrex-linux-aarch64 -o ethrex
```

#### Linux ARM (aarch64) with GPU support (for L2 prover)

If you want to run an L2 prover with GPU acceleration, download the GPU-enabled L2 binary:

```sh
curl -L https://github.com/lambdaclass/ethrex/releases/latest/download/ethrex-l2-linux-aarch64-gpu -o ethrex
```

### macOS (Apple Silicon, aarch64)

```sh
curl -L https://github.com/lambdaclass/ethrex/releases/latest/download/ethrex-macos-aarch64 -o ethrex
```

## Set execution permissions

Make the binary executable:

```sh
chmod +x ethrex
```

## (Optional) Move to a directory in your `$PATH`

To run `ethrex` from anywhere, move it to a directory in your `$PATH` (e.g., `/usr/local/bin`):

```sh
sudo mv ethrex /usr/local/bin/
```

## Storage backend

The Linux L1 binaries (`ethrex-linux-x86_64` and `ethrex-linux-aarch64`) include EthrexDB v6, like the Docker image. All nodes use it. Datadirs with RocksDB files are refused, also those that already have an `ethrexdb.dat`: start with a fresh datadir and resync. See [Storage backend](../../l1/running/configuration.md#storage-backend) for upgrades, migration and rollback.

## Verify the installation

Check that Ethrex is installed and working:

```sh
ethrex --version
```
