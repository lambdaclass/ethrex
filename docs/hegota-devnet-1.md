# Hegota Devnet-1

`hegota-devnet-1` moves the Hegota execution layer of [Hegota Devnet-0](./hegota-devnet-0.md) to 160-bit post-quantum cryptography and to the EIP revisions below. Keys, signatures and genesis are not compatible with devnet-0. Everything this page does not mention behaves as on devnet-0.

## Changes from Devnet-0

| EIP | Specification changes followed | ethrex behavior |
|---|---|---|
| EIP-8141 | [EIPs#12932](https://github.com/ethereum/EIPs/pull/12932), [EIPs#12954](https://github.com/ethereum/EIPs/pull/12954), [EIPs#12958](https://github.com/ethereum/EIPs/pull/12958), [EIPs#12946](https://github.com/ethereum/EIPs/pull/12946), [EIPs#12951](https://github.com/ethereum/EIPs/pull/12951), [EIPs#12776](https://github.com/ethereum/EIPs/pull/12776), [EIPs#12975](https://github.com/ethereum/EIPs/pull/12975), [EIPs#12966](https://github.com/ethereum/EIPs/pull/12966), [EIPs#12919](https://github.com/ethereum/EIPs/pull/12919); EELS [#4209](https://github.com/ethereum/execution-specs/pull/4209), [#4199](https://github.com/ethereum/execution-specs/pull/4199), [#4200](https://github.com/ethereum/execution-specs/pull/4200) | Variable-length claims, the 40-byte SHAKE256 signature hash, the 160-bit leanSPHINCS verifier, the new `HASCLAIM`, `SELFDESTRUCT` reverting in frames, delegation to the default code with keyed accounts and the set-key operation, `FRAME_TX_INTRINSIC_COST` of 9,000 and the 48-gas floor of protocol verifier proofs. Where EELS#4209 lags EIPs#12958 and EIPs#12932, ethrex follows the EIPs. |
| EIP-7851 | [EIPs#12947](https://github.com/ethereum/EIPs/pull/12947) | `SETSELFDELEGATE` while the account is being created. |
| EIP-8151 | [EIPs#12854](https://github.com/ethereum/EIPs/pull/12854), [EIPs#12967](https://github.com/ethereum/EIPs/pull/12967); EELS [#4154](https://github.com/ethereum/execution-specs/pull/4154) | `ecrecover` base cost 2,800 gas; one pending-transaction limit per recovered address. A transient storage value no longer vouches: EIP-8565 replaces it. |
| EIP-8565 | [EIPs#12965](https://github.com/ethereum/EIPs/pull/12965) | New: `VOUCH` (`0xa5`, 100 gas) and the vouch storage `ecrecover` reads. |
| EIP-8483 | [EIPs#12962](https://github.com/ethereum/EIPs/pull/12962), [EIPs#12978](https://github.com/ethereum/EIPs/pull/12978); EELS [#4183](https://github.com/ethereum/execution-specs/pull/4183), [#4214](https://github.com/ethereum/execution-specs/pull/4214) | Registration queues and the leanXMSS verifier at their CREATE2 addresses; `BAL_SYSTEM_ITEMS` added to the block access list cap. |
| EIP-8163 | EELS [#4211](https://github.com/ethereum/execution-specs/pull/4211) | `EXTENSION` (`0xae`) is reserved and halts as `INVALID`. ethrex assigns it no instruction. |

leanSPHINCS verification uses leanVM [`bindings-v0.25.0`](https://github.com/leanEthereum/leanVM/releases/tag/bindings-v0.25.0), pinned to [`9e2be15f`](https://github.com/leanEthereum/leanVM/commit/9e2be15fa108cebd2b374f20e7e5955af6cacdbf) in every lockfile.

## EIP-8141: Frame Transactions

### Claims

A proof frame's data opens with a claim, `k || m || key || msg`, followed by the proof:

```text
data  = claim || proof
claim = k[1] || m[1] || key[k] || msg[m]      k, m in 32..=64
```

`claim_length(data)` is `2 + k + m`. It fails when the two length bytes are missing, when `k` or `m` is outside 32 to 64, when the data is shorter than the claim, or when the key is all zero. A transaction whose proof frame fails it is rejected at decoding.

A message of exactly 32 or 40 zero bytes stands for the signature hash of that length (`resolve_claim`). Every other message, an all-zero message of another length included, is literal.

### Signature hash and transaction hash

```text
sig_hash_40 = SHAKE256(0x06 || rlp(elided_tx), 40)      FIPS 202, padding 0x1F
sig_hash    = sig_hash_40[..32]
tx_hash     = keccak256(0x06 || rlp([sig_hash, witness_hash]))
```

`elided_tx` replaces each proof frame's proof with its length, keeping its claim. `witness_hash` is unchanged from devnet-0. `FrameTransaction::compute_sig_hash_40`, `compute_sig_hash` and `compute_tx_hash` return an error instead of hashing a transaction with a malformed claim, and so does `Transaction::try_hash`. Decoding rejects such a transaction, so only one built in memory has it; `Transaction::hash` answers the hash of its encoding for it and never caches that hash. `FrameTransaction::replace_proof` replaces a proof and drops the cached hash and encoding, which commit to it.

### Intrinsic cost and calldata floor

| Constant | Value |
|---|---:|
| `FRAME_TX_INTRINSIC_COST` | 9,000 |
| `FLOOR_GAS_PER_BYTE` | 64 |
| `PROOF_FLOOR_GAS_PER_BYTE` | 48 |

`FRAME_TX_INTRINSIC_COST` is EIP-2780's 12,000 less the 3,000 of one ECDSA recovery, which a frame transaction pays in the frames that verify its signatures. It is part of both `frame_tx_intrinsic_gas` and the calldata floor:

```text
calldata_floor_gas = FRAME_TX_INTRINSIC_COST + sum(frame_floor_gas(frame) for frame in tx.frames)
frame_floor_gas    = 64 * (len(rlp(frame)) - proof_bytes) + 48 * proof_bytes
proof_bytes        = len(frame.data) - claim_length(frame.data)   for a PROOF frame whose target is
                                                                  SECP256K1_VERIFIER or LEANSPHINCS_VERIFIER
                   = 0                                            otherwise
```

Only the proof after the claim is discounted. The claim, the RLP headers and the other fields of the frame, every proof frame of a contract verifier or of the sender, and every frame of another mode stay at 64 gas per byte. A proof frame whose claim is malformed, which static validation rejects, has no proof bytes. A secp256k1 proof frame floors 1,040 gas below the full rate and a leanSPHINCS one 108,352 (`Frame::floor_gas`, `FrameTransaction::calldata_floor_total`).

### Protocol verifiers

| Address | Claim header | Proof frame data | Native gas |
|---|---|---|---:|
| `0x…81a1` secp256k1 | `[32, 32]`, key = signer address left-padded | 131 bytes: claim, then `v || r || s` | 3,000 |
| `0x…81a3` leanSPHINCS | `[40, 40]`, key = the 40-byte public key | 6,854 bytes: claim, then the 6,772-byte signature | 23,500 |

Each also pays the 100-gas warm entry. secp256k1 requires `v` of 0 or 1, `0 < r < n` and `0 < s <= n/2`. The leanSPHINCS public key is used as the key directly: it is neither hashed nor padded. Any other length leaves the claim unproven.

### Instructions

- `HASCLAIM` (`0xb4`) pops `verifier, offset, length`. A `length` outside 66 to 130 costs 3 gas and pushes 0 without converting `offset` or touching memory. Otherwise it costs `3 + 3 * ceil(length / 32)` plus memory expansion, reads `memory[offset..offset+length]`, and pushes 1 when that slice is a whole claim, resolved as above, that a proof frame at the 32-byte `verifier` proves.
- `TXPARAM` `0x08` is no longer a parameter and halts, as `0x10` does. `FRAMEPARAM` `0x08` still returns the frame's value.
- `SELFDESTRUCT` in a frame transaction, at any depth, reverts its call frame with empty output before it reads the stack, checks the static context or charges gas.

### Default code and keyed accounts

| Constant | Value |
|---|---|
| `DEFAULT_ACCOUNT` | `0x0000000000000000000000000000000000008141` |
| `SET_KEY_SELECTOR` | `0x327ef592` |
| `SET_DELEGATE_SELECTOR` | `0xca5eb5e1` |
| `KEY_SLOT` | `0x4cf110…c500` (`crates/common/types/transaction.rs`) |

A frame runs the default code natively when its target has no code or is delegated, by `0xef0100` or `0xef0101`, to `DEFAULT_ACCOUNT`. The delegation is not followed: `DEFAULT_ACCOUNT` is never charged, warmed or recorded. A proof frame never runs the default code. A frame at an active precompile runs the precompile at its own address and follows no delegation indicator stored there. Any other delegated target's delegate is charged its warm or cold access before it is read: a frame that cannot pay halts with its whole budget without warming, loading or recording the delegate.

A keyed account, `0xef0101 || DEFAULT_ACCOUNT`, stores `verifier[20] || k[1] || key[k]` from `KEY_SLOT`: two words for a key of up to 43 bytes, three otherwise. The default code reads it with `SLOAD`s and authenticates the account with that verifier and key; every other account is authenticated by its secp256k1 address.

- **Set-key** (`SET_KEY_SELECTOR || verifier[20] || key[32..=64]`, a `SENDER` frame at the sender): requires proofs of both the current and the new key, writes `0xef0101 || DEFAULT_ACCOUNT` when the sender is not keyed yet, then stores the key one `SSTORE` per word. A third word a two-word key does not use is neither read nor cleared.
- **Set-delegate** (`SET_DELEGATE_SELECTOR || delegate[20]`): rejects the zero address and `DEFAULT_ACCOUNT`, requires a proof of the sender's key, and leaves the key storage as it is.

Both charge the sender's creation if it does not exist, `SETSELFDELEGATE_WRITE_GAS`, and the 23 indicator bytes as state gas only when the sender has no code.

The public mempool admits a keyed payer's key reads in the validation prefix and records the key slots, with the sender slots the prefix read, as the pending transaction's storage dependencies. The pool indexes the pending transactions by those slots (`Mempool::frame_txs_reading`), drops a transaction from the index when it is replaced or evicted, and refreshes its dependencies on every post-block revalidation, which re-simulates every pending frame transaction; a block that rotates the payer's key evicts the transactions that prove the old one.

A payer that runs the default code, one without code or a keyed account, is not a paymaster: the pool bounds what it sponsors by its balance alone. Only a payer with other code counts toward the one-pending-transaction limit of a non-canonical paymaster. A revalidation that finds a payer of another kind evicts the transaction.

## EIP-7851: Construction

`SETSELFDELEGATE` also succeeds while the executing account is being created by a creation transaction, `CREATE` or `CREATE2`, and from `DELEGATECALL` or `CALLCODE` frames executing as it; it then costs only the 100-gas access. When the creation returns, a pending indicator is deposited as the account's code, charged as 23 bytes of code and exempt from EIP-3541; a creation that left one pending and returned code halts exceptionally. Pending delegations are written before the EIP-6780 deletions, by `execute` and `execute_fresh` alike. The mempool admits `SETSELFDELEGATE` only in the deploy frame, by the sender, while the sender is under construction.

## EIP-8151

`ecrecover` costs 2,800 gas from Hegota (3,000 before). A successful recovery adds the code check: 2,800 + 3,000 + 100 = 5,900 gas for a cold signer, 3,000 for a warm one. An unpaid check halts the call without recording the signer in the block access list. EIP-7702 authority recovery keeps its 3,000-gas component (`PER_AUTH_BASE_COST_AMSTERDAM = 7,816`).

A signer whose code the check rejects is returned only when it vouches for the call, as EIP-8565 defines below. A value in its transient storage, under any key, does not vouch.

Every pending frame transaction whose validation prefix recovers an address counts once against that address's limit, `FRAME_TX_MAX_PENDING_PER_SIGNER = 16`, whatever digest it recovered. A replacement or revalidation that would exceed the limit keeps the earlier dependencies and evicts the transaction.

## EIP-8565: VOUCH

`VOUCH` (`0xa5`, 100 gas, Hegota on) pops `key`, then `value`, and sets the vouch storage of the executing account at `key` to `value`; zero clears it. It halts on fewer than two stack items, out of gas and in a static call, so it halts in a `VERIFY` frame, and it is not in the pure context of a proof frame's verifier. The executing account is the one `SSTORE` and `TSTORE` write: through `DELEGATECALL` or `CALLCODE` the caller, in init code the account being created, through a delegation the delegating account. It costs less than the 2,300-gas call stipend, warms nothing, earns no refund and records nothing in the block access list. No instruction reads the vouch storage, and `TSTORE` and `TLOAD` do not touch it.

`ecrecover` returns a signer its EIP-8151 code check rejects while the signer's vouch storage holds a non-zero value under

```text
key = keccak256(hash || v || r || s)      the 128 bytes recovery read, zero-padded, bytes after them ignored
```

The lookup costs no gas, warms nothing and records nothing.

The vouch storage lives on the transaction's `Substate`, beside transient storage: a map of the non-zero values and an undo journal whose length each substate checkpoint keeps. A call or creation that reverts or halts, a frame that fails and an atomic batch that is unrolled restore it, a cleared vouch included. Unlike transient storage it is not discarded between the frames of a frame transaction, so a vouch made in one frame serves `ecrecover` in a later one. It is discarded with the transaction: the block's substate pool clears it, and a system call starts with a new `Substate`. A vouch adds no mempool dependency.

## EIP-8483 and the Block Access List Cap

| Contract | Address | Runtime | keccak256 of the runtime |
|---|---|---:|---|
| Validator registration queue | `0x8874C93c00294137fc7f76089058d1cdf40A8483` | 570 B | `0x24e3…b05b` |
| Builder registration queue | `0xB02e5E352e1aBbD14eBB6968110CAc90270b8483` | 504 B | `0xdbdd…8b26` |
| leanXMSS verifier | `0x0435CdB9d078c10dD7bf49838f916C1A260c8483` | 908 B | `0x3433…72ac` |

Each address is the EIP-7997 `CREATE2` deployment of its runtime. The two queues are the system contracts the block calls and `eth_config` reports; the verifier is an ordinary contract the queues call. `fixtures/genesis/l1-hegota.json` allocates all three.

From Hegota both block access list validators accept `gas_limit / 2,000 + BAL_SYSTEM_ITEMS` items, `BAL_SYSTEM_ITEMS = 12,000`, so the items of full registration dequeues, which pay no block gas, always fit. Before Hegota the cap stays `gas_limit / 2,000`.

## Soundness Harness

`soundness/hegota` (`ethrex-soundness-hegota`) checks 52 invariants of this page on the production LEVM, each one test registered in `soundness/invariants.toml`. Every test runs under the tail-call dispatcher the node ships and under the portable dispatcher; the mempool limit test runs only with the tail-call profile, which builds `ethrex-blockchain`.

```sh
make -C soundness hegota            # both dispatcher profiles
make -C soundness hegota-planted    # the kill matrix
```

Expected output:

```text
hegota (tco): 52 invariant tests passed
hegota (portable): 51 invariant tests passed
...
Hegotá kill matrix: 49/49 KILLED
```

`soundness/planted/check_hegota.sh` applies each of the 49 patches in `soundness/planted/hegota/` to a disposable worktree of `HEAD`, compiles the invariant test the patch names, and requires it to fail with the patch's `Expect:` text. It reads `soundness/invariants.toml` and the patches from that worktree, and refuses to run unless no invariant ID is declared twice and the mutations the invariants declare and the patch files are the same set, with every patch header matching its invariant. A kill needs the exit status of a failed test run, exactly that test failing, and the `Expect:` text in the message of a panic of the test's own thread; what the test prints outside that message does not count. A patch that does not apply, does not compile or fails any other way is an error, not a kill. It first and last checks that every registered test passes on the unmodified worktree. `check_hegota.sh --self-test` runs the registry and verdict checks on synthetic inputs.

## Known Limitations

- **Guest program:** `crates/guest-program-v2` keeps its own `gas_limit / 2,000` block access list bound and does not apply `BAL_SYSTEM_ITEMS`.
- **leanSPHINCS in zkVM guests:** the guest programs build `ethrex-vm` without default features, so they do not link the leanSPHINCS verifier and fail with an internal error on a block with a leanSPHINCS proof frame instead of judging it.
- **SHAKE256 implementation:** the signature hash uses the FIPS 202 SHAKE256 of `tiny-keccak`, already a dependency, rather than the `sha3` crate.
- **EIP-8151 eviction order:** at the per-address limit the pool rejects the new transaction; it does not prefer one by fee.
- **Provisional values:** the verifier addresses, `DEFAULT_ACCOUNT`, `KEY_SLOT`, the selectors, the protocol verifier gas and `BAL_SYSTEM_ITEMS` follow open EIP pull requests and may change before the devnet's test release.

## File Reference

| Area | File |
|---|---|
| Claims, hashes, constants, calldata floor | `crates/common/types/transaction.rs` |
| SHAKE256 | `crates/common/crypto/shake.rs` |
| leanSPHINCS sizes and vectors | `crates/common/crypto/leansphincs.rs`, `crates/common/crypto/testdata/leansphincs_verify.txt` |
| Protocol verifiers | `crates/vm/levm/src/protocol_verifiers.rs` |
| `HASCLAIM`, `TXPARAM`, default code | `crates/vm/levm/src/opcode_handlers/frame_tx.rs` |
| `VOUCH` | `crates/vm/levm/src/opcode_handlers/stack_memory_storage_flow.rs` |
| Frame execution, construction, `ecrecover` code check, vouch storage | `crates/vm/levm/src/vm.rs`, `crates/vm/levm/src/execution_handlers.rs`, `crates/vm/levm/src/opcode_handlers/system.rs` |
| Mempool dependencies | `crates/vm/levm/src/validation_observer.rs`, `crates/blockchain/mempool.rs`, `crates/blockchain/blockchain.rs` |
| EIP-8483 contracts | `crates/vm/system_contracts.rs`, `fixtures/genesis/l1-hegota.json` |
| Block access list cap | `crates/common/validation.rs` (`max_bal_items`), `crates/common/constants.rs` |
| Invariants and kill matrix | `soundness/hegota/`, `soundness/invariants.toml`, `soundness/planted/check_hegota.sh`, `soundness/planted/hegota/` |
