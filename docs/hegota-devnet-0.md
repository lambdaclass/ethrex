# Hegota Devnet-0

`hegota-devnet-0` with EIP-8148 implements frame transactions, code-controlled delegation, account-code-restricted signature recovery, post-quantum registration requests, and custom validator sweep threshold requests in the ethrex execution layer.

Hegota follows Amsterdam. The implementation uses `Fork::Hegota`; Ethereum execution-specification fixtures identify the corresponding fork as Bogota.

## Fork Activation and Genesis

`ChainConfig::hegota_time` configures timestamp activation. `ChainConfig::is_hegota_activated` becomes true when the block timestamp reaches that value, and fork selection resolves to `Fork::Hegota` unless a later fork is active.

Genesis JSON uses `hegotaTime`. Parsing also accepts `hezeTime`, `heze_time`, `bogotaTime`, and `bogota_time` as aliases.

`fixtures/genesis/l1-hegota.json` supplies:

| Setting | Value |
|---|---|
| `chainId` | `9` |
| `amsterdamTime` | `0` |
| `hegotaTime` | `0` |
| Hegota blob target | `6` |
| Hegota block blob maximum | `9` |
| Hegota blob base-fee update fraction | `5,007,716` |
| Registration predeploy allocations | Validator runtime: `1,297` bytes; builder runtime: `1,275` bytes; nonce `1`; zero balance |
| Registration predeploy storage | Slot `0`: `2^256 - 2` (`PRE_FORK`) for both contracts |
| Set sweep threshold predeploy allocation | Runtime: `544` bytes; nonce `1`; zero balance |
| Set sweep threshold predeploy storage | Slot `0`: `2^256 - 1` (`0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff`, `EXCESS_INHIBITOR`) |

`fixtures/genesis/l1_native.json` allocates the same set sweep threshold runtime with nonce `1`, zero balance, and empty storage `{}`.

The EF blockchain runner supports `Bogota` through `BOGOTA_CONFIG` and `AmsterdamToBogotaAtTime15k` through `AMSTERDAM_TO_BOGOTA_AT_15K_CONFIG`. The transition configuration activates Hegota at timestamp `15,000`. The engine fixture parser also maps `Bogota`, `Hegota`, and `Heze` to `Fork::Hegota`.

## Included Execution-Layer EIPs

| EIP | Pinned specification target | Implemented behavior |
|---|---|---|
| [EIP-8141](https://github.com/ethereum/EIPs/blob/4ac9c0fd0002975c199cfdecc49f9c025d036bd6/EIPS/eip-8141.md) | EIPs [`4ac9c0fd`](https://github.com/ethereum/EIPs/blob/4ac9c0fd0002975c199cfdecc49f9c025d036bd6/EIPS/eip-8141.md), including the set-delegate operation from [EIPs#12853](https://github.com/ethereum/EIPs/pull/12853) and frame-byte floor pricing; EELS [`forks/bogota` at `05a99ac9a7`](https://github.com/ethereum/execution-specs/tree/05a99ac9a7/src/ethereum/forks/bogota) plus [EELS#4161](https://github.com/ethereum/execution-specs/pull/4161) at `ae853cb856` and [EELS#4167](https://github.com/ethereum/execution-specs/pull/4167) at `bc50ba3c0b` | Proof frames, account approval, default-code set-delegate operation, two-dimensional gas with encoded-frame-byte floor pricing, blob transport, frame receipts, and mempool validation; leanSPHINCS uses `bindings-v0.23.0-beta.3`. |
| [EIP-7851](https://github.com/ethereum/EIPs/blob/3e077bf4a72708a04cf0afeb98eabf66eeabe190/EIPS/eip-7851.md) | Merged EIPs [`3e077bf4`](https://github.com/ethereum/EIPs/blob/3e077bf4a72708a04cf0afeb98eabf66eeabe190/EIPS/eip-7851.md) ([EIPs#12853](https://github.com/ethereum/EIPs/pull/12853)); [EELS#4161](https://github.com/ethereum/execution-specs/pull/4161) at `1d7f5f6224` | Deferred self-delegation updates and retirement of protocol-level ECDSA authority. |
| [EIP-8151](https://github.com/ethereum/EIPs/blob/78597b809ff30dec636687e60885710b3d227972/EIPS/eip-8151.md) | Merged EIPs [`78597b80`](https://github.com/ethereum/EIPs/commit/78597b809ff30dec636687e60885710b3d227972) ([EIPs#12862](https://github.com/ethereum/EIPs/pull/12862)); [EELS#4152](https://github.com/ethereum/execution-specs/pull/4152) at `e7f7cd31bc` | Account-code checks, access charging, transient signature vouching, and mempool signer dependencies. |
| [EIP-8483](https://github.com/ethereum/EIPs/blob/03b1c726/EIPS/eip-8483.md) | Merged [EIPs#12896](https://github.com/ethereum/EIPs/pull/12896) (`03b1c726`); merged [consensus-specs#5980](https://github.com/ethereum/consensus-specs/pull/5980); merged [EELS#4084](https://github.com/ethereum/execution-specs/pull/4084) (`7feee2ce7c`), aligned with [sys-asm#60 at `fa4dbd67`](https://github.com/ethereum/sys-asm/tree/fa4dbd67) and merged [ethereum-genesis-generator#353](https://github.com/ethpandaops/ethereum-genesis-generator/pull/353); predeploy addresses and bytecodes unchanged | Validator and builder registration system calls, request types `0x05` and `0x06`, and leanVM `bindings-v0.23.0-beta.3`-compatible predeploys; validator `pq_data` is 72 bytes, and builder `pq_data` remains 36 bytes. |
| [EIP-8148](https://github.com/ethereum/EIPs/blob/master/EIPS/eip-8148.md) | EIP-8148 spec (custom sweep threshold for validators); predeploy address, 544-byte runtime, and genesis storage from [ethereum-genesis-generator#337](https://github.com/ethpandaops/ethereum-genesis-generator/pull/337), with devnet enablement in [#357](https://github.com/ethpandaops/ethereum-genesis-generator/pull/357); request type `0x07` coordinated with [nflaig/consensus-specs#41](https://github.com/nflaig/consensus-specs/pull/41) and [consensus-specs specs/_features/eip8148](https://github.com/ethereum/consensus-specs/tree/master/specs/_features/eip8148) | Set sweep threshold system call, request type `0x07`, predeploy at `0x00003560fC19181eD4576a690F3e63271f008148`, and `eth_config` discovery. |

## EIP-8141: Frame Transactions

Type `0x06` transactions carry an explicit sender and an ordered frame list. Leading `PROOF` frames establish claims; account code queries those claims with `HASCLAIM` and approves execution or payment with `APPROVE`.

The four modes are `DEFAULT`, `VERIFY`, `SENDER`, and `PROOF`. Each frame declares execution and state gas limits. A transaction-wide `max_fee` covers both dimensions and any blob gas.

The canonical RLP payload nests the fee pair and each frame’s gas-limit pair. Signature hashing replaces proof bytes with their claim and length. Transaction hashing also commits to a witness hash over the proofs.

Protocol verifiers occupy `0x81a1`, `0x81a2`, and `0x81a3`. Direct message calls halt. Delegation stored at a verifier address is not followed. An account delegating to a verifier executes empty code with empty output while retaining delegation access gas and BAL read recording.

The leanSPHINCS verifier at `0x81a3` uses leanVM [`bindings-v0.23.0-beta.3`](https://github.com/leanEthereum/leanVM/releases/tag/bindings-v0.23.0-beta.3), pinned to [`c61a17c4`](https://github.com/leanEthereum/leanVM/commit/c61a17c4349fc810cb3715cf6d7ae71a871da365). Its 32-byte claim key is `keccak256(pk)`, and its proof is `pk[36] || sig[5646]`: 5,682 bytes, or 5,746 bytes including the key and message. It verifies the 36-byte signed message `msg || 0x00000000`. Native verification costs 21,200 gas; the 100-gas warm entry charge makes the minimum proof-frame budget 21,300 gas.

Blob-carrying frame transactions have RPC, mempool, P2P, and payload support. Receipts expose the payer and per-frame execution gas, state gas, status, and logs. Atomic-batch rollback removes batch effects while preserving execution gas already consumed.

See [EIP-8141: Frame Transactions](./eip-8141.md) for encoding, opcode tables, gas formulas, receipts, and mempool policy.

## EIP-7851: Code-Controlled EOA Delegation

`SETSELFDELEGATE`, opcode `0xA7`, pops one stack word, interprets its low 160 bits as `delegate_address`, and operates on the current execution-context account.

Execution halts exceptionally when:

- The call is static (`OpcodeNotAllowedInStaticContext`).
- The executing account’s raw code is not a 23-byte delegation indicator beginning with `0xef0100` or `0xef0101` (`SelfDelegateWithoutDelegation`).
- `delegate_address` is the zero address (`SelfDelegateToZeroAddress`).

Every execution charges `SETSELFDELEGATE_ACCESS_GAS`, 100 gas, equal to EIP-8038 `WARM_ACCESS`. It also charges `SETSELFDELEGATE_WRITE_GAS`, 9,000 gas, equal to EIP-8038 `ACCOUNT_WRITE`, when `0xef0101 || delegate_address` differs from the account’s pending delegation indicator, or from its raw code if no update is pending.

Migrating `0xef0100 || X` to `0xef0101 || X` therefore costs 9,100 gas. Re-recording an identical `0xef0101 || X` costs 100 gas. Write gas is never refunded. `delegate_address` is not accessed or warmed.

The instruction records the pending indicator:

```text
0xef0101 || delegate_address
```

It immediately exits the current call frame successfully with empty return data, like `RETURN(0, 0)`, and pushes nothing onto the stack.

The pending update does not change code visible during the current top-level frame. Code inspection and subsequent calls continue to observe the existing indicator until commit.

`VM::commit_pending_delegations` applies pending updates after successful completion of an ordinary transaction’s top-level frame or an individual EIP-8141 frame. A later update for the same authority replaces an earlier one. The deferred write charges no additional gas.

Reverting calls or frames discard their pending updates. Atomic-batch unroll also restores delegation changes committed by earlier frames in that batch.

An account without code can establish its first ECDSA-disabled delegation through EIP-8141’s default-code set-delegate operation. Its 24-byte data is `0xca5eb5e1 || delegate`, using `SET_DELEGATE_SELECTOR = 0xca5eb5e1` and a 20-byte delegate address. See [Default set-delegate behavior](./eip-8141.md#default-set-delegate-behavior).

From Hegota, `0xef0101` delegates execution like `0xef0100`, while disabling the account’s original ECDSA authority:

- EIP-3607 sender validation rejects ECDSA-authenticated transactions from the account.
- EIP-7702 processing skips authorizations signed by that authority.
- Mempool admission rejects those ECDSA transactions.
- New-head maintenance removes already-pooled ECDSA transactions through `remove_ecdsa_signed_txs_of`, preserving frame transactions.

Frame transactions remain subject to their own account-code validation and approval rules. `ValidationObserver` bans `SETSELFDELEGATE` throughout validation-prefix execution, including deployment frames. Proof pure contexts also prohibit it.

## EIP-8151: Account-Code-Restricted ecRecover

At Hegota, the `ecRecover` precompile checks the raw code of a successfully recovered address.

| Recovery outcome | Gas charged by the precompile | Output |
|---|---:|---|
| Recovery fails | 3,000 | Empty bytes. |
| Recovery succeeds; signer is cold | 3,000 + 3,100 = 6,100 | Address or empty bytes after code and, if needed, vouch checks. |
| Recovery succeeds; signer is warm | 3,000 + 200 = 3,200 | Address or empty bytes after code and, if needed, vouch checks. |

These amounts exclude the caller’s surrounding call and memory charges. A call forwarding only 3,000 gas runs out of gas whenever recovery succeeds, even if the signer has vouched; a vouch does not waive the code-check fee.

The code-check fee consists of a 3,000-gas cold or 100-gas warm account access, plus a 100-gas code query. ethrex determines warmth before reading the account and charges the entire check before warming, recording, or accessing it.

If the charge cannot be paid, the call halts out of gas and performs no recovered-account access. Failed cryptographic recovery also performs no such access.

After a paid check, ethrex returns the recovered address, left-padded to 32 bytes, without requiring a vouch when raw code is:

```text
empty
```

or exactly:

```text
0xef0100 || 20-byte delegate address
```

Ordinary contract code, malformed delegation code, and `0xef0101` fail the code check. For these accounts, ethrex checks for a vouch for the exact recovery input. Without a vouch, it returns `b""`. Rejection returns successful precompile execution with empty output, matching recovery failure.

A paid account read remains in the BAL if the code check rejects the address or an enclosing scope reverts. Address warming follows revertible execution substate and restores to its entry state on revert.

`VM::check_ecrecover_signer_code` applies the code and vouch checks to both nested and top-level precompile execution. TCO and non-TCO dispatch use the same checks. They run after cryptographic recovery, including a precompile-cache hit; the cache stores only the recovery result and its base gas cost. The state-dependent checks are repeated after every successful recovery.

Because `ecRecover` reads state, a proof verifier’s pure-context `STATICCALL` to it halts.

### Vouched Signatures (`TSTORE`)

An account whose raw code fails the code check can authorize an individual recovery input through its own transient storage. The EIP-8151 target is the merged revision [`78597b80`](https://github.com/ethereum/EIPs/blob/78597b809ff30dec636687e60885710b3d227972/EIPS/eip-8151.md), with the corresponding execution specification in [EELS#4152 at `e7f7cd31bc`](https://github.com/ethereum/execution-specs/commit/e7f7cd31bc).

The key is derived as follows:

```text
VOUCH_PREFIX = keccak256("EIP-8151 vouch")
             = 0x0a49df071b52ad385cf3b868cfb9a22dcb15cf05316eb181a1c94a3b7ef68e19

input = first 128 bytes of calldata, right-padded with zero bytes if shorter
      = hash[32] || v[32] || r[32] || s[32]

slot = keccak256(VOUCH_PREFIX || input)
vouched = transient_storage[recovered_address][slot] != 0
```

The domain string is encoded as its literal UTF-8 bytes, without a terminator. Each input word occupies 32 bytes, including `v`; bytes beyond position 127 are ignored. Short and long calldata therefore use the same normalization as recovery itself. The key binds all four words, so another signature over the same digest needs its own vouch.

Only code executing in the recovered account's context can write that account's slot with `TSTORE`. This includes code executing through delegation or `DELEGATECALL`. A value in another account's transient storage, including a separate caller or delegate target, does not qualify. Any nonzero 256-bit value qualifies; zero withdraws the vouch. Cryptographic recovery must still succeed and identify the account.

The lookup happens only after a failed, fully paid raw-code check. It uses `Substate::get_transient`, without accessing persistent storage. It adds no gas charge, warms no address or storage key, and creates no additional block access list (BAL) record. The ordinary paid account-code read still warms and records the signer. Executing `TSTORE` and computing a key in account code retain their normal opcode costs.

Transient storage starts empty for each transaction and each EIP-8141 frame. A vouch survives successful nested calls within that transaction or frame, but ends at its boundary unless cleared earlier. Reverting a scope restores its earlier transient values, including undoing a vouch or restoring a reverted clear. Both frame execution and validation-prefix simulation clear transient storage between frames. A `VERIFY` frame starts empty and executes statically, so it cannot establish a vouch with `TSTORE`.

While the slot remains nonzero, repeated recoveries of the same input can use it; recovery does not consume it. Account code should validate authorization covering its own address and the complete input before writing the slot, then clear it when the intended use ends.

`VM::ecrecover_input` captures the normalized input before recovery. `VM::ecrecover_vouched` derives the key using the configured `Crypto::keccak256` implementation and reads the recovered account's transient substate. `ECRECOVER_VOUCH_PREFIX` holds the domain separator.

Vouching adds no mempool dependency. Transient storage begins empty, and any vouch established during simulation follows from the transaction and code already tracked. Existing recovered-signer dependencies and limits still apply.

### Mempool signer dependencies

During frame-prefix simulation, `ValidationObserver` records recovered addresses other than the transaction sender. Each `RecoveredSigner` includes its frame index and whether the recovered digest equals the transaction’s `sig_hash`.

The local pending limits are:

| Digest | Limit |
|---|---:|
| Transaction `sig_hash` | 16 |
| Any other digest | 4 |

Recoveries outside a separate payment frame count per pending transaction. Recoveries inside separate payment frames count per distinct paymaster, with reference counts for removal. The transaction and paymaster counters are separate and keyed by signer and digest category.

Admission checks and updates these counters under the mempool insertion lock.

Post-block revalidation refreshes the dependencies from the new simulation. `Mempool::update_frame_tx_signer_dependencies` checks released and added dependencies and replaces their counters under one write lock. If the replacement exceeds a signer limit, the transaction is evicted. A changed payer also causes eviction so that the transaction cannot retain a reservation against the previous payer.

## EIP-8483: Post-Quantum Registration Requests

The predeploy runtimes come from [sys-asm#60 at `fa4dbd67`](https://github.com/ethereum/sys-asm/tree/fa4dbd67), pinned through merged [EELS#4084](https://github.com/ethereum/execution-specs/pull/4084) (`7feee2ce7c`). Their addresses and runtime bytes also match [ethereum-genesis-generator#353](https://github.com/ethpandaops/ethereum-genesis-generator/pull/353).

The validator format follows merged [consensus-specs#5980](https://github.com/ethereum/consensus-specs/pull/5980) and the EIP-8483 revision merged in [EIPs#12896](https://github.com/ethereum/EIPs/pull/12896) ([`03b1c726`](https://github.com/ethereum/EIPs/blob/03b1c726/EIPS/eip-8483.md)). Validator `pq_data` contains a 36-byte leanXMSS public key and a 36-byte VRF root, totaling 72 bytes. The execution-layer contract treats the latter 36 bytes as unsigned material reserved for future use.

The validator runtime supports this expanded format for leanVM `bindings-v0.23.0-beta.3`. The leanXMSS public-key, message, and signature encodings remain wire-compatible with `beta.2`. The builder runtime and registration format are unchanged.

| Property | Validator registration | Builder registration |
|---|---:|---:|
| Runtime bytecode | 1,297 bytes | 1,275 bytes |
| leanXMSS public key | 36 bytes | 36 bytes |
| Post-quantum material (`pq_data`) | 72 bytes (36B leanXMSS pubkey + 36B VRF root) | 36 bytes |
| Proof of possession | 1,894 bytes | 1,894 bytes |
| Registration calldata | 2,014 bytes | 1,978 bytes |
| Queued record, excluding request type | 140 bytes | 104 bytes |

Registration calldata concatenates the 48-byte validator or builder public key, `pq_data`, and the proof of possession. A queued record concatenates the 20-byte source address, the 48-byte public key, and `pq_data`; it excludes the proof of possession.

Both genesis files, `l1-hegota.json` and `l1_native.json`, allocate these runtime bytes at the addresses below. In `l1-hegota.json`, each predeploy has nonce `1`, zero balance, and storage slot `0` set to the constructor's `PRE_FORK` sentinel:

```text
0xfffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe
```

This value is `2^256 - 2`. Until the first system call, registrations pay the provisional fixed fee of `500,000,000,000,000` wei. The first empty-calldata system call resets the excess to zero and enables the dynamic fee. The native genesis retains empty storage for these allocations and therefore starts with zero excess.

After user transactions and the EIP-8282 builder request calls, Hegota executes two registration system calls in order:

| Order | Predeploy | Address | Request type |
|---|---|---|---|
| 1 | Validator registration | `0x0000A087E18201ADFAB5F03B33CB571F7E158344` | `0x05` |
| 2 | Builder registration | `0x00001d225e8c1148b8f9C412a514727f9808ee20` | `0x06` |

Each call uses:

```text
caller:   SYSTEM_ADDRESS
          0xfffffffffffffffffffffffffffffffffffffffe
calldata: empty
gas:      30_000_000
value:    0
```

`LEVM::dequeue_pq_registration_requests` invokes the shared system-call path. `generic_system_contract_levm` checks for missing predeploy code, and unsuccessful execution invalidates the block.

The calls use the dedicated system gas budget without transaction intrinsic gas or user fee settlement. Their gas is excluded from ordinary block transaction gas accounting.

`finish_all_requests_levm` appends `Requests::ValidatorPqRegistration` and `Requests::BuilderPqRegistration` after the builder exit requests. Request extraction preserves the returned bytes without decoding individual records. Encoding prefixes those bytes with the corresponding request type.

For empty output, the encoded entry contains only its type byte. `compute_requests_hash` excludes entries of length one, so empty registration output makes no contribution to `requests_hash`.

The predeploy addresses and request type assignments are provisional Devnet-0 values.

## EIP-8148: Custom Sweep Threshold Requests

The set sweep threshold predeploy at `0x00003560fC19181eD4576a690F3e63271f008148` has a 544-byte runtime. Its address, runtime bytes, and genesis storage match [ethereum-genesis-generator#337](https://github.com/ethpandaops/ethereum-genesis-generator/pull/337), with devnet enablement in [#357](https://github.com/ethpandaops/ethereum-genesis-generator/pull/357).

The request type is `0x07` (`SWEEP_THRESHOLD_REQUEST_TYPE`). The EIP text predates EIP-8483 and still lists `0x05`. EIP-8483 uses `0x05` and `0x06`, so the Hegota + EIP-8148 devnet coordinates `0x07` with the consensus layer through [nflaig/consensus-specs#41](https://github.com/nflaig/consensus-specs/pull/41) and [consensus-specs specs/_features/eip8148](https://github.com/ethereum/consensus-specs/tree/master/specs/_features/eip8148).

A user call with exactly 56 bytes of input, `validator_pubkey[48] || threshold_be[8]`, queues a request when `msg.value >= get_fee()`. The threshold is a big-endian `uint64` in Gwei. The call emits a 76-byte `LOG0`: `source_address[20] || validator_pubkey[48] || threshold_be[8]`, where `source_address` is `msg.sender`.

A user call with 0-byte input and value `0` returns the current fee. The fee parameters are `MIN_SET_SWEEP_THRESHOLD_REQUEST_FEE = 1`, `TARGET_SET_SWEEP_THRESHOLD_REQUESTS_PER_BLOCK = 2`, and `SET_SWEEP_THRESHOLD_REQUEST_FEE_UPDATE_FRACTION = 17`. The minimum fee is 1 wei.

Both genesis files allocate the runtime with nonce `1` and zero balance. In `l1-hegota.json`, storage slot `0` is initialized to `EXCESS_INHIBITOR`:

```text
0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff
```

This value is `2^256 - 1`. It blocks user requests and fee queries until the first empty-calldata system call clears the excess to `0`. `l1_native.json` leaves storage empty (`{}`) and therefore starts with zero excess.

On `Fork::Hegota` and later, `extract_system_requests_levm` runs the set sweep threshold system call after the two EIP-8483 registration system calls. It uses `SYSTEM_ADDRESS`, empty calldata, `30_000_000` gas, and value `0`. Its gas is excluded from ordinary block transaction gas accounting.

The runtime dequeues up to `16` requests (`MAX_SET_SWEEP_THRESHOLD_REQUESTS_PER_BLOCK`) and returns concatenated 76-byte SSZ records: `source_address[20] || validator_pubkey[48] || threshold_le[8]`. The returned threshold is little-endian; the input and log retain big-endian encoding.

`LEVM::dequeue_set_sweep_threshold_requests` invokes `generic_system_contract_levm`. Missing predeploy code or a reverting system call invalidates the block. `finish_all_requests_levm` appends `Requests::SetSweepThreshold` after `Requests::BuilderPqRegistration`, preserving the returned bytes without decoding individual records.

For empty output, the encoded entry is the single byte `[0x07]`. `compute_requests_hash` excludes this entry, so empty sweep threshold output makes no contribution to `requests_hash`.

The predeploy address and request type assignment are provisional Devnet-0 values.

### System contract discovery

For Hegota, `eth_config.current.systemContracts` reports all ten contracts selected by `system_contracts_for_fork(Fork::Hegota)`:

| Contract | Configuration key |
|---|---|
| Beacon roots | `BEACON_ROOTS_ADDRESS` |
| Historical block hashes | `HISTORY_STORAGE_ADDRESS` |
| Validator deposits | `DEPOSIT_CONTRACT_ADDRESS` |
| Withdrawal requests | `WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS` |
| Consolidation requests | `CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS` |
| Builder deposits | `BUILDER_DEPOSIT_CONTRACT_ADDRESS` |
| Builder exits | `BUILDER_EXIT_CONTRACT_ADDRESS` |
| Validator post-quantum registrations | `VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS` |
| Builder post-quantum registrations | `BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS` |
| Set sweep threshold requests | `SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS` |

The two registration entries and the sweep threshold entry use the addresses above. Amsterdam reports the preceding seven contracts.

## Provisional Devnet-0 Constants

| Constant or assignment | Value | Source |
|---|---|---|
| `Opcode::SETSELFDELEGATE` | `0xA7` | `crates/vm/levm/src/opcodes.rs` |
| `gas_cost::SETSELFDELEGATE_ACCESS_GAS` | `100` | `crates/vm/levm/src/gas_cost.rs` |
| `gas_cost::SETSELFDELEGATE_WRITE_GAS` | `9,000` | `crates/vm/levm/src/gas_cost.rs` |
| `SET_DELEGATE_SELECTOR` | `0xca5eb5e1` | `crates/common/types/transaction.rs` |
| `SET_DELEGATE_DATA_LENGTH` | `24` | `crates/common/types/transaction.rs` |
| `FRAME_TX_SECP256K1_VERIFIER` | `0x00000000000000000000000000000000000081a1` | `crates/common/types/transaction.rs` |
| `FRAME_TX_P256_VERIFIER` | `0x00000000000000000000000000000000000081a2` | `crates/common/types/transaction.rs` |
| `FRAME_TX_LEANSPHINCS_VERIFIER` | `0x00000000000000000000000000000000000081a3` | `crates/common/types/transaction.rs` |
| `LEANSPHINCS_VERIFIER_GAS` | `21,200` | `crates/common/types/transaction.rs` |
| `FRAME_TX_FLOOR_GAS_PER_BYTE` | `64` | `crates/common/types/transaction.rs` |
| `FRAME_TX_MAX_VERIFY_GAS` | `100,000` execution gas | `crates/common/types/transaction.rs` |
| `FRAME_TX_MAX_VERIFY_STATE_GAS` | `500,000` state gas | `crates/common/types/transaction.rs` |
| `VALIDATOR_PQ_REGISTRATION_TYPE` | `0x05` | `crates/common/types/requests.rs` |
| `BUILDER_PQ_REGISTRATION_TYPE` | `0x06` | `crates/common/types/requests.rs` |
| `SWEEP_THRESHOLD_REQUEST_TYPE` | `0x07` | `crates/common/types/requests.rs` |
| `VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS` | `0x0000A087E18201ADFAB5F03B33CB571F7E158344` | `crates/vm/system_contracts.rs` |
| `BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS` | `0x00001d225e8c1148b8f9C412a514727f9808ee20` | `crates/vm/system_contracts.rs` |
| `SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS` | `0x00003560fC19181eD4576a690F3e63271f008148` | `crates/vm/system_contracts.rs` |
| `SYS_CALL_GAS_LIMIT` | `30,000,000` | `crates/vm/levm/src/constants.rs` |
| `FRAME_TX_MAX_PENDING_PER_SIGNER` | `16` | `crates/common/types/transaction.rs` |
| `FRAME_TX_MAX_PENDING_PER_SIGNER_OTHER_DIGEST` | `4` | `crates/common/types/transaction.rs` |
| `FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER` | `1` | `crates/common/types/transaction.rs` |

The verifier addresses, `SETSELFDELEGATE` byte assignment, and registration and sweep threshold addresses and types are devnet assignments. Validation budgets and pending limits are mempool policy. EIP-8151 does not prescribe the local values `16` and `4`.

## Known Scope Notes & Limitations

- **Native leanSPHINCS:** Verification requires the native-only `leansphincs` Cargo feature. Native blockchain builds enable it; builds without it accept no leanSPHINCS claims.
- **Stateless SSZ:** `ExecutionRequests` in `crates/common/types/stateless_ssz.rs` contains the five lists through builder exits. Hegota request lists for types `0x05`, `0x06`, and `0x07` are not yet added.
- **Guest execution:** `crates/guest-program-v2` does not yet implement Hegota semantics. Its `fuzz-diff` fork selection rejects Hegota, and its transaction filtering rejects frame transactions.
- **Canonical paymaster:** The canonical paymaster code hash remains pending upstream specification. ethrex recognizes no canonical paymaster and applies the noncanonical pending limit and validation restrictions.

## File Reference

Paths are relative to the repository root.

| Area | File | Symbols or configuration |
|---|---|---|
| Fork activation | `crates/common/types/genesis.rs` | `Fork::Hegota`, `ChainConfig::hegota_time`, `is_hegota_activated` |
| Devnet genesis | `fixtures/genesis/l1-hegota.json` | `hegotaTime`, `blobSchedule.hegota`, registration runtimes and slot-0 `PRE_FORK` sentinel; sweep threshold runtime and slot-0 `EXCESS_INHIBITOR` |
| Native genesis | `fixtures/genesis/l1_native.json` | Updated registration addresses and runtimes; sweep threshold runtime with empty storage |
| EF blockchain forks | `tooling/ef_tests/blockchain/fork.rs` | `BOGOTA_CONFIG`, `AMSTERDAM_TO_BOGOTA_AT_15K_CONFIG`, `Fork::Bogota`, `Fork::AmsterdamToBogotaAtTime15k` |
| EF engine fork parsing | `tooling/ef_tests/engine/src/fixture.rs` | Bogota, Hegota, and Heze mapping |
| EIP-8141 format and policy constants | `crates/common/types/transaction.rs` | `FrameTransaction`, `FrameTransaction::content_bytes`, `Frame`, `FrameMode`, `WrappedFrameTransaction`, `FRAME_TX_FLOOR_GAS_PER_BYTE`, `FRAME_TX_MAX_VERIFY_GAS`, `LEANSPHINCS_VERIFIER_GAS`, `SET_DELEGATE_SELECTOR`, `SET_DELEGATE_DATA_LENGTH`, signer-limit constants |
| EIP-8141 execution | `crates/vm/levm/src/vm.rs` | `FrameTxContext`, `VM::execute_frame_tx`, `verify_proof_frame_claim` |
| EIP-8141 instructions | `crates/vm/levm/src/opcode_handlers/frame_tx.rs` | `OpApproveHandler`, `OpHasClaimHandler`, `OpPureStaticCallHandler`, `execute_default_verify`, `execute_default_set_delegate` |
| Protocol verifiers | `crates/vm/levm/src/protocol_verifiers.rs` | `protocol_verifier_gas`, `verify_protocol_claim`, `LEANSPHINCS_PROOF_LENGTH` |
| Native leanSPHINCS | `crates/common/crypto/leansphincs.rs`; `crates/common/crypto/Cargo.toml`; `crates/blockchain/Cargo.toml` | `leansphincs_verify`, `LEANSPHINCS_PUBLIC_KEY_SIZE`, `LEANSPHINCS_MESSAGE_SIZE`, `LEANSPHINCS_SIGNATURE_SIZE`, `leansphincs` feature |
| EIP-7851 indicators | `crates/common/types/account.rs` | `ECDSA_DISABLED_DELEGATION_PREFIX`, `is_ecdsa_disabled_delegation`, `is_delegation_indicator` |
| EIP-7851 opcode | `crates/vm/levm/src/opcode_handlers/system.rs`; `crates/vm/levm/src/opcodes.rs`; `crates/vm/levm/src/gas_cost.rs`; `crates/vm/levm/src/errors.rs` | `OpSetSelfDelegateHandler`, `Opcode::SETSELFDELEGATE`, `SETSELFDELEGATE_ACCESS_GAS`, `SETSELFDELEGATE_WRITE_GAS`, `ExceptionalHalt::SelfDelegateToZeroAddress` |
| Delegation execution and authorization | `crates/vm/levm/src/utils.rs` | `code_has_delegation`, `delegated_code`, `follows_delegation`, `VM::eip7702_set_access_code` |
| Delegation commit | `crates/vm/levm/src/vm.rs` | `VM::commit_pending_delegations`, `VM::set_ecdsa_disabled_delegation`, `Substate::pending_delegate` |
| EIP-3607 sender validation | `crates/vm/levm/src/hooks/default_hook.rs` | `validate_sender` |
| EIP-8151 execution | `crates/vm/levm/src/vm.rs`; `crates/vm/levm/src/precompiles.rs`; `crates/vm/levm/src/gas_cost.rs` | `VM::check_ecrecover_signer_code`, `ECRECOVER_COST`, `COLD_ACCOUNT_ACCESS_AMSTERDAM`, `WARM_ADDRESS_ACCESS_COST` |
| EIP-8151 vouching | `crates/vm/levm/src/vm.rs`; `crates/vm/levm/src/opcode_handlers/system.rs` | `ECRECOVER_VOUCH_PREFIX`, `VM::ecrecover_input`, `VM::ecrecover_vouched`, nested precompile checks |
| Transient storage | `crates/vm/levm/src/vm.rs`; `crates/vm/levm/src/opcode_handlers/stack_memory_storage_flow.rs` | `Substate::get_transient`, `Substate::set_transient`, `Substate::clear_transient_storage`, `OpTStoreHandler` |
| EIP-8151 vouch tests | `test/tests/levm/eip8151_vouch_tests.rs`; `test/tests/levm/mod.rs` | Normalized inputs, signature binding, gas boundaries, BAL, clearing, rollback, and frame lifetime |
| Validation observation | `crates/vm/levm/src/validation_observer.rs` | `ValidationObserver`, `RecoveredSigner`, `record_recovered_signer` |
| Mempool maintenance | `crates/blockchain/blockchain.rs`; `crates/blockchain/mempool.rs` | `revalidate_frame_txs_after_block`, `signer_dependencies`, `SignerDependency`, `update_frame_tx_signer_dependencies`, `remove_ecdsa_signed_txs_of` |
| EIP-8483 predeploys | `crates/vm/system_contracts.rs` | `HEGOTA_REQUEST_PREDEPLOYS`, validator and builder registration address constants |
| EIP-8148 predeploy | `crates/vm/system_contracts.rs` | `SET_SWEEP_THRESHOLD_REQUEST_PREDEPLOY_ADDRESS`, `HEGOTA_REQUEST_PREDEPLOYS` |
| System contract discovery | `crates/vm/system_contracts.rs`; `crates/networking/rpc/eth/client.rs` | `SYSTEM_CONTRACTS`, `system_contracts_for_fork`, `Config`, `get_config_for_fork`, `eth_config_lists_the_hegota_system_contracts` |
| EIP-8483 system calls | `crates/vm/backends/levm/mod.rs` | `LEVM::dequeue_pq_registration_requests`, `generic_system_contract_levm`, `extract_system_requests_levm`, `finish_all_requests_levm` |
| EIP-8148 system call | `crates/vm/backends/levm/mod.rs` | `LEVM::dequeue_set_sweep_threshold_requests`, `generic_system_contract_levm`, `extract_system_requests_levm`, `finish_all_requests_levm` |
| EIP-8148 tests | `test/tests/levm/requests_eip8148_extraction_tests.rs` | Genesis allocation, fee and queue behavior, threshold byte order, extraction, hashing, fork gating, and failed system calls |
| Request encoding and hashing | `crates/common/types/requests.rs` | `Requests::ValidatorPqRegistration`, `Requests::BuilderPqRegistration`, `Requests::SetSweepThreshold`, `SWEEP_THRESHOLD_REQUEST_TYPE`, `EncodedRequests`, `compute_requests_hash` |
| Stateless request scope | `crates/common/types/stateless_ssz.rs` | `ExecutionRequests` |
| Guest scope | `crates/guest-program-v2/fuzz-diff/src/oracle/levm.rs` | Hegota fork and frame-transaction rejection |
