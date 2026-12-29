# Local Dune Analytics in 1 Command (`Ethrex Streams -> DuckDB / Parquet`)

Stream live canonical Ethereum **blocks, transactions, receipts, event logs, decoded ERC-20 `Transfer`s, and exact post-execution account/storage state diffs** directly from `ethrex --stream.enabled` into **DuckDB** (with a zero-dependency stdlib **SQLite** fallback) and optional **reorg-safe partitioned Parquet files**.

- **Atomic Reorg Rollbacks:** Every `chain_reorged` event validates the local canonical anchor and atomically deletes reverted rows (`block_number > commonAncestorNumber`) and inserts the replacement canonical chain in a single ACID transaction, while recording an immutable audit trail in `reorg_history` and reconciling Parquet partitions via a durable `parquet_outbox` table.
- **Hash-Verified Overlap Cursor Resume:** Persists `chain_id`, `db_instance_id`, and canonical tip in `indexer_meta`, automatically reconnecting with 1-block overlap (`fromBlock = head`) so offline same-height and shortening reorgs are reconciled atomically (and failing closed on chain-ID mismatch, sequence gaps, or silent block gaps).
- **Exact State Diffs for Free:** Because `Ethrex Streams` emits post-execution `AccountUpdate` diffs natively, you can query ETH balance updates, contract deployments, and raw storage slot transitions in SQL without re-running `debug_traceBlock`.

---

## 1-Command Quickstart

### 1. Start `ethrex` with Streams enabled

```sh
ethrex \
  --network mainnet \
  --datadir /var/lib/ethrex \
  --stream.enabled \
  --stream.socket /var/lib/ethrex/mainnet/ethrex-stream.sock
```

### 2. Stream into DuckDB (and optional Parquet)

Install DuckDB (recommended for columnar SQL & native zero-dependency Parquet export):

```sh
pip install duckdb
```

Start indexing in 1 command:

```sh
python3 examples/streams/duckdb/indexer.py \
  --socket /var/lib/ethrex/mainnet/ethrex-stream.sock \
  --db ./mainnet.duckdb \
  --parquet-dir ./parquet
```

Or run with **zero pip dependencies** using Python's built-in SQLite backend:

```sh
python3 examples/streams/duckdb/indexer.py \
  --socket /var/lib/ethrex/mainnet/ethrex-stream.sock \
  --db ./mainnet.sqlite \
  --sqlite
```

---

## Copy-Paste DuckDB SQL Queries

Open `./mainnet.duckdb` (or query the exported Parquet directory directly with `read_parquet('./parquet/<table>/*.parquet')`):

### 1. Top ERC-20 Token Transfer Volume (Exact Arbitrary-Precision `BIGNUM`)

```sql
SELECT
  token_address,
  COUNT(*) AS transfer_count,
  SUM(CAST(amount_dec AS BIGNUM)) AS total_raw_volume
FROM erc20_transfers
GROUP BY token_address
ORDER BY transfer_count DESC
LIMIT 20;
```

### 2. Biggest ETH Balance Movers (From Native `Ethrex Streams` State Diffs)

```sql
WITH ordered AS (
  SELECT
    address,
    block_number,
    balance_eth,
    LAG(balance_eth) OVER (
      PARTITION BY address ORDER BY block_number
    ) AS prev_balance_eth
  FROM state_diffs
  WHERE balance_eth IS NOT NULL
)
SELECT
  address,
  block_number,
  balance_eth - prev_balance_eth AS delta_eth
FROM ordered
WHERE prev_balance_eth IS NOT NULL
ORDER BY ABS(balance_eth - prev_balance_eth) DESC
LIMIT 20;
```

*(Exact arbitrary-precision wei strings are preserved in `balance_dec` and `balance_hex` for exact reconciliation.)*

### 3. EIP-1559 ETH Burned & Gas Utilization per Block

```sql
SELECT
  b.block_number,
  b.transaction_count,
  b.gas_used AS header_gas_used,
  ROUND(100.0 * b.gas_used / NULLIF(b.gas_limit, 0), 2) AS fill_pct,
  (CAST(t.receipt_gas_used AS HUGEINT) * COALESCE(b.base_fee_per_gas, 0)) / 1e18 AS eth_burned
FROM blocks b
LEFT JOIN (
  SELECT block_number, MAX(cumulative_gas_used) AS receipt_gas_used
  FROM transactions
  GROUP BY block_number
) t ON t.block_number = b.block_number
ORDER BY b.block_number DESC
LIMIT 25;
```

### 4. Storage Slot Mutations for a Specific Contract

```sql
SELECT
  block_number,
  slot,
  value_hex,
  value_dec
FROM storage_diffs
WHERE address = '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48'
ORDER BY block_number DESC, slot
LIMIT 50;
```

### 5. Live Canonical Reorg Audit Trail

```sql
SELECT
  id,
  seq,
  common_ancestor_number,
  common_ancestor_hash,
  reverted_count,
  committed_count,
  reverted_hashes_json,
  committed_hashes_json
FROM reorg_history
ORDER BY id DESC;
```

---

## Tables Created

| Table | Primary Key | Description |
| --- | --- | --- |
| `blocks` | `block_number` | Canonical block headers, gas metrics, `base_fee_per_gas` (nullable), and `state_diffs_available`. |
| `transactions` | `(block_number, tx_index)` | Tx hashes, `succeeded`, `cumulative_gas_used`, computed per-tx `gas_used`, and `log_count`. |
| `logs` | `(block_number, log_index)` | Raw flattened event logs (`topic0..topic3`, `topics_json`, `data`). |
| `erc20_transfers` | `(block_number, log_index)` | Strict ERC-20 `Transfer(address,address,uint256)` rows (excludes 4-topic ERC-721 logs and non-zero upper-12-byte topics), with exact `amount_dec`/`amount_hex` and `amount_approx`. |
| `state_diffs` | `(block_number, diff_index)` | Post-execution account diffs (`removed`, `removed_storage`, `nonce`, `balance_hex`/`balance_dec`/`balance_eth`, `code_hash`, `code_bytes_len`, `code_hex`, `storage_writes_count`). |
| `storage_diffs` | `(block_number, address, slot)` | Flattened per-slot storage writes (`value_hex`, `value_dec`). |
| `reorg_history` | `id` | Permanent immutable audit log of observed `chain_reorged` transitions (survives server `seq` resets). |
| `stream_gaps` | `id` | Audit log of skipped windows when `--on-gap live` is explicitly enabled. |
| `parquet_outbox` | `id` | Durable SQL-to-Parquet pending export/rollback queue reconciled automatically on startup. |
| `indexer_meta` | `key` | Persistent `schema_version`, `db_instance_id`, `chain_id`, `head_block_number`, `head_block_hash`, `pending_from_block`, `last_event_seq`, `total_reorgs`. |

---

## Running the Test Suite

Zero external packages required:

```sh
python3 -m unittest discover -s examples/streams/duckdb -v
```

## Compare two local fork branches

Start a disposable `ethrex fork --port 8545` instance. From the repository root,
run the counter upgrade demo with SQLite capture enabled.

```sh
FORK_ANALYTICS_DB=./experiment.sqlite bash examples/fork/branch_diff_demo.sh
```

The demo compares two counter implementations, saves their differences, then
removes its temporary branches. Inspect the changed storage slots with

```sql
SELECT before_branch, after_branch, address, slot, before_value, after_value
FROM fork_runs JOIN fork_storage USING (run_id);
```

For existing branches, pause the Streams indexer to release its writer lock.
Use the matching database backend and the same chain ID as the indexed chain.

```sh
python3 examples/streams/duckdb/fork_diff.py main experiment \
  --rpc http://127.0.0.1:8545 --db ./mainnet.duckdb --backend duckdb
```

The importer reads `eth_chainId` and `ethrex_branchDiff` once per capture.
It prints a stable run ID. Repeating an identical comparison adds no rows.
Truncated comparisons are rejected. The three `fork_*` tables stay separate
from canonical data and Parquet exports, and survive chain reorganizations.

To find simulated changes to slots also written in the indexed baseline block,
join on the block hash, address and slot. This query requires Streams state diffs.

```sql
SELECT r.run_id, f.address, f.slot, s.value_hex AS indexed_write,
       f.before_value, f.after_value
FROM fork_storage f
JOIN fork_runs r ON r.run_id = f.run_id
JOIN storage_diffs s ON s.block_hash = r.before_hash
    AND s.address = f.address AND s.slot = f.slot
JOIN indexer_meta m ON m.key = 'chain_id' AND m.value = r.chain_id;
```

A fork can include unmined overrides. Matching head hashes alone cannot establish
that the fork's entire state equals the canonical state. A standalone fork demo
has no canonical rows until Streams data is indexed.

### Watch a branch comparison live

For a fresh local `ethrex fork --port 8545`, create a persistent experiment
branch and start the watcher in a Python environment with WebSocket support.

```sh
python3 -m pip install 'websockets>=15,<17'
curl -fsS http://127.0.0.1:8545 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"ethrex_branchCreate","params":["experiment","main"]}'
python3 examples/streams/duckdb/fork_diff.py main experiment \
  --watch --db ./watch.sqlite
```

In another terminal, switch to the experiment on this disposable fork and
change a balance without mining.

```sh
curl -fsS http://127.0.0.1:8545 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"ethrex_branchCheckout","params":["experiment"]}'
curl -fsS http://127.0.0.1:8545 -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"anvil_setBalance","params":["0x000000000000000000000000000000000000a11c","0x1234"]}'
```

The watcher subscribes to `newHeads` over WebSocket at the RPC address and
refreshes after five idle seconds (adjust with `--refresh`). It emits one
NDJSON line for the initial comparison and each observed change after SQL
commit. An A → B → A sequence produces three events and two unique runs.
Each restart begins a new session. A reconnect within a session resamples
both branches and skips unchanged results. A chain ID change or incomplete
diff stops capture.

This is a sampled history. Rapid intermediate changes and changes during
disconnects can be missed. The watcher holds the database writer lock.
Use a separate file while the canonical indexer runs, or pause the indexer
to use its database. Stop with Ctrl-C before querying the file.

```sql
SELECT e.session_id, e.seq, e.observed_ns, r.after_branch, a.address,
       a.before_balance, a.after_balance
FROM fork_events e JOIN fork_runs r USING (run_id)
LEFT JOIN fork_accounts a USING (run_id)
ORDER BY e.session_id, e.seq, a.address;
```
