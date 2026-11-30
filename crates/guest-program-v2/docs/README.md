# Design documents

How the guest works, module by module. They are written for two readers:

- an engineer who knows Rust and Ethereum but not ZisK or this code;
- an auditor who wants every invariant and the test that pins it.

They describe the guest on ZisK `v1.4.0-alpha`, implementing the execution specs at
`tests-zkevm@v21.0.7`.

## What the guest is

The guest is a from-scratch Ethereum stateless validator that runs inside a zkVM, ZisK first.

It reads one input: a 2-byte big-endian schema id followed by an SSZ `StatelessInput`. That holds
a `NewPayloadRequest`, the execution witness (trie nodes, codes and ancestor headers) and a chain
id.

It re-executes the block over the witness and writes 43 bytes: the request's `hash_tree_root`, a
validity byte, the chain id and the schema id. That is the execution specs' stateless guest at
`tests-zkevm@v21.0.7`.

- Schema 0x1501 is Amsterdam, the spec's own schema.
- Schema 0x1401 is BPO2, the fork mainnet runs, in eth-act's Electra/Fulu layout.
- An input that does not decode gives 43 zero bytes, the spec's sentinel.

The top-level [README.md](../README.md) has the wire contract, and
[bin/zisk/README.md](../bin/zisk/README.md) has the build.

## Glossary

Terms the pages use without explaining them each time:

- **eth-act.** The GitHub organization behind the zkEVM standards, the guest program handbook and
  `ere-guests`, whose schema crate defines the 0x1401 input format.
- **BPO2, BPO5.** Blob-parameter-only forks, which change only the blob schedule.
  - BPO2 is the fork mainnet runs (schema 0x1401).
  - BPO5's header has the same 21 fields, a shape the witness header decoder accepts beside
    Amsterdam's 23.
- **Gloas, Electra/Fulu.** Consensus-layer fork names for the request shapes.
  - Gloas is Amsterdam's `NewPayloadRequest` (`ExecutionPayloadV4`, schema 0x1501).
  - Electra/Fulu is eth-act's shape for BPO2 (`ExecutionPayloadV3`, schema 0x1401).
- **Stage.** `stateless::Stage`, the check an input stopped at (decode, headers, execution, the
  post-state root, and so on).
- **Hint.** An answer the prover supplies through a ZisK fcall (a quotient, an inverse, a square
  root). The guest checks every hint before using it ([hints.md](hints.md)).
- **Cost.** ZisK's cost of a run as `ziskemu -X` reports it; [zisk-cost-model.md](zisk-cost-model.md)
  explains its parts.

## How to read these docs

Each page has the same two layers:

1. **For newcomers:** an overview of what it does, where it sits and its API in a few lines. Then
   how to use and test it, with commands and a worked example.
2. **For auditors:** the design (key types, data flow, algorithms, and why ZisK shaped them). Then
   the invariants and soundness: hints and their checks, malformed input, panics, memory bounds,
   and the tests that pin each one. Each page ends with references to the spec, the EIPs and the
   code.

Start with [data-flow.md](data-flow.md) for the whole run, then the crate you care about.

## Module map

| Crate | What it does | Page |
|---|---|---|
| `primitives` | `U256`, fixed bytes, strict RLP, the bounded hash table | [crates/primitives](../crates/primitives/README.md) |
| `ssz` | input decoding, the request's `hash_tree_root`, the output | [crates/ssz](../crates/ssz/README.md) |
| `crypto` | the `Crypto` trait, its ZisK arm and its host arm | [crates/crypto](../crates/crypto/README.md) |
| `trie` | the witness index, trie decoding and reads, the post-state root | [crates/trie](../crates/trie/README.md) |
| `evm` | the interpreter, the state overlay, the access list, precompiles | [crates/evm](../crates/evm/README.md) |
| `stateless` | the entry point: input to 43 bytes | [crates/stateless](../crates/stateless/README.md) |
| `bin/zisk` | the ZisK binary: IO, panic hook, allocator, ziskos glue | [bin/zisk](../bin/zisk/README.md) |
| `conformance` | host only: the guest over fixture sets, judged against expected outputs | [conformance](../conformance/README.md) |
| `fuzz-diff` | host only: the guest's EVM against LEVM, revm and geth, the spec deciding | [fuzz-diff](../fuzz-diff/README.md) |

How the crates depend on each other (solid) and where the input's data goes (dashed):

```mermaid
flowchart TD
    zisk["bin/zisk"] --> stateless
    zisk --> crypto
    zisk --> ziskos["ziskos (ZisK)"]
    stateless --> ssz
    stateless --> crypto
    stateless --> evm
    stateless --> trie
    evm --> trie
    evm --> crypto
    trie --> crypto
    ssz --> crypto
    crypto --> primitives
    ssz --> primitives
    trie --> primitives
    evm --> primitives
    stateless --> primitives
    crypto -. "C symbols at link time" .-> ziskos
    evm -. "C symbols at link time" .-> ziskos
    input(["input bytes"]) -.-> ssz
    ssz -. "views: payload, witness" .-> stateless
    stateless -. "witness nodes, codes" .-> trie
    stateless -. "transactions" .-> evm
    evm -. "block diff" .-> trie
    trie -. "post-state root" .-> stateless
    stateless -. "43 bytes" .-> output(["output"])
```

`bin/zisk` also depends on `evm` and `primitives` directly, for three reasons:

- The production allocator runs `primitives::heap`'s `bump` and `dirty`.
- The test modes call `evm`.
- `bin/zisk` turns on `evm`'s `add256-inplace` feature by default: ADD and SUB on ZisK 1.4.0's
  inline u256 zkvmcalls, whose bodies run the `add256` syscall.

Only `bin/zisk` links ziskos. The library crates are `no_std` with `alloc`. Under the ZisK `cfg`
they declare the C symbols they need, and `bin/zisk` provides them at link time, so the host build
never fetches ZisK's dependency tree.

## Cross-cutting pages

| Page | What it covers |
|---|---|
| [data-flow.md](data-flow.md) | the whole run, step by step, and where each check fails |
| [zisk-cost-model.md](zisk-cost-model.md) | ZisK's prices and how they shaped the code |
| [hints.md](hints.md) | every hint, its check, and what a hints producer must emit |
| [memory-and-errors.md](memory-and-errors.md) | heap and stack, memory bounds, panics, outcomes |

## Quick start

1. Run every host test of the workspace:

   ```bash
   cargo test --release --workspace
   ```

2. Run one input through the entry point on the host, with the check it stopped at:

   ```rust
   let (output, stage) = stateless::run_with_stage(&input, &crypto::HostCrypto);
   ```

3. Build the ZisK ELF and run it under the emulator, as
   [bin/zisk/README.md](../bin/zisk/README.md) describes.

### Example

The `valid-empty` vector in `crates/ssz/tests/data/ssz-vectors.tsv` is a 634-byte input generated
with the execution specs. Through `stateless::run_with_stage` on the host, it gives:

```text
output  9e34f6965c2ff53880623f940bed3c502614f25cc60c2347e8ac83f33e8e8948 00 0100000000000000 0115
stage   Headers
```

That is the spec's output at `tests-zkevm@v21.0.7`: the root, validity false (the witness has no
headers), chain id 1 and schema id `01 15`. `crates/stateless/tests/run.rs`
(`outputs_match_the_spec`) holds the guest to it. A valid mainnet block under schema 0x1401 ends
instead in `01 | 01 00 00 00 00 00 00 00 | 01 14`.

## The design in five decisions

- **The spec is the contract, its fixtures are the oracle.** Every check follows the spec's
  strictness, leniency and order. The tests hold the guest to outputs the spec computed.
- **Every failure is a value.** Decode failures give the sentinel, and later failures give
  validity false. The only halts are heap exhaustion outside the valid class and a failed hint
  check ([memory-and-errors.md](memory-and-errors.md)).
- **Never trust the prover.** The prover chooses every byte, the witness included, so every
  decode is strict and every hint is checked ([hints.md](hints.md)).
- **Never quadratic, never unbounded.** Hash tables bound their worst case whatever the keys, and
  memory is planned per block because ZisK's allocator never frees.
- **ZisK first.** The fork is chosen once and monomorphized, the input is never copied, and hot
  paths are shaped by ZisK's prices ([zisk-cost-model.md](zisk-cost-model.md)). Everything
  ZisK-specific sits behind the `Crypto` trait or a `cfg`, with a host arm tested against it.

## References

- The spec: `ethereum/execution-specs` at `tests-zkevm@v21.0.7` (commit 4721bbe), in particular
  `src/ethereum/forks/amsterdam/stateless_guest.py` and `stateless.py`. BPO2 is in
  `src/ethereum/forks/bpo2/`.
- The standards: eth-act's zkEVM standards and guest program handbook (linked from the top-level
  README).
- ZisK `v1.4.0-alpha`: ziskos, zisklib and the emulator's cost report.
