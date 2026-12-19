# Hegota Devnet-1

`hegota-devnet-1` updates the execution layer of [Hegota Devnet-0](./hegota-devnet-0.md) to 160-bit post-quantum cryptography and the EIP revisions below. Keys, signatures and genesis are incompatible with devnet-0. Behavior not described here remains unchanged from devnet-0.

## Changes from Devnet-0

| EIP | Specification changes followed | ethrex behavior |
|---|---|---|
| EIP-8141 | [EIPs#12932](https://github.com/ethereum/EIPs/pull/12932) (open), [EIPs#12954](https://github.com/ethereum/EIPs/pull/12954) (merged), [EIPs#12958](https://github.com/ethereum/EIPs/pull/12958) (merged), [EIPs#12946](https://github.com/ethereum/EIPs/pull/12946) (merged), [EIPs#12951](https://github.com/ethereum/EIPs/pull/12951), [EIPs#12776](https://github.com/ethereum/EIPs/pull/12776), [EIPs#12975](https://github.com/ethereum/EIPs/pull/12975) (open), [EIPs#12966](https://github.com/ethereum/EIPs/pull/12966) (merged), [EIPs#12919](https://github.com/ethereum/EIPs/pull/12919) (merged); EELS [#4209](https://github.com/ethereum/execution-specs/pull/4209), [#4199](https://github.com/ethereum/execution-specs/pull/4199), [#4200](https://github.com/ethereum/execution-specs/pull/4200) | Variable-length claims, the 40-byte SHAKE256 signature hash, the 160-bit leanSPHINCS verifier, the new `HASCLAIM`, `SELFDESTRUCT` reverting in frames, delegation to the default code with keyed accounts and the set-key operation, `FRAME_TX_INTRINSIC_COST` of 9,000 and the 48-gas-per-byte floor for protocol verifier proofs. Where EELS#4209 lags EIPs#12958 and EIPs#12932, ethrex follows the EIPs. |
| EIP-7851 | [EIPs#12947](https://github.com/ethereum/EIPs/pull/12947) (merged) | `SETSELFDELEGATE` during account creation. |
| EIP-8151 | [EIPs#12854](https://github.com/ethereum/EIPs/pull/12854) (merged), [EIPs#12967](https://github.com/ethereum/EIPs/pull/12967) (merged); EELS [#4154](https://github.com/ethereum/execution-specs/pull/4154) | `ecrecover` base cost of 2,800 gas; a shared pending-transaction limit per recovered address. Transient storage no longer vouches; EIP-8565 replaces it. |
| EIP-8565 | [EIPs#12965](https://github.com/ethereum/EIPs/pull/12965) (merged) | New `VOUCH` instruction (`0xa5`, 100 gas) and vouch storage read by `ecrecover`. |
| EIP-8483 | [EIPs#12962](https://github.com/ethereum/EIPs/pull/12962) (merged), [EIPs#12978](https://github.com/ethereum/EIPs/pull/12978) (merged); EELS [#4183](https://github.com/ethereum/execution-specs/pull/4183), [#4214](https://github.com/ethereum/execution-specs/pull/4214) | Registration queues and the leanXMSS verifier at their CREATE2 addresses; `BAL_SYSTEM_ITEMS` added to the block access list cap. |
| EIP-8163 | EELS [#4211](https://github.com/ethereum/execution-specs/pull/4211) | `EXTENSION` (`0xae`) is reserved and halts as `INVALID`. ethrex assigns it no instruction. |

leanSPHINCS verification uses leanVM [`bindings-v0.25.0`](https://github.com/leanEthereum/leanVM/releases/tag/bindings-v0.25.0), pinned to [`9e2be15f`](https://github.com/leanEthereum/leanVM/commit/9e2be15fa108cebd2b374f20e7e5955af6cacdbf) in every lockfile.

## EIP-8141: Frame Transactions

### Claims

A proof frame's data begins with a claim, `k || m || key || msg`, followed by the proof:

```text
data  = claim || proof
claim = k[1] || m[1] || key[k] || msg[m]      k, m in 32..=64
```

`claim_length(data)` returns `2 + k + m`. It fails if the two length bytes are missing, `k` or `m` is outside 32 to 64, the data is shorter than the claim, or the key is all zero. Decoding rejects a transaction if any proof frame fails this check.

A message of exactly 32 or 40 zero bytes represents the signature hash of that length (`resolve_claim`). Every other message is literal, including an all-zero message of another length.

### Signature hash and transaction hash

```text
sig_hash_40 = SHAKE256(0x06 || rlp(elided_tx), 40)      FIPS 202, padding 0x1F
sig_hash    = sig_hash_40[..32]
tx_hash     = keccak256(0x06 || rlp([sig_hash, witness_hash]))
```

`elided_tx` replaces each proof frame's proof with its length and preserves the claim. `witness_hash` is unchanged from devnet-0.

`FrameTransaction::compute_sig_hash_40`, `compute_sig_hash`, `compute_tx_hash` and `Transaction::try_hash` return an error for a malformed claim. Decoding rejects such transactions, so they can only be constructed in memory. For these transactions, `Transaction::hash` returns the hash of the encoding without caching it. `FrameTransaction::replace_proof` replaces a proof and invalidates the cached hash and encoding, both of which commit to the proof.

### Intrinsic cost and calldata floor

| Constant | Value |
|---|---:|
| `FRAME_TX_INTRINSIC_COST` | 9,000 |
| `FLOOR_GAS_PER_BYTE` | 64 |
| `PROOF_FLOOR_GAS_PER_BYTE` | 48 |

`FRAME_TX_INTRINSIC_COST` is EIP-2780's 12,000 minus the 3,000 for one ECDSA recovery, which a frame transaction pays in its signature-verification frames. It contributes to both `frame_tx_intrinsic_gas` and the calldata floor:

```text
calldata_floor_gas = FRAME_TX_INTRINSIC_COST + sum(frame_floor_gas(frame) for frame in tx.frames)
frame_floor_gas    = 64 * (len(rlp(frame)) - proof_bytes) + 48 * proof_bytes
proof_bytes        = len(frame.data) - claim_length(frame.data)   for a PROOF frame whose target is
                                                                  SECP256K1_VERIFIER or LEANSPHINCS_VERIFIER
                   = 0                                            otherwise
```

Only the proof bytes after the claim receive the discount. The claim, RLP headers and other frame fields remain at 64 gas per byte, as do all bytes in proof frames targeting a contract verifier or the sender, and in frames of any other mode. Static validation rejects malformed proof-frame claims; these frames have no proof bytes for this calculation.

Compared with the full rate, the floor is 1,040 gas lower for a secp256k1 proof frame and 108,352 gas lower for a leanSPHINCS proof frame (`Frame::floor_gas`, `FrameTransaction::calldata_floor_total`).

### Protocol verifiers

| Address | Claim header | Proof frame data | Native gas |
|---|---|---|---:|
| `0x…81a1` secp256k1 | `[32, 32]`, key = signer address left-padded | 131 bytes: claim, then `v || r || s` | 3,000 |
| `0x…81a3` leanSPHINCS | `[40, 40]`, key = the 40-byte public key | 6,854 bytes: claim, then the 6,772-byte signature | 23,500 |

Each verifier also charges the 100-gas warm entry. secp256k1 requires `v` of 0 or 1, `0 < r < n` and `0 < s <= n/2`. The leanSPHINCS public key serves as the key without hashing or padding. Any other length leaves the claim unproven.

### Instructions

- `HASCLAIM` (`0xb4`) pops `verifier, offset, length`. A `length` outside 66 to 130 costs 3 gas and pushes 0 without converting `offset` or touching memory. Otherwise, it costs `3 + 3 * ceil(length / 32)` plus memory expansion, reads `memory[offset..offset+length]`, and pushes 1 if that slice is a complete claim, resolved as above, proven by a proof frame at the 32-byte `verifier`.
- `TXPARAM` `0x08` is no longer a parameter and halts, as `0x10` does. `FRAMEPARAM` `0x08` still returns the frame's value.
- `SELFDESTRUCT` in a frame transaction, at any depth, reverts its call frame with empty output before reading the stack, checking the static context or charging gas.

### Default code and keyed accounts

| Constant | Value |
|---|---|
| `DEFAULT_ACCOUNT` | `0x0000000000000000000000000000000000008141` |
| `SET_KEY_SELECTOR` | `0x327ef592` |
| `SET_DELEGATE_SELECTOR` | `0xca5eb5e1` |
| `KEY_SLOT` | `0x4cf110…c500` (`crates/common/types/transaction.rs`) |

A frame executes the default code natively if its target has no code or delegates to `DEFAULT_ACCOUNT` through `0xef0100` or `0xef0101`. Execution does not follow this delegation: it never charges, warms or records `DEFAULT_ACCOUNT`. A proof frame never executes the default code.

A frame targeting an active precompile executes that precompile at its own address, ignoring any delegation indicator stored there. For any other delegated target, the frame pays the delegate's warm or cold access cost before reading it. A frame that cannot pay halts, consumes its whole budget, and does not warm, load or record the delegate.

A keyed account, `0xef0101 || DEFAULT_ACCOUNT`, stores `verifier[20] || k[1] || key[k]` starting at `KEY_SLOT`: two words for a key of up to 43 bytes, three otherwise. The default code reads these words with `SLOAD`s and authenticates the account using that verifier and key. It authenticates every other account by its secp256k1 address.

- **Set-key** (`SET_KEY_SELECTOR || verifier[20] || key[32..=64]`, a `SENDER` frame at the sender): requires proofs of both the current and new keys, writes `0xef0101 || DEFAULT_ACCOUNT` if the sender is not yet keyed, then stores the key with one `SSTORE` per word. It neither reads nor clears the third word when storing a two-word key.
- **Set-delegate** (`SET_DELEGATE_SELECTOR || delegate[20]`): rejects the zero address and `DEFAULT_ACCOUNT`, requires a proof of the sender's key, and preserves the key storage.

Set-delegate always writes the indicator and charges `SETSELFDELEGATE_WRITE_GAS`, plus state gas for sender creation if the sender is empty and for the 23 indicator bytes if the sender has no code. Set-key writes the indicator and pays these charges only when the sender is not yet keyed. Rotating an already-keyed sender's key skips the indicator write and its charges, including `SETSELFDELEGATE_WRITE_GAS`, and pays only the `SSTORE`s for the key words.

The public mempool permits a keyed payer's key reads in the validation prefix. It records those key slots, along with the sender slots read by the prefix, as the pending transaction's storage dependencies. The pool indexes pending transactions by these slots (`Mempool::frame_txs_reading`) and removes a transaction from the index when it is replaced or evicted. Every post-block revalidation re-simulates every pending frame transaction and refreshes its dependencies. A block that rotates the payer's key evicts transactions proving the old key.

A payer running the default code, either an account without code or a keyed account, is not a paymaster: the pool limits its sponsorship by balance alone. Only a payer with other code counts toward the one-pending-transaction limit for a non-canonical paymaster. Revalidation evicts a transaction if its payer changes kind.

## EIP-7851: Construction

`SETSELFDELEGATE` also succeeds while the executing account is being created by a creation transaction, `CREATE` or `CREATE2`, including from `DELEGATECALL` or `CALLCODE` frames executing as that account. In these contexts, it costs only the 100-gas access.

When creation returns, a pending indicator becomes the account's code, incurs the charge for 23 bytes of code and is exempt from EIP-3541. A creation that leaves a pending indicator and returns code halts exceptionally. Both `execute` and `execute_fresh` write pending delegations before applying EIP-6780 deletions.

The mempool permits `SETSELFDELEGATE` only in the deploy frame, by the sender, while the sender is under construction.

## EIP-8151

`ecrecover` costs 2,800 gas from Hegota (3,000 before). A successful recovery also charges for the code check: 2,800 + 3,000 + 100 = 5,900 gas for a cold signer, 3,000 for a warm one. An unpaid check halts the call without recording the signer in the block access list. EIP-7702 authority recovery retains its 3,000-gas component (`PER_AUTH_BASE_COST_AMSTERDAM = 7,816`).

`ecrecover` returns a signer whose code fails the check only if that signer vouches for the call, as EIP-8565 defines below. A value in the signer's transient storage, under any key, does not vouch.

Every pending frame transaction whose validation prefix recovers an address counts once against that address's limit, `FRAME_TX_MAX_PENDING_PER_SIGNER = 16`, regardless of the digest recovered. A replacement that would exceed the limit is rejected, leaving the existing pooled transaction intact. A post-block revalidation that would exceed the limit retains the transaction's earlier dependencies and evicts the transaction.

## EIP-8565: VOUCH

`VOUCH` (`0xa5`, 100 gas, from Hegota) pops `key`, then `value`, and sets the executing account's vouch storage at `key` to `value`; zero clears it. It halts with fewer than two stack items, on out of gas or in a static call, including a `VERIFY` frame. It is unavailable in the pure context of a proof frame's verifier.

The executing account is the same account that `SSTORE` and `TSTORE` write to: the caller through `DELEGATECALL` or `CALLCODE`, the account being created in init code, and the delegating account through a delegation. `VOUCH` costs less than the 2,300-gas call stipend, warms nothing, earns no refund and records nothing in the block access list. No instruction reads vouch storage, and `TSTORE` and `TLOAD` do not touch it.

`ecrecover` returns a signer whose EIP-8151 code check fails if the signer's vouch storage holds a non-zero value under:

```text
key = keccak256(hash || v || r || s)      the 128 bytes recovery read, zero-padded, bytes after them ignored
```

The lookup costs no gas, warms nothing and records nothing.

Vouch storage resides on the transaction's `Substate`, alongside transient storage. It consists of a map of non-zero values and an undo journal whose length each substate checkpoint records. A call or creation that reverts or halts, a failed frame, or an atomic batch rollback restores vouch storage, including cleared vouches.

Unlike transient storage, vouch storage persists between frames of a frame transaction, allowing a vouch from one frame to serve `ecrecover` in a later frame. Its lifetime ends with the transaction: the block's substate pool clears it, and a system call starts with a new `Substate`. A vouch adds no mempool dependency.

## EIP-8483 and the Block Access List Cap

| Contract | Address | Runtime | keccak256 of the runtime |
|---|---|---|---|
| Validator registration queue | `0x8874C93c00294137fc7f76089058d1cdf40A8483` | 570 B | `0x24e3…b05b` |
| Builder registration queue | `0xB02e5E352e1aBbD14eBB6968110CAc90270b8483` | 504 B | `0xdbdd…8b26` |
| leanXMSS verifier | `0x0435CdB9d078c10dD7bf49838f916C1A260c8483` | 908 B | `0x3433…72ac` |

Each address is the EIP-7997 `CREATE2` deployment of its runtime. The two queues are system contracts called by the block and reported by `eth_config`; the verifier is an ordinary contract called by the queues. `fixtures/genesis/l1-hegota.json` allocates all three. Both registration queues start with empty initial storage in genesis, replacing devnet-0's non-zero slot-0 sentinel.

From Hegota, both block access list validators accept up to `gas_limit / 2,000 + BAL_SYSTEM_ITEMS` items, with `BAL_SYSTEM_ITEMS = 12,000`. This allowance ensures that items from full registration dequeues, which pay no block gas, always fit. Before Hegota, the cap remains `gas_limit / 2,000`.

## Soundness Harness

`soundness/hegota` (`ethrex-soundness-hegota`) checks 52 invariants described here against the production LEVM, with one test per invariant registered in `soundness/invariants.toml`. The tests run under the tail-call dispatcher shipped with the node and the portable dispatcher, except for the mempool limit test. That test runs only under the tail-call profile, which builds `ethrex-blockchain`.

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

`soundness/planted/check_hegota.sh` applies each of the 49 patches in `soundness/planted/hegota/` to a disposable worktree of `HEAD`, compiles the test named by the patch, and requires it to fail with the patch's `Expect:` text. It reads `soundness/invariants.toml` and the patches from that worktree. It refuses to run if an invariant ID is declared twice, the declared mutations and patch files differ, or a patch header does not match its invariant.

A kill requires a failed-test exit status, exactly the named test failing, and the `Expect:` text in a single panic message from that test's own thread within that test's stdout block. Multiple panics matching the test's name are an error. Output outside that message does not count. A patch that fails to apply, fails to compile or fails in any other way is an error, not a kill. The script checks that every registered test passes on the unmodified worktree before and after the mutations.

`check_hegota.sh --self-test` runs 18 registry and verdict checks on synthetic inputs.

## Known Limitations

- **Guest program:** `crates/guest-program-v2` retains its own `gas_limit / 2,000` block access list bound and does not apply `BAL_SYSTEM_ITEMS`.
- **leanSPHINCS in zkVM guests:** the guest programs build `ethrex-vm` without default features, so they do not link the leanSPHINCS verifier. They fail with an internal error on a block containing a leanSPHINCS proof frame instead of evaluating it.
- **SHAKE256 implementation:** the signature hash uses the FIPS 202 SHAKE256 implementation from `tiny-keccak`, an existing dependency, rather than the `sha3` crate.
- **EIP-8151 eviction order:** at the per-address limit, the pool rejects the new transaction; it does not select by fee.
- **Provisional values:** `DEFAULT_ACCOUNT`, `KEY_SLOT` and the selectors follow open [EIPs#12975](https://github.com/ethereum/EIPs/pull/12975); the 40-byte unpadded leanSPHINCS verifier gas and sizes follow open [EIPs#12932](https://github.com/ethereum/EIPs/pull/12932). These values remain provisional pending merge and the devnet's test release. The EIP-8483 160-bit predeploys and `BAL_SYSTEM_ITEMS = 12,000` follow merged PRs.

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
