# ethrex-guest v2

**Ethereum execution, built from the ground up for proving.**

ethrex-guest is LambdaClass's Ethereum stateless validation guest, written from scratch in Rust for the computational and memory constraints of zkVMs. Given a block and a witness of the state it touches, it re-executes the block inside the zkVM and commits to the request, its validity, the chain ID and the schema ID. ZisK is the first proving backend.

We are building toward real-time Ethereum proving on accessible hardware, with an implementation that engineers can inspect, test and work toward formally verifying. The [initial integration, PR #7609](https://github.com/lambdaclass/ethrex/pull/7609), reports **38.3k lines of guest code**, **1,013 host tests** and **33,864 passing stateless conformance fixtures**. Its code count covers Rust in `crates/*/src` and `bin/zisk` outside test modules, with comments and blank lines counted separately.

## Performance

The following results come from the **experimental candidate `c006b4c`, benchmark ELF `e489fcb8`**, recorded in the V3.11 editorial benchmark package. They are **not measurements of the revision merged in PR #7609**. The GPU report describes a build with byte-identical executable code (`.text`) and identical emulator cost to that benchmark ELF; it does not establish that the full ELFs are identical. See the [benchmark provenance](assets/benchmarks/README.md) for the exact builds and figure sources.

### Mainnet blocks, one consumer GPU

On a single **NVIDIA RTX 5090**, using **ZisK v1.4.0-alpha**, the candidate proved 99 sampled Ethereum Mainnet blocks with a **median latency of 8.05 seconds**. **95 of 99** finished in under 12 seconds, and all 99 proofs verified with the expected public output.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/benchmarks/proving-distribution.dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="assets/benchmarks/proving-distribution.light.svg">
  <img src="assets/benchmarks/proving-distribution.light.png" width="730" alt="Experimental c006b4c, benchmark ELF e489fcb8. ZisK v1.4.0-alpha on one RTX 5090: 99 Mainnet blocks, median 8.05 seconds, 81/99 under 10 seconds, 95/99 under 12 seconds, maximum 14.30 seconds. All 99 proofs verified. Histogram uses one-second bins.">
</picture>

The sample spans blocks **26,488,953–26,494,891**, sampled on November 25, 2026. The machine had one RTX 5090 with 32 GB VRAM, 32 CPU cores and 60 GB RAM. A persistent prover processed one block at a time; latency runs from **prepared input submission to proof receipt**, excluding input preparation, one-time ROM setup and subsequent proof verification. These results show progress toward real-time proving; this sample does not establish that Ethereum's full real-time proving requirements have been met.

### Lower proving work across six guests

The candidate had the **lowest aggregate ZisK TOTAL cost** among six evaluated guests at each tested gas limit: **60M, 100M, 150M and 200M**. It also had the lowest aggregate cost in each benchmark category at each limit: instructions, precompiles, scenarios and EIP-7928. Individual workloads vary.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/benchmarks/relative-total-cost.dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="assets/benchmarks/relative-total-cost.light.svg">
  <img src="assets/benchmarks/relative-total-cost.light.png" width="800" alt="Experimental c006b4c, ELF e489fcb8. Aggregate ZisK TOTAL cost on 4,769 workloads validated by all six guests, normalized to ethrex-guest at 1.00×: Nethermind 1.32×, zesu 1.83×, previous ethrex 2.52×, reth 2.69×, Nimbus 7.12×. Nimbus is included in the comparison but omitted from the bars for readability. Modeled proving work, not GPU time.">
</picture>

All six guests ran the same unmodified `tests-zkevm-benchmark@v21.0.7` inputs, schema `0x1501`, on `ziskemu 1.4.0-alpha (64a1f16)`. Every output was compared with the fixture's expected **43 bytes**. The candidate validated all **4,891 workloads**; cost comparisons use only the **4,769 workloads successfully validated by all six guests**. For each guest, we sum TOTAL cost across those identical workloads and divide by the candidate's sum.

**Nimbus remains part of that six-way common set:** its aggregate cost is **7.12×** the candidate's. The bars omit Nimbus for readability. The previous ethrex guest is `guest-program` at v33.0.0, not this crate's merged revision. ZisK TOTAL (`ziskemu -X`) models proving work; **the 2.52× cost ratio does not imply a GPU speedup of the same size**.

### Memory headroom from 60M to 200M gas

Peak observed guest heap utilization rose from **16.0% at 60M** to **20.3% at 200M**, with **zero heap exhaustion failures** for the candidate across the evaluated workloads.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/benchmarks/memory-headroom.dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="assets/benchmarks/memory-headroom.light.svg">
  <img src="assets/benchmarks/memory-headroom.light.png" width="740" alt="Experimental c006b4c, ELF e489fcb8. Peak guest heap use on successful workloads at 60M, 100M, 150M and 200M gas: ethrex-guest 16.0%, 16.0%, 17.9%, 20.3%; reth 63.5%, 86.2%, 87.2%, 93.4%; previous ethrex 78.3%, 87.4%, 90.2%, 99.0%. Separate heap exhaustion failures: ethrex-guest 0/0/0/0, reth 14/17/23/27, previous ethrex 1/4/26/31.">
</picture>

These are maxima over **each guest's successfully validated workloads**, not maxima over the six-way common set; different inputs may produce the peaks. Heap exhaustion failures appear separately in the figure. Nethermind, zesu and Nimbus do not expose comparable heap metrics in these builds. Guest heap use is distinct from the GPU prover's VRAM use.

## Designed for provable execution

An independent implementation lets us shape the execution engine around zkVM costs and memory limits:

- **An EVM built for zkVMs:** a threaded interpreter, specialized instruction sequences, and accelerated arithmetic and cryptography behind the `Crypto` interface.
- **Direct witness access:** zero-copy input decoding, indexed witness reads and post-state root reconstruction without importing a full node's storage machinery.
- **Controlled memory use:** bounded hash tables, explicit frame management and reusable buffers, with allocation planned for the block.
- **Explicit validation:** strict decoding of prover-supplied data, checks on prover hints, and failure outcomes that follow the execution specification.

The six core libraries use `no_std` with `alloc`. This directory is a **standalone Cargo workspace**, excluded from ethrex's root workspace. In the initial integration, no other ethrex crate depends on it. The separate [`bin/zisk`](bin/zisk) workspace owns the runtime, I/O, allocator and its own lockfile.

The ZisK ELF links only **three external crates directly**: `ziskos` and `zisk-definitions` at ZisK `v1.4.0-alpha`, and `zkvm-interface`, pinned by commit. Only `bin/zisk` links `ziskos`. Host cryptographic libraries and reference Ethereum implementations stay in non-zkVM dependencies, host features and test tools; they do not enter the guest ELF.

## Getting started

### Run the host tests

The library workspace needs **Rust 1.95 or newer** and pins **1.97.1** in `rust-toolchain.toml`. Run Cargo from this directory so it uses that toolchain:

```bash
cd crates/guest-program-v2
cargo test --release --workspace
```

To execute an input natively, enable the `crypto` crate's `host` feature and use:

```rust
let output: [u8; 43] = stateless::run(&input, &crypto::HostCrypto);
```

### Build and run on ZisK

Use the [ZisK build and execution guide](bin/zisk/README.md#build) for **Linux x86-64**, **ZisK v1.4.0-alpha** and the **`zisk-4.1.0` toolchain**. It covers installation, the release ELF, `ziskemu` input framing and a worked example.

Follow the complete reproducible build recipe there: its compiler flags enable unaligned scalar memory access and disable LLVM tail merging; a fixed build path and path remapping remove machine-specific paths. The pinned toolchain and recipe allow rebuilding the ELF from a given source revision. A bare `cargo-zisk build --release` without those settings is not the documented reproducible recipe.

## Correctness and security

The reference behavior is `ethereum/execution-specs` at **`tests-zkevm@v21.0.7`**. The [initial merge](https://github.com/lambdaclass/ethrex/pull/7609) reports **1,013 host tests** and **33,864 stateless conformance fixtures passing byte-for-byte output comparison**.

Host tests use established cryptographic implementations as oracles: `k256`, `p256`, `sha2`, `ripemd`, `tiny-keccak`, arkworks' BN254, `blst` and `c-kzg`. SSZ tests check `0x1401` against eth-act's schema crate. Differential fuzzing compares transactions with LEVM, revm and geth; the execution specifications adjudicate disagreements. The design documents describe [prover hints and their checks](docs/hints.md) and [memory bounds and failure outcomes](docs/memory-and-errors.md).

### Conformance testing

Prepare the release's `statelessInputBytes` and `statelessOutputBytes` as paired `.bin` and `.out` files using the [conformance guide](conformance/README.md), then run from this directory:

```bash
cargo run --release -p conformance -- \
  --inputs <dir-of-bin-and-out-files> --compare full
```

### Differential fuzzing

Install the external oracles described in the [fuzzing guide](fuzz-diff/README.md), then exercise both supported forks:

```bash
cargo run --release -p fuzz-diff -- \
  --target all --fork all --iterations 2000 --seed 1 \
  --geth-evm <path-to-evm> \
  --spec-python <python-with-execution-specs>
```

The host tools use LEVM at `v29.0.0`, revm `43.0.1`, geth's `evm` at `v1.17.8` and the specification's Python environment. Neither `conformance` nor `fuzz-diff` links into the ZisK ELF.

## Architecture

| Component | Responsibility |
|---|---|
| [`primitives`](crates/primitives) | U256, fixed bytes, strict RLP and bounded hash tables |
| [`ssz`](crates/ssz) | Input decoding, request hash tree root and public output |
| [`crypto`](crates/crypto) | Cryptographic operations, checked hints and backend interface |
| [`trie`](crates/trie) | Witness decoding and reads, state updates and post-state root |
| [`evm`](crates/evm) | Interpreter, state, calls and precompiles |
| [`stateless`](crates/stateless) | Stateless validation entry point |
| [`bin/zisk`](bin/zisk) | Platform-specific I/O, allocator and runtime |
| [`conformance`](conformance) / [`fuzz-diff`](fuzz-diff) | Host-only validation tools |

Start with the [design overview](docs/README.md) and [data flow](docs/data-flow.md) for the execution path, module boundaries and invariants.

## Wire contract

The guest implements the execution specifications' Amsterdam stateless guest at `tests-zkevm@v21.0.7`, plus the BPO2 extension below, following the [eth-act zkEVM standards](https://github.com/eth-act/zkevm-standards) and [guest handbook](https://github.com/eth-act/zkevm-standards/blob/main/handbooks/guest-handbook.md).

**Input:** a **2-byte big-endian schema ID**, followed by an SSZ `StatelessInput` containing a `NewPayloadRequest`, its execution witness (trie nodes, codes and ancestor headers), and the chain ID.

- **`0x1501`: Amsterdam**, using the execution specification's schema.
- **`0x1401`: BPO2**, using eth-act's Electra/Fulu layout. The specification defines no `0x1401` stateless schema; this guest applies the specification's BPO2 state transition to that layout. **The guest does not check the timestamp against BPO2's activation range. The consumer must check that the committed timestamp falls within that range.**

**Public output:** exactly **43 bytes**, concatenated in this order:

| Field | Bytes | Encoding |
|---|---:|---|
| `NewPayloadRequest` hash tree root | 32 | Raw root bytes |
| Block validity | 1 | `01` for valid, `00` for invalid |
| Chain ID | 8 | `u64`, little-endian |
| Schema ID | 2 | `u16`, little-endian |

A valid `0x1401` Mainnet block therefore ends in:

```text
01 | 01 00 00 00 00 00 00 00 | 01 14
```

The fields are validity, chain ID 1 and schema ID `0x1401`. An input that cannot be decoded produces the specification's **43-zero-byte sentinel**. Later validation failures produce a false validity result. Heap exhaustion outside the supported valid class and failed hint checks halt execution without producing a proof; see the [memory and error model](docs/memory-and-errors.md).

## Roadmap

The initial integration introduces this guest as an independent workspace. **Integration with ethrex's prover and ERE is planned subsequent work**, as are workspace CI jobs. Our priorities are to:

- Reduce proving latency on the heaviest blocks and support higher block gas limits.
- Integrate the guest into ethrex's proving infrastructure and ERE.
- Add proving backends, including SP1 and OpenVM.
- Advance formal verification of components, semantics-preserving optimizations and correspondence with the Ethereum execution specifications.
- Follow protocol changes and the work on [EIP-8025: Optional Execution Proofs](https://eips.ethereum.org/EIPS/eip-8025).

Formal verification remains a goal; this README does not claim that the guest is formally verified.

## Documentation and references

- [Design overview](docs/README.md) and [data flow](docs/data-flow.md)
- [ZisK cost model](docs/zisk-cost-model.md)
- [Prover hints and checks](docs/hints.md)
- [Memory model and errors](docs/memory-and-errors.md)
- [ZisK build and execution](bin/zisk/README.md)
- [Conformance testing](conformance/README.md) and [differential fuzzing](fuzz-diff/README.md)
- [Benchmark provenance and figure sources](assets/benchmarks/README.md)
- [Ethereum execution specifications](https://github.com/ethereum/execution-specs), release `tests-zkevm@v21.0.7`: `src/ethereum/forks/amsterdam/stateless_guest.py`, `stateless.py`, and `src/ethereum/forks/bpo2/`
- [ZisK](https://github.com/0xPolygonHermez/zisk) and [ZisK documentation](https://0xpolygonhermez.github.io/zisk/)

Built by [LambdaClass](https://github.com/lambdaclass) as part of [ethrex](https://github.com/lambdaclass/ethrex).
