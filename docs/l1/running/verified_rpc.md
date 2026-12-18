# Zero-Trust Cryptographically Verified RPC (`ethrex-verified-rpc`)

`ethrex-verified-rpc` lets wallets, bots, auditors, and applications query **any untrusted Ethereum JSON-RPC endpoint** (Infura, Alchemy, public RPCs, or remote nodes) and execute `eth_call` **locally inside pure-Rust `LEVM`** with **zero trust in the RPC provider**.

Given a single trusted anchor — either a trusted **block hash** (`--block-hash`, required for `call`, `BLOCKHASH`, and `proxy`) or a trusted **block number + `stateRoot`** (`--block-number` + `--state-root`, for verified state reads `balance`/`nonce`/`storage`/`code`) — every response from the upstream RPC is independently verified locally before being returned:

- **Block headers**: `keccak256(rlp(header)) == trusted_block_hash` (and ancestor `BLOCKHASH` walks verify every intermediate `parentHash` link).
- **Accounts (`eth_getBalance`, `eth_getTransactionCount`)**: Yellow Paper Appendix D / EIP-1186 Merkle-Patricia Trie inclusion and non-inclusion proofs verified against `header.state_root`, with every JSON field cross-checked against the proven `AccountState`.
- **Storage (`eth_getStorageAt`)**: MPT inclusion and non-inclusion proofs verified against the proven `account.storage_root`, rejecting non-canonical RLP, truncated/corrupted nodes, and explicit zero leaves.
- **Bytecode (`eth_getCode`)**: `keccak256(code) == account.code_hash`.
- **Smart-contract calls (`eth_call`)**: executed locally inside `LEVM` (`VerifiedVmDatabase`) with on-demand MPT + bytecode verification of every touched account, slot, and `BLOCKHASH`.

Any spoofed balance, forged storage value, modified bytecode, altered block header, or corrupted/truncated proof fails closed with a typed `VerifiedRpcError`.

---

## Quickstart CLI

Build the standalone binary from the workspace root:

```bash
cargo build --release --locked -p ethrex-verified-rpc
```

### Verified State Reads

```bash
# Verified ETH balance (wei)
ethrex-verified-rpc \
  --rpc https://eth.llamarpc.com \
  --block-hash 0x<TRUSTED_BLOCK_HASH> \
  --json \
  balance 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045

# Verified account nonce
ethrex-verified-rpc \
  --rpc https://eth.llamarpc.com \
  --block-hash 0x<TRUSTED_BLOCK_HASH> \
  nonce 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045

# Verified storage slot
ethrex-verified-rpc \
  --rpc https://eth.llamarpc.com \
  --block-hash 0x<TRUSTED_BLOCK_HASH> \
  storage 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48 0x0

# Verified contract bytecode
ethrex-verified-rpc \
  --rpc https://eth.llamarpc.com \
  --block-hash 0x<TRUSTED_BLOCK_HASH> \
  code 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48
```

### Trustless Local `eth_call` in `LEVM`

```bash
ethrex-verified-rpc \
  --rpc https://eth.llamarpc.com \
  --block-hash 0x<TRUSTED_BLOCK_HASH> \
  --json \
  call \
  --to 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48 \
  --data 0x18160ddd
```

Example `--json` output includes cryptographic `proofSummary` telemetry:

```json
{
  "blockNumber": 21000000,
  "blockHash": "0x...",
  "output": "0x00000000000000000000000000000000000000000000000000000000...",
  "gasUsed": 24312,
  "proofSummary": {
    "accountsVerified": 2,
    "slotsVerified": 1,
    "codeBytesVerified": 4381,
    "blockHeadersVerified": 0,
    "cacheHits": 1,
    "verifyTimeUs": 184
  }
}
```

### Read-Only Local Verified JSON-RPC Proxy

Pin a local `127.0.0.1` JSON-RPC endpoint so existing wallets, `cast`, `viem`, or `ethers.js` scripts receive cryptographically verified answers without changing client code:

```bash
ethrex-verified-rpc \
  --rpc https://eth.llamarpc.com \
  --block-hash 0x<TRUSTED_BLOCK_HASH> \
  proxy --bind 127.0.0.1:8545
```

Supported read-only methods on the local proxy (pinned to the trusted block):
- `eth_chainId`, `eth_blockNumber`
- `eth_getBalance`, `eth_getTransactionCount`, `eth_getStorageAt`, `eth_getCode`, `eth_call`
- `eth_getBlockByHash`, `eth_getBlockByNumber` (header-only for pinned blocks whose empty body is proven by `transactionsRoot`, `sha3Uncles`, and `withdrawalsRoot`; non-empty blocks fail closed rather than fabricating empty bodies)
- `ethrex_verifiedProofSummary`

Mutating methods (e.g. `eth_sendRawTransaction`) and mismatched block tags are rejected cleanly.

---

## Rust Library Usage

```rust
use bytes::Bytes;
use ethrex_common::{Address, H256, types::{GenericTransaction, TxKind}};
use ethrex_verified_rpc::{VerifiedRpcClient, VerifiedRpcConfig};

let client = VerifiedRpcClient::from_trusted_block_hash(
    "https://eth.llamarpc.com",
    trusted_block_hash,
    VerifiedRpcConfig::default(),
)?;

let balance = client.verified_get_balance(address)?;
let slot0 = client.verified_get_storage_at(contract, H256::zero())?;
let call = client.verified_call(GenericTransaction {
    to: TxKind::Call(contract),
    input: Bytes::from_static(&[0x18, 0x16, 0x0d, 0xdd]),
    ..Default::default()
})?;
println!("verified output: 0x{}, verify_time_us={}", hex::encode(&call.output), call.proof_summary.verify_time_us);
```

## Security Properties

- `#![forbid(unsafe_code)]` and `#![deny(clippy::unwrap_used)]` across the entire crate.
- Direct iterative Yellow Paper Appendix D MPT verifier (zero recursion, hard node-count & node-size caps, strict `< 32 B` inline-vs-hashed discipline, canonical RLP enforcement).
- Upstream HTTP redirects disabled (`Policy::none()`), response size capped at `8 MiB`, bytecode capped at `2 MiB`, and URL credentials, path segments (e.g. provider API keys), and query parameters redacted from all error messages and logs.
- State-root-only clients (`from_trusted_block_number_and_state_root`) are strictly limited to verified state reads (`balance`, `nonce`, `storage`, `code`) and fail closed on header-dependent `verified_call`, `BLOCKHASH`, or `proxy` operations unless anchored to an authenticated block header (`--block-hash`).
- Verified with an end-to-end adversarial MitM test suite (`tooling/verified-rpc/tests/verified_rpc_e2e_mitm.rs`) covering balance spoofing, storage spoofing, bytecode tampering, account existence/non-existence spoofing, block header spoofing, proof node bit-flips & truncation, mid-`verified_call` storage spoofing, and ancestor `BLOCKHASH` header spoofing.
