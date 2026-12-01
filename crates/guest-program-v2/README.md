# ethrex-guest-program-v2

A from-scratch Ethereum stateless-validator guest program for the ZisK zkVM, written in Rust.
Given a block and the witness of the state it touches, it re-executes the block inside the zkVM
and outputs whether the block is valid.

- **Standards:** the [eth-act zkEVM standards](https://github.com/eth-act/zkevm-standards) and the
  [guest program handbook](https://github.com/eth-act/zkevm-standards/blob/main/handbooks/guest-handbook.md).
- **zkVM:** ZisK `v1.4.0-alpha`. Crypto sits behind one trait with a ZisK arm and a host arm, and
  only `bin/zisk` links ZisK.
- **Forks:** Amsterdam (the execution specs' stateless guest) and BPO2, the fork mainnet runs.
- **Spec:** `ethereum/execution-specs` at `tests-zkevm@v21.0.7`.

It is a standalone Cargo workspace, excluded from ethrex's root workspace; no other ethrex crate
depends on it.

## Wire contract

The guest implements the stateless guest of the execution specs at `tests-zkevm@v21.0.7`
(`src/ethereum/forks/amsterdam/stateless_guest.py`). Its conformance fixtures are that release's
`statelessInputBytes` and `statelessOutputBytes`.

- **Input.** A 2-byte big-endian schema id, then the SSZ `StatelessInput`: a `NewPayloadRequest`,
  the execution witness (trie nodes, codes and ancestor headers), and a chain id.
  - `0x1501`: Amsterdam, the spec's own schema.
  - `0x1401`: BPO2, in eth-act's Electra/Fulu layout. The spec defines no such schema, so the
    guest validates it with the spec's BPO2 state transition (`src/ethereum/forks/bpo2/`). It has
    no timestamp check: the consumer checks that the committed timestamp is in BPO2's range.
- **Output.** 43 bytes: the `NewPayloadRequest` hash tree root (32 bytes), the validity byte (1
  when the block is valid), the chain id (u64, little-endian) and the schema id (u16,
  little-endian). An input that does not decode gives 43 zero bytes, the spec's sentinel. A valid
  0x1401 block on mainnet ends in `01`, `01 00 00 00 00 00 00 00`, `01 14`: valid, chain id 1,
  schema id 0x1401.

## Layout

| Path | What it is |
|---|---|
| `crates/primitives` | U256, fixed bytes, strict RLP, the bounded hash table |
| `crates/ssz` | SSZ decoding of the input, the request's hash tree root, the output |
| `crates/crypto` | the `Crypto` trait, its ZisK arm and its host arm |
| `crates/trie` | the Merkle Patricia witness: decoding, reads and the post-state root |
| `crates/evm` | the EVM: interpreter, state, calls, precompiles |
| `crates/stateless` | the entry point that turns an input into the 43 bytes |
| `bin/zisk` | the ZisK binary (its own workspace, the only crate that links `ziskos`) |
| `conformance` | host runner: the guest over fixture sets, judged against their expected outputs |
| `fuzz-diff` | differential fuzzer: the guest's EVM against LEVM, revm and geth, the spec deciding |
| `docs/` | design documents ([docs/README.md](docs/README.md)) |

How the crates depend on each other:

```mermaid
flowchart TD
    zisk["bin/zisk"] --> stateless
    zisk --> crypto
    zisk --> ziskos["ziskos (ZisK)"]
    stateless --> ssz
    stateless --> evm
    stateless --> trie
    evm --> trie
    evm --> crypto
    trie --> crypto
    ssz --> crypto
    crypto --> primitives
```

Every library crate also depends on `primitives`, and `stateless` on `crypto`; the diagram omits
those edges.

## Test

The library crates are `no_std` with `alloc`, and run on the host with the host crypto arm. They
need Rust 1.95 or newer, and this directory's `rust-toolchain.toml` pins 1.97.1, so run cargo
from here rather than from ethrex's root (which pins an older toolchain):

```bash
cargo test --release --workspace
```

The host arm and the tests use established implementations as oracles: `k256`, `p256`, `sha2`,
`ripemd`, `tiny-keccak`, arkworks' BN254, `blst` and `c-kzg`. The SSZ tests check the 0x1401
format against eth-act's schema crate. None of these is linked into the ZisK ELF.

Run one input through the entry point on the host (`HostCrypto` needs the `crypto` crate's
`host` feature):

```rust
let output: [u8; 43] = stateless::run(&input, &crypto::HostCrypto);
```

## Conformance and differential fuzzing

Two host-only tools check the guest beyond its unit tests. Neither is linked into the ZisK ELF.

- [conformance](conformance/README.md) runs the guest natively over the execution specs'
  fixtures and compares each output with the expected one. The fixtures are the
  `statelessInputBytes` and `statelessOutputBytes` of the `tests-zkevm@v21.0.7` release:

  ```bash
  cargo run --release -p conformance -- --inputs <dir-of-bin-and-out-files>
  ```

- [fuzz-diff](fuzz-diff/README.md) runs generated transactions on the guest's EVM and on ethrex's
  LEVM, revm and geth's `evm t8n`, with the execution specs' t8n deciding when the oracles
  disagree among themselves:

  ```bash
  cargo run --release -p fuzz-diff -- --target all --iterations 2000 --seed 1 \
    --geth-evm <path-to-evm> --spec-python <python-with-execution-specs>
  ```

Each README covers where the inputs come from and how results are judged.

## Build and run on ZisK

[bin/zisk/README.md](bin/zisk/README.md#build) has the ZisK installation, the build command, the
input framing ziskemu expects, and a worked example. The ELF builds in `bin/zisk` with
`cargo-zisk build --release` on Linux x86-64, with ZisK `v1.4.0-alpha` and its toolchain
`zisk-4.1.0`. Use the recipe given there. Its `RUSTFLAGS` enable unaligned scalar memory access
and disable LLVM's tail merging, which the intended build needs. Its fixed build path and path
remapping make the ELF reproducible.

## Design

[docs/README.md](docs/README.md) is the entry point to the design documents: the data flow of a
run, ZisK's cost model and how it shaped the code, every hint and its check, and the memory model
with its error outcomes. Each crate's README covers its own design, invariants and tests.

The main decisions:

- **The spec is the contract.** Every check follows the spec's strictness, leniency and order.
- **Every failure is a value.** Decode failures give the sentinel, and later failures give
  validity false. The only halts are heap exhaustion outside the valid class and a failed hint
  check.
- **Never trust the prover.** The prover chooses every byte, the witness included, so every decode
  is strict and every hint is checked.
- **Never quadratic, never unbounded.** Hash tables bound their worst case whatever the keys, and
  memory is planned per block because the allocator never frees.
- **ZisK first.** The fork is chosen once and monomorphized, the input is never copied, and hot
  paths are shaped by ZisK's prices. Everything ZisK-specific sits behind the `Crypto` trait or a
  `cfg`, with a host arm tested against it.

## Dependencies

- The ZisK ELF links three external crates directly: `ziskos` and `zisk-definitions` (at ZisK's
  `v1.4.0-alpha` tag) and `zkvm-interface` (eth-act's zkvm-standards, pinned by commit). Everything
  else in the guest is written in this workspace.
- Host-only crates, behind the crypto crate's `host` feature and in dev-dependencies, serve as test
  oracles. They are declared for non-zkVM targets only, so no ZisK build can link them.
- `fuzz-diff` adds ethrex's LEVM (tag `v29.0.0`) and revm (`43.0.1`) as in-process oracles, and
  `conformance` adds eth-act's schema crate. Both are host-only binaries outside the ELF.

## References

- [ethereum/execution-specs](https://github.com/ethereum/execution-specs) at `tests-zkevm@v21.0.7`:
  `src/ethereum/forks/amsterdam/stateless_guest.py`, `stateless.py`, and
  `src/ethereum/forks/bpo2/` for BPO2.
- [eth-act zkEVM standards](https://github.com/eth-act/zkevm-standards).
- [ZisK](https://github.com/0xPolygonHermez/zisk) `v1.4.0-alpha` and its
  [documentation](https://0xpolygonhermez.github.io/zisk/).
