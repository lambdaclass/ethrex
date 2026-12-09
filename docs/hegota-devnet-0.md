# Hegota Devnet-0

`hegota-devnet-0` implements frame transactions, code-controlled delegation, account-code-restricted signature recovery, and post-quantum registration requests in the ethrex execution layer.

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
| Registration predeploy allocations | Nonempty runtime code, nonce `1`, zero balance |

The EF blockchain runner supports `Bogota` through `BOGOTA_CONFIG` and `AmsterdamToBogotaAtTime15k` through `AMSTERDAM_TO_BOGOTA_AT_15K_CONFIG`. The transition configuration activates Hegota at timestamp `15,000`. The engine fixture parser also maps `Bogota`, `Hegota`, and `Heze` to `Fork::Hegota`.

## Included Execution-Layer EIPs

| EIP | Pinned specification target | Implemented behavior |
|---|---|---|
| [EIP-8141](https://github.com/ethereum/EIPs/blob/d44d2fd4/EIPS/eip-8141.md) | EIPs `d44d2fd4`; EELS [`forks/bogota` at `05a99ac9a7`](https://github.com/ethereum/execution-specs/tree/05a99ac9a7/src/ethereum/forks/bogota) | Proof frames, account approval, two-dimensional gas, blob transport, frame receipts, and mempool validation. |
| [EIP-7851](https://github.com/ethereum/EIPs/blob/2531ce094ea203db1999382143aa12b081b524e1/EIPS/eip-7851.md) | EIPs `2531ce09` | Deferred self-delegation updates and retirement of protocol-level ECDSA authority. |
| [EIP-8151](https://github.com/ethereum/EIPs/blob/8194528a2ee9a4893a398a5871c470ab0ac3b09a/EIPS/eip-8151.md) | EIPs `8194528a` | Account-code checks and access charging for `ecRecover`, plus mempool signer dependencies. |
| [EIP-8483](https://github.com/ethereum/EIPs/blob/430e1563bfa9825a9b0d724d15a557196815e255/EIPS/eip-8483.md) | EIPs `430e1563` | Validator and builder registration system calls and request types `0x05` and `0x06`. |

## EIP-8141: Frame Transactions

Type `0x06` transactions carry an explicit sender and an ordered frame list. Leading `PROOF` frames establish claims; account code queries those claims with `HASCLAIM` and approves execution or payment with `APPROVE`.

The four modes are `DEFAULT`, `VERIFY`, `SENDER`, and `PROOF`. Each frame declares execution and state gas limits. A transaction-wide `max_fee` covers both dimensions and any blob gas.

The canonical RLP payload nests the fee pair and each frame’s gas-limit pair. Signature hashing replaces proof bytes with their claim and length. Transaction hashing also commits to a witness hash over the proofs.

Protocol verifiers occupy `0x81a1`, `0x81a2`, and `0x81a3`. Direct message calls halt. Delegation stored at a verifier address is not followed. An account delegating to a verifier executes empty code with empty output while retaining delegation access gas and BAL read recording.

Blob-carrying frame transactions have RPC, mempool, P2P, and payload support. Receipts expose the payer and per-frame execution gas, state gas, status, and logs. Atomic-batch rollback removes batch effects while preserving execution gas already consumed.

See [EIP-8141: Frame Transactions](./eip-8141.md) for encoding, opcode tables, gas formulas, receipts, and mempool policy.

## EIP-7851: Code-Controlled EOA Delegation

`SETSELFDELEGATE`, opcode `0xA7`, costs 9,500 gas. It consumes one stack word, interprets its low 160 bits as a delegate address, and operates on the current execution-context account.

The account’s raw code must be a 23-byte delegation indicator beginning with `0xef0100` or `0xef0101`. Execution in a static context or an account without such an indicator halts exceptionally.

A zero delegate pushes `0` and records no update. A nonzero delegate pushes `1` and records:

```text
0xef0101 || delegate_address
```

The pending update does not change code visible during the current top-level frame. Code inspection and subsequent calls continue to observe the existing indicator until commit.

`VM::commit_pending_delegations` applies pending updates after successful completion of an ordinary transaction’s top-level frame or an individual EIP-8141 frame. A later update for the same authority replaces an earlier one. The deferred write charges no additional gas.

Reverting calls or frames discard their pending updates. Atomic-batch unroll also restores delegation changes committed by earlier frames in that batch.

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
| Recovery succeeds; signer is cold | 3,000 + 3,100 = 6,100 | Address or empty bytes after code check. |
| Recovery succeeds; signer is warm | 3,000 + 200 = 3,200 | Address or empty bytes after code check. |

These amounts exclude the caller’s surrounding call and memory charges.

The code-check fee consists of a 3,000-gas cold or 100-gas warm account access, plus a 100-gas code query. ethrex determines warmth before reading the account and charges the entire check before warming, recording, or accessing it.

If the charge cannot be paid, the call halts out of gas and performs no recovered-account access. Failed cryptographic recovery also performs no such access.

After a paid check, ethrex returns the recovered address, left-padded to 32 bytes, only when raw code is:

```text
empty
```

or exactly:

```text
0xef0100 || 20-byte delegate address
```

Ordinary contract code, malformed delegation code, and `0xef0101` return `b""`. Rejection returns successful precompile execution with empty output, matching recovery failure.

A paid account read remains in the BAL if the code check rejects the address or an enclosing scope reverts. Address warming follows revertible execution substate and restores to its entry state on revert.

`VM::check_ecrecover_signer_code` applies the check to both nested and top-level precompile execution. It runs after cryptographic recovery, so cached recovery results do not bypass the state-dependent check.

Because `ecRecover` reads state, a proof verifier’s pure-context `STATICCALL` to it halts.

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

After user transactions and the EIP-8282 builder request calls, Hegota executes two registration system calls in order:

| Order | Predeploy | Address | Request type |
|---|---|---|---|
| 1 | Validator registration | `0x0000cb477fcdafce22307a89f990bff8f87795aa` | `0x05` |
| 2 | Builder registration | `0x000018973c6addcd2abdde521f97bc7bc5f4b9a3` | `0x06` |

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

`finish_all_requests_levm` appends `Requests::ValidatorPqRegistration` and `Requests::BuilderPqRegistration` after the builder exit requests. Encoding prefixes the returned bytes with the corresponding request type.

For empty output, the encoded entry contains only its type byte. `compute_requests_hash` excludes entries of length one, so empty registration output makes no contribution to `requests_hash`.

The predeploy addresses and request type assignments are provisional Devnet-0 values.

## Provisional Devnet-0 Constants

| Constant or assignment | Value | Source |
|---|---|---|
| `Opcode::SETSELFDELEGATE` | `0xA7` | `crates/vm/levm/src/opcodes.rs` |
| `gas_cost::SETSELFDELEGATE` | `9,500` | `crates/vm/levm/src/gas_cost.rs` |
| `FRAME_TX_SECP256K1_VERIFIER` | `0x00000000000000000000000000000000000081a1` | `crates/common/types/transaction.rs` |
| `FRAME_TX_P256_VERIFIER` | `0x00000000000000000000000000000000000081a2` | `crates/common/types/transaction.rs` |
| `FRAME_TX_LEANSPHINCS_VERIFIER` | `0x00000000000000000000000000000000000081a3` | `crates/common/types/transaction.rs` |
| `FRAME_TX_MAX_VERIFY_GAS` | `100,000` execution gas | `crates/common/types/transaction.rs` |
| `FRAME_TX_MAX_VERIFY_STATE_GAS` | `500,000` state gas | `crates/common/types/transaction.rs` |
| `VALIDATOR_PQ_REGISTRATION_TYPE` | `0x05` | `crates/common/types/requests.rs` |
| `BUILDER_PQ_REGISTRATION_TYPE` | `0x06` | `crates/common/types/requests.rs` |
| `VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS` | `0x0000cb477fcdafce22307a89f990bff8f87795aa` | `crates/vm/system_contracts.rs` |
| `BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS` | `0x000018973c6addcd2abdde521f97bc7bc5f4b9a3` | `crates/vm/system_contracts.rs` |
| `SYS_CALL_GAS_LIMIT` | `30,000,000` | `crates/vm/levm/src/constants.rs` |
| `FRAME_TX_MAX_PENDING_PER_SIGNER` | `16` | `crates/common/types/transaction.rs` |
| `FRAME_TX_MAX_PENDING_PER_SIGNER_OTHER_DIGEST` | `4` | `crates/common/types/transaction.rs` |
| `FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER` | `1` | `crates/common/types/transaction.rs` |

The verifier addresses, `SETSELFDELEGATE` byte assignment, and registration addresses and types are devnet assignments. Validation budgets and pending limits are mempool policy. EIP-8151 does not prescribe the local values `16` and `4`.

## Known Scope Notes & Limitations

- **Native leanSPHINCS:** Verification requires the native-only `leansphincs` Cargo feature. Native blockchain builds enable it; builds without it accept no leanSPHINCS claims.
- **Stateless SSZ:** `ExecutionRequests` in `crates/common/types/stateless_ssz.rs` contains the five lists through builder exits. Registration lists for types `0x05` and `0x06` are not yet added.
- **Guest execution:** `crates/guest-program-v2` does not yet implement Hegota semantics. Its `fuzz-diff` fork selection rejects Hegota, and its transaction filtering rejects frame transactions.
- **Canonical paymaster:** The canonical paymaster code hash remains pending upstream specification. ethrex recognizes no canonical paymaster and applies the noncanonical pending limit and validation restrictions.

## File Reference

Paths are relative to the repository root.

| Area | File | Symbols or configuration |
|---|---|---|
| Fork activation | `crates/common/types/genesis.rs` | `Fork::Hegota`, `ChainConfig::hegota_time`, `is_hegota_activated` |
| Devnet genesis | `fixtures/genesis/l1-hegota.json` | `hegotaTime`, `blobSchedule.hegota`, registration predeploy allocations |
| EF blockchain forks | `tooling/ef_tests/blockchain/fork.rs` | `BOGOTA_CONFIG`, `AMSTERDAM_TO_BOGOTA_AT_15K_CONFIG`, `Fork::Bogota`, `Fork::AmsterdamToBogotaAtTime15k` |
| EF engine fork parsing | `tooling/ef_tests/engine/src/fixture.rs` | Bogota, Hegota, and Heze mapping |
| EIP-8141 format and policy constants | `crates/common/types/transaction.rs` | `FrameTransaction`, `Frame`, `FrameMode`, `WrappedFrameTransaction`, `FRAME_TX_MAX_VERIFY_GAS`, signer-limit constants |
| EIP-8141 execution | `crates/vm/levm/src/vm.rs` | `FrameTxContext`, `VM::execute_frame_tx`, `verify_proof_frame_claim` |
| EIP-8141 instructions | `crates/vm/levm/src/opcode_handlers/frame_tx.rs` | `OpApproveHandler`, `OpHasClaimHandler`, `OpPureStaticCallHandler`, `execute_default_verify` |
| Protocol verifiers | `crates/vm/levm/src/protocol_verifiers.rs` | `protocol_verifier_gas`, `verify_protocol_claim` |
| Native leanSPHINCS | `crates/common/crypto/leansphincs.rs`; `crates/common/crypto/Cargo.toml`; `crates/blockchain/Cargo.toml` | `leansphincs_verify`, `leansphincs` feature |
| EIP-7851 indicators | `crates/common/types/account.rs` | `ECDSA_DISABLED_DELEGATION_PREFIX`, `is_ecdsa_disabled_delegation`, `is_delegation_indicator` |
| EIP-7851 opcode | `crates/vm/levm/src/opcode_handlers/system.rs`; `crates/vm/levm/src/opcodes.rs`; `crates/vm/levm/src/gas_cost.rs` | `OpSetSelfDelegateHandler`, `Opcode::SETSELFDELEGATE`, `SETSELFDELEGATE` gas |
| Delegation execution and authorization | `crates/vm/levm/src/utils.rs` | `code_has_delegation`, `delegated_code`, `follows_delegation`, `VM::eip7702_set_access_code` |
| Delegation commit | `crates/vm/levm/src/vm.rs` | `VM::commit_pending_delegations` |
| EIP-3607 sender validation | `crates/vm/levm/src/hooks/default_hook.rs` | `validate_sender` |
| EIP-8151 execution | `crates/vm/levm/src/vm.rs`; `crates/vm/levm/src/precompiles.rs`; `crates/vm/levm/src/gas_cost.rs` | `VM::check_ecrecover_signer_code`, `ECRECOVER_COST`, `COLD_ACCOUNT_ACCESS_AMSTERDAM`, `WARM_ADDRESS_ACCESS_COST` |
| Validation observation | `crates/vm/levm/src/validation_observer.rs` | `ValidationObserver`, `RecoveredSigner`, `record_recovered_signer` |
| Mempool maintenance | `crates/blockchain/blockchain.rs`; `crates/blockchain/mempool.rs` | `revalidate_frame_txs_after_block`, `signer_dependencies`, `SignerDependency`, `update_frame_tx_signer_dependencies`, `remove_ecdsa_signed_txs_of` |
| EIP-8483 predeploys | `crates/vm/system_contracts.rs` | `HEGOTA_REQUEST_PREDEPLOYS`, validator and builder registration address constants |
| EIP-8483 system calls | `crates/vm/backends/levm/mod.rs` | `LEVM::dequeue_pq_registration_requests`, `generic_system_contract_levm`, `extract_system_requests_levm`, `finish_all_requests_levm` |
| Request encoding and hashing | `crates/common/types/requests.rs` | `Requests::ValidatorPqRegistration`, `Requests::BuilderPqRegistration`, `EncodedRequests`, `compute_requests_hash` |
| Stateless request scope | `crates/common/types/stateless_ssz.rs` | `ExecutionRequests` |
| Guest scope | `crates/guest-program-v2/fuzz-diff/src/oracle/levm.rs` | Hegota fork and frame-transaction rejection |
