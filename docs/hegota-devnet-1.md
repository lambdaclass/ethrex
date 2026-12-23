# Hegota Devnet-1

`hegota-devnet-1` updates the execution layer of [Hegota Devnet-0](./hegota-devnet-0.md) to 160-bit post-quantum cryptography and the EIP revisions below. Keys, signatures and genesis are incompatible with devnet-0. Behavior not described here remains unchanged from devnet-0.

## Changes from Devnet-0

The EIP baseline is `ethereum/EIPs@master` at [`19ca3abf6c`](https://github.com/ethereum/EIPs/commit/19ca3abf6c), including [EIPs#13001](https://github.com/ethereum/EIPs/pull/13001), which reverts [EIPs#12946](https://github.com/ethereum/EIPs/pull/12946)'s `SELFDESTRUCT` ban in frame transactions in favor of EIP-4758.

The EELS baseline is `ethereum/execution-specs@devnets/hegota/1` at [`370d8cba2b`](https://github.com/ethereum/execution-specs/commit/370d8cba2b), the commit used to fill `tests-hegota-devnet@v1.0.0`. EELS [#4209](https://github.com/ethereum/execution-specs/pull/4209) and [#4224](https://github.com/ethereum/execution-specs/pull/4224) are merged; [#4199](https://github.com/ethereum/execution-specs/pull/4199) and [#4200](https://github.com/ethereum/execution-specs/pull/4200) are closed.

| EIP | Specification changes followed | ethrex behavior |
|---|---|---|
| EIP-8141 | [EIPs#12932](https://github.com/ethereum/EIPs/pull/12932), [EIPs#12954](https://github.com/ethereum/EIPs/pull/12954), [EIPs#12958](https://github.com/ethereum/EIPs/pull/12958), [EIPs#12951](https://github.com/ethereum/EIPs/pull/12951), [EIPs#12776](https://github.com/ethereum/EIPs/pull/12776), [EIPs#12975](https://github.com/ethereum/EIPs/pull/12975), [EIPs#12919](https://github.com/ethereum/EIPs/pull/12919), [`c1f411a686`](https://github.com/ethereum/EIPs/commit/c1f411a686), [EIPs#12999](https://github.com/ethereum/EIPs/pull/12999), [EIPs#12863](https://github.com/ethereum/EIPs/pull/12863), [EIPs#12864](https://github.com/ethereum/EIPs/pull/12864), [EIPs#12827](https://github.com/ethereum/EIPs/pull/12827), [EIPs#12991](https://github.com/ethereum/EIPs/pull/12991), [EIPs#12839](https://github.com/ethereum/EIPs/pull/12839), [EIPs#12821](https://github.com/ethereum/EIPs/pull/12821); EELS [#4209](https://github.com/ethereum/execution-specs/pull/4209) | Variable-length claims, 40-byte SHAKE256 signature hashes, transaction hashes without proofs, separate P2P payload hashes, the 160-bit leanSPHINCS verifier and official mixed-signature fixture, the new `HASCLAIM`, `SELFDESTRUCT` (`SENDALL` via EIP-4758) permitted in frames, atomic rollback on exceptional halts, keyed default code with one-byte selectors and native vouching, revised gas and fee bounds, `APPROVE` static and nonce-overflow halts, and self-paying public mempool admission and peer handling. `FRAME_TX_INTRINSIC_COST` is 12,000; protocol verifier proofs have a 48-gas-per-byte floor. Where EELS#4209 lags EIPs#12958 and EIPs#12932, ethrex follows the EIPs. |
| EIP-4758 | [EIPs#12823](https://github.com/ethereum/EIPs/pull/12823), [EIPs#13001](https://github.com/ethereum/EIPs/pull/13001); EELS `eips/bogota/eip-4758` merged in `devnets/hegota/1` | From `Fork::Hegota`, `0xFF` (`SENDALL`) transfers the executing account's full balance to the beneficiary and halts without deleting any account, including contracts created earlier in the same transaction. This replaces the EIP-8141 `SELFDESTRUCT` frame ban. |
| EIP-7851 | [EIPs#12947](https://github.com/ethereum/EIPs/pull/12947), [EIPs#12983](https://github.com/ethereum/EIPs/pull/12983) | `SETSELFDELEGATE` during account creation; vouching is defined by EIP-8565. |
| EIP-8151 | [EIPs#12854](https://github.com/ethereum/EIPs/pull/12854), [EIPs#12967](https://github.com/ethereum/EIPs/pull/12967), [EIPs#12983](https://github.com/ethereum/EIPs/pull/12983); EELS [#4154](https://github.com/ethereum/execution-specs/pull/4154), [#4223](https://github.com/ethereum/execution-specs/pull/4223) | `ecrecover` base cost of 2,800 gas. Transient storage no longer vouches; EIP-8565 replaces it. Public validation prefixes cannot call `ecrecover`, so the per-recovered-signer mempool dependency limit is retired. |
| EIP-8565 | [EIPs#12965](https://github.com/ethereum/EIPs/pull/12965); merged EELS [#4224](https://github.com/ethereum/execution-specs/pull/4224) | New `VOUCH` instruction (`0xa5`, 100 gas), native default-code vouch operation (`VOUCH_SELECTOR = 0x02`, 65-byte payload, 100 gas), and vouch storage read by `ecrecover`. |
| EIP-8483 | [EIPs#12962](https://github.com/ethereum/EIPs/pull/12962), [EIPs#12978](https://github.com/ethereum/EIPs/pull/12978); EELS [#4183](https://github.com/ethereum/execution-specs/pull/4183), [#4214](https://github.com/ethereum/execution-specs/pull/4214) | Registration queues and the leanXMSS verifier at their CREATE2 addresses; `BAL_SYSTEM_ITEMS` added to the block access list cap. |
| EIP-8163 | EELS [#4211](https://github.com/ethereum/execution-specs/pull/4211), not in `devnets/hegota/1` | `0xae` remains unassigned and halts as `INVALID`. ethrex assigns it no instruction. |

leanSPHINCS verification uses leanVM [`bindings-v0.25.0`](https://github.com/leanEthereum/leanVM/releases/tag/bindings-v0.25.0), pinned to [`9e2be15fa108cebd2b374f20e7e5955af6cacdbf`](https://github.com/leanEthereum/leanVM/commit/9e2be15fa108cebd2b374f20e7e5955af6cacdbf) in every lockfile.

## EIP-8141: Frame Transactions

### Claims

A proof frame's data begins with a claim, `k || m || key || msg`, followed by the proof:

```text
data  = claim || proof
claim = k[1] || m[1] || key[k] || msg[m]      k, m in 32..=64
```

`claim_length(data)` returns `2 + k + m`. It fails if the two length bytes are missing, `k` or `m` is outside 32 to 64, the data is shorter than the claim, or the key is all zero. Decoding rejects a transaction if any proof frame fails this check.

A message of exactly 32 or 40 zero bytes represents the signature hash of that length (`resolve_claim`). Every other message is literal, including an all-zero message of another length.

### Signature hash, transaction hash and payload hash

```text
sig_hash_40  = SHAKE256(0x06 || rlp(elided_tx), 40)      FIPS 202, padding 0x1F
sig_hash     = sig_hash_40[..32]
tx_hash      = sig_hash
payload_hash = keccak256(0x06 || payload)
```

`Frame::elide` returns non-proof frames and proof frames already carrying `ELIDED_FLAG = 0x40` unchanged. For an unelided proof frame, it sets `flags |= 0x40` and replaces `data` with `claim || uint32be(len(proof))`, preserving the claim before message resolution. A proof length of `2^32` or more returns `ProofTooLong`. `ELIDED_FLAG` is reserved: static validation permits it in no transaction mode. It appears only in the elided hashing form.

`tx_hash` identifies a transaction in JSON-RPC, receipts and logs, removes included transactions from the mempool, and identifies duplicates after validation. There is no `witness_hash`; `witness_hash` and `SigHashFrame` are removed.

`payload` is the transaction's RLP encoding with proofs included. The payload hash comes from the transaction itself, never from a pooled blob wrapper or sidecar. P2P uses it for `NewPooledTransactionHashes`, `GetPooledTransactions`, `Transactions` and `PooledTransactions` on eth/68 and eth/72, broadcaster known sets, in-flight requests and alternate announcers. The mempool's `by_payload_hash` index maps each pooled payload variant to its transaction hash. The transaction trie still stores `0x06 || payload`, including proofs.

`FrameTransaction::compute_sig_hash_40`, `compute_sig_hash`, `compute_tx_hash` and `Transaction::try_hash` return an error for malformed claims or proofs too long to encode. Decoding rejects such transactions, so they can only be constructed in memory. For these transactions, `Transaction::hash` returns the hash of the encoding without caching it.

`FrameTransaction::replace_proof` preserves the claim and invalidates the cached hash and encoding. Replacing proof bytes with different bytes of the same length preserves both signature hashes and `tx_hash`, but changes `payload_hash`. Changing the proof length changes all of them.

Tests cover all 13 official vectors in `crates/common/types/testdata/eip8141_transaction_hash_vectors.json` and the re-signed mixed-signature fixture in `crates/common/types/testdata/eip8141_mixed_signatures.json`.

### Intrinsic cost and calldata floor

| Constant | Value |
|---|---:|
| `FRAME_TX_INTRINSIC_COST` | 12,000 |
| `FLOOR_GAS_PER_BYTE` | 64 |
| `PROOF_FLOOR_GAS_PER_BYTE` | 48 |

`FRAME_TX_INTRINSIC_COST` is EIP-2780's `TX_BASE_COST` of 12,000, matching `hegota-devnet-1` and `execution-specs@devnets/hegota/1`. [EIPs#12966](https://github.com/ethereum/EIPs/pull/12966)'s 9,000 intrinsic cost is deferred from `hegota-devnet-1`. The constant contributes to both `frame_tx_intrinsic_gas` and the calldata floor:

```text
calldata_floor_gas = FRAME_TX_INTRINSIC_COST + sum(frame_floor_gas(frame) for frame in tx.frames)
frame_floor_gas    = 64 * (len(rlp(frame)) - proof_bytes) + 48 * proof_bytes
proof_bytes        = len(frame.data) - claim_length(frame.data)   for a PROOF frame whose target is
                                                                  SECP256K1_VERIFIER or LEANSPHINCS_VERIFIER
                   = 0                                            otherwise
```

Only the proof bytes after the claim receive the discount. The claim, RLP headers and other frame fields remain at 64 gas per byte, as do all bytes in proof frames targeting a contract verifier or the sender, and in frames of any other mode. Static validation rejects malformed proof-frame claims; these frames have no proof bytes for this calculation.

Compared with the full rate, the floor is 1,040 gas lower for a secp256k1 proof frame and 108,352 gas lower for a leanSPHINCS proof frame (`Frame::floor_gas`, `FrameTransaction::calldata_floor_total`).

Static validation enforces both transaction gas caps:

```text
max_execution_gas = max(frame_tx_intrinsic_gas + total_frame_execution_gas, calldata_floor_gas)
max_execution_gas <= TX_MAX_GAS_LIMIT = 16,777,216

max_gas = max_execution_gas + total_frame_state_gas
max_gas <= TX_MAX_TOTAL_GAS_LIMIT = 4,294,967,295 = u32::MAX
```

The sums use `u128` without overflow. The total cap includes intrinsic gas and the calldata floor and replaces the `total_frame_gas < 2^64` bound.

The RLP decoder reads `max_fee` and `max_priority_fee_per_gas` as `u128` via `decode_frame_fee`. Complete canonical integers of `2^128` or more fail with `Error decoding field '<name>' of type u128: exceeds 128 bits`; missing, truncated, non-canonical or list items retain their distinct decoding errors. The fields are stored as `U256`, and in-memory static validation enforces the same `< 2^128` bound. RPC receipts retain `RpcReceiptTxInfo.effective_gas_price` as `U256`, and `eth_feeHistory` retains rewards as `U256`, preserving valid frame gas prices of `2^64` or more.

Receipts keep the block's `blob_base_fee` as `U256`. A frame transaction's receipt `effectiveGasPrice` is `base_fee + priority_fee_paid / gas_used`, with a zero priority-fee component when `gas_used == 0`. This excludes the blob gas burn, reported separately as `blobGasPrice * blobGasUsed`. Frame rewards use the block's actual blob base fee. `eth_feeHistory` weights reward percentiles by each transaction's gas used from its receipt, handles the 100th percentile and empty blocks, and skips a receiptless snap-pivot block when a requested range with rewards reaches it.

### Protocol verifiers

| Address | Claim header | Proof frame data | Native gas |
|---|---|---|---:|
| `0x…81a1` secp256k1 | `[32, 32]`, key = signer address left-padded | 131 bytes: claim, then `v || r || s` | 3,000 |
| `0x…81a3` leanSPHINCS | `[40, 40]`, key = the 40-byte public key | 6,854 bytes: claim, then the 6,772-byte signature | 23,500 |

Each verifier also charges the 100-gas warm entry. secp256k1 requires `v` of 0 or 1, `0 < r < n` and `0 < s <= n/2`. The leanSPHINCS public key serves as the key without hashing or padding. Any other length leaves the claim unproven.

### Instructions

- `HASCLAIM` (`0xb4`) pops `verifier, offset, length`. A `length` outside 66 to 130 costs 3 gas and pushes 0 without converting `offset` or touching memory. Otherwise, it costs `3 + 3 * ceil(length / 32)` plus memory expansion, reads `memory[offset..offset+length]`, and pushes 1 if that slice is a complete claim, resolved as above, proven by a proof frame at the 32-byte `verifier`.
- `APPROVE` (`0xaa`) halts exceptionally outside a frame transaction. In a static context, it halts with `ExceptionalHalt::OpcodeNotAllowedInStaticContext` whenever `frame.mode != VERIFY`; this check precedes operands and revert checks. For `APPROVE_PAYMENT` and `APPROVE_EXECUTION_AND_PAYMENT`, a sender nonce of `2^64 - 1` causes `ExceptionalHalt::NonceOverflow` after the revert checks and before the sender-existence state-gas charge. The nonce check applies to both the opcode and native default-code `VERIFY`.
- `TXPARAM` `0x08` is no longer a parameter and halts, as `0x10` does. `FRAMEPARAM` `0x08` still returns the frame's value.
- From Hegota, opcode `0xFF` (`SENDALL`, EIP-4758) runs in frame transactions as in ordinary transactions, with no frame-transaction revert ban. In a static context, including `STATICCALL` and pure-verifier `PROOF` frames, it halts with `ExceptionalHalt::OpcodeNotAllowedInStaticContext`.

Exceptional halts unroll atomic batches identically to reverts: they restore state, warm/cold access status, vouch storage, approval context, logs and block access list writes. Only the gas charged for the failing frame differs.

### Default code and keyed accounts

| Constant | Value |
|---|---|
| `DEFAULT_ACCOUNT` | `0x0000000000000000000000000000000000008141` |
| `SET_DELEGATE_SELECTOR` | `0x00` (1 byte) |
| `SET_KEY_SELECTOR` | `0x01` (1 byte) |
| `VOUCH_SELECTOR` | `0x02` (1 byte) |
| `KEY_SLOT` | `0x4cf110…c500` (`crates/common/types/transaction.rs`) |

Apart from active precompile targets, a non-proof frame executes the default code natively only if its target has empty code or exactly `0xef0101 || DEFAULT_ACCOUNT`. This keyed delegation does not charge, warm or record `DEFAULT_ACCOUNT`. A proof frame never executes the default code.

`0xef0100 || DEFAULT_ACCOUNT` is an ordinary EIP-7702 delegation to an empty address. Execution follows the delegation, charges its access, warms and records `DEFAULT_ACCOUNT`, and runs empty code. ECDSA remains active.

A frame targeting an active precompile executes that precompile at its own address, ignoring any delegation indicator stored there. For any other delegated target, the frame pays the delegate's warm or cold access cost before reading it. A frame that cannot pay halts, consumes its whole budget, and does not warm, load or record the delegate.

Delegation through either `0xef0100` or `0xef0101` to an active precompile executes empty code. From Hegota, the same rule applies to delegation to a protocol verifier. Both frame execution and nested calls preserve the ordinary delegation access charge, warming and block access list record (`delegate_runs_empty_code`).

A keyed account, `0xef0101 || DEFAULT_ACCOUNT`, stores `verifier[20] || k[1] || key[k]` starting at `KEY_SLOT`: two words for a key of up to 43 bytes, three otherwise. The default code reads these words with `SLOAD`s and authenticates the account using that verifier and key. It authenticates every other account by its secp256k1 address.

The native operations require a `SENDER` frame at `tx.sender`:

- **Set-key** (`SET_KEY_SELECTOR || verifier[20] || key[32..=64]`, 53 to 85 bytes): requires proofs of both the current and new keys, writes `0xef0101 || DEFAULT_ACCOUNT` if the sender is not yet keyed, then stores the key with one `SSTORE` per word. It neither reads nor clears the third word when storing a two-word key.
- **Set-delegate** (`SET_DELEGATE_SELECTOR || delegate[20]`, 21 bytes): rejects the zero address and `DEFAULT_ACCOUNT`, requires a proof of the sender's key, and preserves the key storage.
- **Vouch** (`VOUCH_SELECTOR || key[32] || value[32]`, 65 bytes): requires `proves_key(tx.sender)`, reading the key words from `KEY_SLOT` through `SLOAD` for a keyed sender. It charges `VOUCH_GAS = 100` and writes EIP-8565 `vouch_storage`; zero clears the entry. The write earns no refund, consumes no state gas and adds no block access list entry beyond the keyed-account reads. Its journal restores the entry on atomic batch rollback.

Set-delegate always writes `0xef0101 || delegate` and charges `SETSELFDELEGATE_WRITE_GAS`, plus state gas for sender creation if the sender is empty and for the 23 indicator bytes if the sender has no code. Set-key writes the indicator and pays these charges only when the sender is not yet keyed. Rotating an already-keyed sender's key skips the indicator write and its charges, including `SETSELFDELEGATE_WRITE_GAS`, and pays only the `SSTORE`s for the key words.

### Public mempool, P2P and peer handling

The public mempool admits only self-paying senders. Its validation prefix has this shape, with frame targets resolved before comparison:

```text
[PROOF* (protocol verifiers only), expiry_verify?, VERIFY(flags == 0x03, target == tx.sender)]
```

No `VERIFY` may follow the prefix. Across the entire prefix, `Σ limits.execution <= MAX_VERIFY_GAS = 100,000` and `Σ limits.state <= MAX_VERIFY_STATE_GAS = 500,000`; these sums exclude intrinsic and frame-data costs. Deploy frames, split approvals, paymasters and contract-verifier proofs remain valid in consensus blocks but are outside the public mempool.

The sender's `VERIFY` trace cannot:

- Read storage outside `tx.sender`.
- Execute `BALANCE`, `SELFBALANCE`, `EXTCODESIZE`, `EXTCODECOPY` or `EXTCODEHASH`.
- Execute `GASPRICE`, `BLOCKHASH`, `COINBASE`, `TIMESTAMP`, `NUMBER`, `PREVRANDAO`, `GASLIMIT`, `BASEFEE`, `BLOBBASEFEE` or `SLOTNUM`.
- Make any call except `STATICCALL` to a pure-context precompile. From Hegota, `ecrecover` is excluded.
- Execute `GAS` except immediately before such a `STATICCALL`.
- Read `FRAMEPARAM_EXECUTION_GAS_USED` (`0x0a`).

On both regular and blob admission paths, the fork gate runs first and returns `FrameTxPreFork` before Hegota. Static constraints and chain ID checks precede policy exits for `BlobTxNoBlobsBundle`, `TxSizeExceeded` and prefix structure. Protocol proofs admitted by the prefix rules are verified before sender state is read.

On the blob path, wrapper and sidecar structure checks and KZG verification precede duplicate dropping and prefix policy rejection, so an invalid sidecar cannot settle a request. Pooled frame transactions use a blob wrapper if and only if they carry blobs. `GetCells` and custody sampling serve EIP-4844 transactions (type 3) only. `MempoolError::is_local_failure` covers local KZG failures, including overload, allocation failure, a closed queue or a failed worker, and store read failures, including `current_fork()` before sidecar verification. On eth/68 and eth/72 blob deliveries, these failures keep the peer connected and retain the payload hash for retry on alternate announcers. A concurrent duplicate insertion cannot suppress an error for which `MempoolError::proves_frame_tx_invalid()` is true.

The sender account read uses the captured block hash. Insertion checks both the canonical fork-choice update (FCU) generation and head; if either changes, validation retries against the new head. Frame transaction insertion holds the store's head-publication lock, `Store::hold_latest_block_header`, from the canonical-head check through mempool insertion, with lock order `eviction_lock -> head_lock -> pool_lock`. Admission allows up to three validation attempts before returning `FrameTxHeadChanged`.

The pool permits at most one pending frame transaction per sender. Replacing a frame transaction with another requires a strict increase in both `max_fee` and `max_priority_fee_per_gas`, with each satisfying `new * 100 >= old * (100 + bump_percent)`. The default increment is 10%, with or without blobs; the threshold does not round down.

Eviction stays within the subpool that needs room. It ranks frame transactions first by a budget unable to cover the head's base fees, then by nearest expiry deadline, then by lowest effective priority fee at the head's execution and blob base fees. Transactions without a deadline sort after those with one. The pool refreshes the head's execution and blob base fees immediately before each insertion, so eviction ranks frame transactions against the current head even before revalidation runs.

At a new head, revalidation drops transactions with `deadline < head.timestamp`, checks `check_2d_gas_allowance` against the new head's gas limit, and rechecks sender nonce and balance. It re-simulates every remaining pending frame transaction, covering changes to sender storage, keyed-account `KEY_SLOT` words, sender and delegate code, and `EXPIRY_VERIFIER` code.

The pool records sender storage reads as dependencies and indexes them through `Mempool::frame_txs_reading`. Revalidation refreshes these dependencies; replacement and eviction remove them. A key rotation evicts transactions proving the old key. Dependency updates and evictions apply only to the payload variant that was checked.

Immediately before forming each outgoing batch, the broadcaster checks current pool membership by `payload_hash` and reads blob metadata from that exact variant. `Mempool::holds_variants` and `blob_announcement_info` treat transactions held only in the private pool as not held for public peer broadcast.

`Transactions::decode` rejects the entire message on any malformed element or trailing bytes. Unsolicited frame transactions enter admission in quanta of 64 transactions. Peers are disconnected for malformed encoding, invalid blob sidecars, or errors classified by `MempoolError::proves_frame_tx_invalid`: static consensus constraint violations, wrong chain ID or failed protocol proofs. Mempool policy rejections, `FrameTxPreFork` and state-dependent failures alone never cause disconnection.

## EIP-4758: SENDALL

From `Fork::Hegota`, opcode `0xFF` (`SENDALL`) transfers the executing account's entire balance to `beneficiary` and halts. It never marks an account for deletion, including one created earlier in the same transaction, whether the sweep runs in initcode, a deploy frame, a `SENDER` frame or a regular transaction. The account keeps its nonce, code and storage, preventing replay of a sponsored frame transaction that deploys and sweeps its own sender.

Gas and two-phase block access list (BAL) tracking match Amsterdam, including EIP-8038 cold/account-write costs and EIP-8037 new-account state gas. Frame transactions pay new-account state gas from the executing frame's state-gas pool, with no state-gas refill on `SENDALL`.

Sweeping to self (`to == beneficiary`) moves no ETH, burns nothing and emits no consensus transfer log. Sweeping to a protocol verifier address transfers ETH under the usual gas and BAL rules without invoking the verifier or establishing a claim.

Pre-Hegota forks retain their existing `SELFDESTRUCT` behavior unchanged: Amsterdam's EIP-8246, Cancun's EIP-6780 and the rules of earlier forks.

Opcode traces use `opcode_name_at` to format `0xFF` as `SENDALL` from `Fork::Hegota` and `SELFDESTRUCT` before it in both `structLogger`'s `op` and EIP-3155's `opName`.

## EIP-7851: Construction

`SETSELFDELEGATE` also succeeds while the executing account is being created by a creation transaction, `CREATE` or `CREATE2`, including from `DELEGATECALL` or `CALLCODE` frames executing as that account. In these contexts, it costs only the 100-gas access.

When creation returns, a pending indicator becomes the account's code, incurs the charge for 23 bytes of code and is exempt from EIP-3541. A creation that leaves a pending indicator and returns code halts exceptionally. Both `execute` and `execute_fresh` write pending delegations before applying EIP-6780 deletions.

## EIP-8151

`ecrecover` costs 2,800 gas from Hegota (3,000 before). A successful recovery also charges for the code check: 2,800 + 3,000 + 100 = 5,900 gas for a cold signer, 3,000 for a warm one. An unpaid check halts the call without recording the signer in the block access list. EIP-7702 authority recovery retains its 3,000-gas component (`PER_AUTH_BASE_COST_AMSTERDAM = 7,816`).

`ecrecover` returns a signer whose code fails the check only if that signer vouches for the call, as EIP-8565 defines below. A value in the signer's transient storage, under any key, does not vouch.

Public EIP-8141 validation prefixes cannot call `ecrecover`. The per-recovered-signer mempool dependency limit is retired.

## EIP-8565: VOUCH

`VOUCH` (`0xa5`, 100 gas, from Hegota) pops `key`, then `value`, and sets the executing account's vouch storage at `key` to `value`; zero clears it. It halts with fewer than two stack items, on out of gas or in a static call, including a `VERIFY` frame. It is unavailable in the pure context of a proof frame's verifier.

The executing account is the same account that `SSTORE` and `TSTORE` write to: the caller through `DELEGATECALL` or `CALLCODE`, the account being created in init code, and the delegating account through a delegation. `VOUCH` costs less than the 2,300-gas call stipend, warms nothing, earns no refund and records nothing in the block access list. No instruction reads vouch storage, and `TSTORE` and `TLOAD` do not touch it.

`ecrecover` returns a signer whose EIP-8151 code check fails if the signer's vouch storage holds a non-zero value under:

```text
key = keccak256(hash || v || r || s)      the 128 bytes recovery read, zero-padded, bytes after them ignored
```

The lookup costs no gas, warms nothing and records nothing.

Vouch storage resides on the transaction's `Substate`, alongside transient storage. It consists of a map of non-zero values and an undo journal whose length each substate checkpoint records. A call or creation that reverts or halts, a failed frame, or an atomic batch rollback restores vouch storage, including cleared vouches. The native default-code vouch operation uses the same storage and journal.

Unlike transient storage, vouch storage persists between frames of a frame transaction, allowing a vouch from one frame to serve `ecrecover` in a later frame. Its lifetime ends with the transaction: the block's substate pool clears it, and a system call starts with a new `Substate`. A vouch adds no mempool dependency.

## EIP-8483 and the Block Access List Cap

| Contract | Address | Runtime | keccak256 of the runtime |
|---|---|---|---|
| Validator registration queue | `0x8874C93c00294137fc7f76089058d1cdf40A8483` | 570 B | `0x24e3…b05b` |
| Builder registration queue | `0xB02e5E352e1aBbD14eBB6968110CAc90270b8483` | 504 B | `0xdbdd…8b26` |
| leanXMSS verifier | `0x0435CdB9d078c10dD7bf49838f916C1A260c8483` | 908 B | `0x3433…72ac` |

Each address is the EIP-7997 `CREATE2` deployment of its runtime. The two queues are system contracts called by the block and reported by `eth_config`; the verifier is an ordinary contract called by the queues. `fixtures/genesis/l1-hegota.json` allocates all three. Both registration queues start with empty initial storage in genesis, replacing devnet-0's non-zero slot-0 sentinel.

### Closing the registration queues

`pqRegistrationCutoffTime` in the genesis `config` is the timestamp from which the two queues are closed. It is unset by default, which never closes them. It is meant to be set to the start of a slot when the consensus layer schedules Izar, the fork that consumes the registrations, so that the set of registered validators is final before it.

From the first block at or after that timestamp, the system call that ends each block carries one byte of calldata (`PQ_REGISTRATION_CLOSE_CALLDATA`). The contracts already handle it, so neither their code nor their addresses change: they dequeue as usual, then set the inhibitor slot, which makes every registration, consolidation and fee getter call revert.

- The first block at or after the cutoff is the last one whose transactions can register, since it closes the queues as it ends.
- Requests queued by then are still dequeued, 1,024 per queue and block. A long queue reaches the consensus layer some blocks after the cutoff, so the cutoff needs room for that as well as for finality.
- Every execution client of the network needs the same value: it changes state roots from that block on. It therefore counts as a fork timestamp in the fork ID (EIP-2124).

From Hegota, both block access list validators accept up to `gas_limit / 2,000 + BAL_SYSTEM_ITEMS` items, with `BAL_SYSTEM_ITEMS = 12,000`. This allowance ensures that items from full registration dequeues, which pay no block gas, always fit. Before Hegota, the cap remains `gas_limit / 2,000`.

## Soundness Harness

`soundness/hegota` (`ethrex-soundness-hegota`) checks 88 registered invariants against the production LEVM, blockchain and P2P paths, with one test per invariant registered in `soundness/invariants.toml`. The two dispatcher profiles run 159 invariant tests: 88 under the tail-call dispatcher shipped with the node and 71 under the portable dispatcher. The 17 mempool/P2P invariants run only under the tail-call profile, which builds `ethrex-blockchain`, `ethrex-p2p` and `c-kzg`.

```sh
make -C soundness hegota            # both dispatcher profiles
make -C soundness hegota-planted    # the kill matrix
```

Expected output:

```text
hegota (tco): 88 invariant tests passed
hegota (portable): 71 invariant tests passed
Hegotá kill matrix: 84/84 KILLED
```

The kill matrix covers 84 planted bugs: `84/84 KILLED`, 0 survived and 0 errors.

`soundness/planted/check_hegota.sh` applies each of the 84 patches in `soundness/planted/hegota/` to a disposable worktree of `HEAD`, compiles the test named by the patch, and requires it to fail with the patch's `Expect:` text. It reads `soundness/invariants.toml` and the patches from that worktree. It refuses to run if an invariant ID is declared twice, the declared mutations and patch files differ, or a patch header does not match its invariant.

A kill requires a failed-test exit status, exactly the named test failing, and the `Expect:` text in a single panic message from that test's own thread within that test's stdout block. Multiple panics matching the test's name are an error. Output outside that message does not count. A patch that fails to apply, fails to compile or fails in any other way is an error, not a kill. The script checks that every registered test passes on the unmodified worktree before and after the mutations.

`check_hegota.sh --self-test` runs 18 registry and verdict checks on synthetic inputs.

## EF Tests

`tooling/ef_tests/.fixtures_url_hegota` pins [`tests-hegota-devnet@v1.0.0`](https://github.com/ethereum/execution-specs/releases/tag/tests-hegota-devnet%40v1.0.0), the first EELS test release for Devnet-1, filled at `devnets/hegota/1` commit [`370d8cba2b`](https://github.com/ethereum/execution-specs/commit/370d8cba2b). The blockchain and engine Makefiles extract the same six Bogota subtrees as for [Devnet-0](./hegota-devnet-0.md#ef-tests-and-verification). The state Makefile extracts `state_tests/for_bogota` and the frame transaction tests, `transaction_tests/for_bogota/bogota`.

| Suite | Command | Result |
|---|---|---|
| Blockchain | `make -C tooling/ef_tests/blockchain test-levm` | 3,660/3,660 files passed; 0 skipped |
| Blockchain, `for_bogota/bogota` in the `flat-partial`, `flat-commit` and `trie` store modes | `make -C tooling/ef_tests/blockchain test-store-modes` | 521/521 files passed in each mode; 0 skipped |
| Engine, `ETHREX_ENGINE_STRICT_EXCEPTIONS=1` | `make -C tooling/ef_tests/engine test-strict` | 3,663 files / 41,628 cases passed; 0 failed, 0 skipped |
| State | `make -C tooling/ef_tests/state test-levm` | 31,383/31,383 cases passed |
| Transaction | `make -C tooling/ef_tests/state test-transactions` | 116/116 cases passed: 34 valid, 82 invalid |

The transaction suite pins the inventory of 34 valid and 82 invalid cases in `tooling/ef_tests/state/tests/transaction.rs` and runs in `.github/workflows/pr-main_levm.yaml`.

The results count the Hegota subtrees only; the first four commands also run the base release. The engine runner also passes 9/9 cases from the release's `blockchain_tests_sync/for_bogota`, which the Makefile does not extract. It does not read the `blockchain_tests_engine_reorg` and `blockchain_tests_engine_x` formats.

## Known Limitations

- **Guest program:** `crates/guest-program-v2` does not include the Hegota fork. Its block access list bound remains `gas_limit / 2,000`; `BAL_SYSTEM_ITEMS` and EIP-4758 `SENDALL` apply when Hegota is added there.
- **leanSPHINCS in zkVM guests:** the guest programs build `ethrex-vm` without default features, so they do not link the leanSPHINCS verifier. They fail with an internal error on a block containing a leanSPHINCS proof frame instead of evaluating it.
- **SHAKE256 implementation:** the signature hash uses the FIPS 202 SHAKE256 implementation from `tiny-keccak`, an existing dependency, rather than the `sha3` crate.
- **Peer rate limiting:** per-peer rate limiting of repeated state-dependent failures, a `SHOULD` in EIP-8141 §Peer Handling, is not implemented.

## File Reference

| Area | File |
|---|---|
| Claims, hashes, constants, calldata floor, static constraints and validation-prefix structure | `crates/common/types/transaction.rs` |
| Official transaction-hash and mixed-signature fixtures | `crates/common/types/testdata/eip8141_transaction_hash_vectors.json`, `crates/common/types/testdata/eip8141_mixed_signatures.json` |
| SHAKE256 | `crates/common/crypto/shake.rs` |
| leanSPHINCS sizes and vectors | `crates/common/crypto/leansphincs.rs`, `crates/common/crypto/testdata/leansphincs_verify.txt` |
| Protocol verifiers | `crates/vm/levm/src/protocol_verifiers.rs` |
| `HASCLAIM`, `APPROVE`, `TXPARAM`, default code and native vouching | `crates/vm/levm/src/opcode_handlers/frame_tx.rs` |
| `VOUCH` | `crates/vm/levm/src/opcode_handlers/stack_memory_storage_flow.rs` |
| Frame execution, atomic rollback, construction, `ecrecover` code check and vouch storage | `crates/vm/levm/src/vm.rs`, `crates/vm/levm/src/execution_handlers.rs`, `crates/vm/levm/src/opcode_handlers/system.rs` |
| EIP-4758 `SENDALL` and pre-Hegota `SELFDESTRUCT` | `crates/vm/levm/src/opcode_handlers/system.rs` |
| Delegation and empty-code execution for precompile delegates | `crates/vm/levm/src/utils.rs`, `crates/vm/levm/src/opcode_handlers/system.rs` |
| Validation trace restrictions and storage dependencies | `crates/vm/levm/src/validation_observer.rs`, `crates/vm/levm/src/vm.rs` |
| Mempool admission, replacement, eviction, head coherence and revalidation | `crates/blockchain/mempool.rs`, `crates/blockchain/blockchain.rs`, `crates/blockchain/error.rs` |
| Head-publication lock | `crates/storage/store.rs` (`hold_latest_block_header`) |
| P2P transaction encoding, payload hashes and pooled responses | `crates/networking/p2p/rlpx/eth/transactions.rs`, `crates/networking/p2p/rlpx/eth/eth72/transactions.rs` |
| Peer handling and admission quanta | `crates/networking/p2p/rlpx/connection/server.rs`, `crates/networking/p2p/rlpx/tx_admission.rs` |
| Transaction broadcasting | `crates/networking/p2p/tx_broadcaster.rs` |
| Receipt gas prices and fee-history rewards | `crates/networking/rpc/types/receipt.rs`, `crates/networking/rpc/eth/block.rs` (`receipt_blob_base_fee`), `crates/networking/rpc/eth/fee_market.rs` |
| EIP-8483 contracts | `crates/vm/system_contracts.rs`, `fixtures/genesis/l1-hegota.json` |
| Block access list cap | `crates/common/validation.rs` (`max_bal_items`), `crates/common/constants.rs` |
| Invariants and kill matrix | `soundness/hegota/`, `soundness/invariants.toml`, `soundness/planted/check_hegota.sh`, `soundness/planted/hegota/` |