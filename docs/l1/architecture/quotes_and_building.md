# In-node Quotes and Block Building

How swap quotes, trial execution and block building share one state inside the node, what exists today, and what comes next. For the quotes themselves (methods, pools, limits) see [`crates/quote/README.md`](https://github.com/lambdaclass/ethrex/blob/main/crates/quote/README.md).

Ground rules: everything runs in LEVM as it is compiled, with no JIT and no new `unsafe`. Nothing here runs on the block validation path or writes to the store.

## The parts

| Part | Where | Reads state through |
|---|---|---|
| Pool maths and route search | `crates/quote` | nothing: it works on a `Snapshot` in memory |
| Pool following | `QuoteEngine::update` | one `StateView` of the head |
| Trying swaps (`quote_swap`), pools known by trying them, contract questions | `Bench`, `NextBlock` in `crates/quote/engine` | `pinned`: the shared `StateView` of the head |
| `eth_call`, `eth_estimateGas`, `eth_callBundle`, `eth_simulateV1` | `crates/networking/rpc/eth`, `crates/blockchain/{call_bundle,simulate}.rs` | the shared `StateView` of the block asked for |
| Block building | `PayloadBuildContext` in `crates/blockchain/payload.rs` | a `StateView` of the parent of its own, gone when the build ends |
| Offline order search | `crates/builder` | its own maps in memory. The node does not use it |

## One snapshot for a block's readers

`Store::state_view` pins an EthrexDB snapshot of a state root. For the last four heads it is opened once and shared, with the accounts and slots read through it so far. After 30 seconds the store lets go of it, and the next reader opens another. A pinned state cannot be sealed away by a checkpoint while somebody reads it, and never shows a later block.

A `StoreVmDatabase` made with `new` or `new_with_block_hash_cache` has no view. On EthrexDB each account or slot it reads then opens a snapshot of its own. Code that runs contracts in the node should use one of:

- `new_with_state_view`, for a call or a simulation;
- `new_with_unshared_state_view_and_block_hash_cache`, for building a block: a shared view would keep the parent's state for 30 seconds after the build;
- `from_state_view`, when a view is at hand.

`trials_read_through_the_snapshot_of_the_head` and `a_block_is_built_on_one_snapshot`, in `crates/quote/engine/tests/live.rs`, count the snapshots opened, so a reader that goes back to the old way fails them.

## From a built block to quotes

```text
mempool ──> PayloadBuildContext ──> PayloadBuildResult ──> proposer
                                      │ receipts (logs)
                                      │ account_updates
                                      v
head's Snapshot ──────────> QuoteEngine::after_block ──> Ahead ──> route, swap_after
```

There are two ways to quote for the state after transactions that are in no block yet:

- `after` and `after_mempool` run the transactions themselves, on the head's state.
- `after_block` takes a block that the node has built. The builder already has the logs and the changes that `after` works out, so nothing runs twice. It refuses a block whose parent is not the block of the quotes.

Both end in the same step: move the pools that the logs name, and put the changes under later trials. The tests build the same transactions both ways and compare all pools and a tried swap, for each kind of pool that the chain tests cover.

`after_block` is a library call. No RPC method uses it, and none should without a decision on who may see what the node is building.

### Where the two orders differ

`after: "pending"` predicts a block and the builder makes one, with separate code. They agree on the usual case, the highest tip first and each sender in nonce order, but not on these:

| | `after_mempool` | `fill_transactions` |
|---|---|---|
| Blob transactions | left out | included |
| Calls at the start of a block (EIP-4788, EIP-2935) | not made | made |
| Fee recipient | the head's | the one asked for |
| Gas that counts against the limit | after refunds | before refunds, and from Amsterdam in two dimensions |
| Block size limit (EIP-7934) | not checked | checked |
| Time limit | 300 ms | 250 ms for the first fill, then the slot |

With the node building, `after_block` avoids all of these.

## Latency

Medians in microseconds, from the ignored test `latency` in `crates/quote/engine/tests/live.rs`: release build on 4 cores of a Ryzen 9 7950X3D that also ran a mainnet node. Four runs with the pinned reads and four without, interleaved. The ranges are over those runs. Selling 1 WETH for USDC, with five pools followed.

| What | A snapshot per read | Pinned |
|---|---|---|
| `eth_call` of Uniswap's V3 quoter, one pool | 68 to 76 | the same |
| `quote_exactInput` | 5.5 | the same |
| `quote_route` | 18.5 | the same |
| Best single pool, in process | 0.6 | the same |
| Best route over five pools, in process | 2.9 | the same |
| `QuoteEngine::swap`: route, and the transaction tried | 735 to 747 | 435 to 441 |
| `quote_swap` | 835 to 854 | 516 to 520 |
| `after` 10 waiting swaps, run again | 491 to 496 | 388 to 398 |
| `after_block` with the same 10 swaps | does not run them | 50 to 51 |
| Building a block of 10 swaps | 707 to 715 | 615 to 623 |
| Building a block of 50 swaps | 2603 to 2625 | 2361 to 2402 |

The four RPC methods are measured from the request's body to the answer's, without a socket. `eth_call` already read through the pinned state.

The database is a small one, made from saved mainnet pools, and fits in memory. What the pinned reads save on a full mainnet database, with its cold reads, has not been measured.

## What comes next

1. **Quote on the block being built.** Have `build_payload_loop` publish each candidate it keeps, and the engine call `after_block` on it. The loop holds an `Arc<PayloadBuildResult>` already. Decide first who may read those quotes.
2. **One ordering.** Replace the ordering in `pending.rs` with the builder's, so that the table above goes away for nodes that do not build.
3. **Several orderings of one block.** `crates/builder` runs alternatives from a shared prefix, but on maps in memory and with Shanghai rules. The same checkpoints can sit on a `StateView`: `ReplayedVmDatabase` already layers changes over one. Bundles then need the builder to take back more than one transaction: `apply_tx_to_payload_if` takes back the last.
4. **Seal late.** The build loop keeps the more valuable block already, but works out a state root for every candidate. [#7496](https://github.com/lambdaclass/ethrex/pull/7496) and [#7513](https://github.com/lambdaclass/ethrex/pull/7513) split filling from sealing. Both start from an older build loop.

Out of scope until reviewed on their own: signing, bids to relays, and deploying the quote router, which has had no audit.
