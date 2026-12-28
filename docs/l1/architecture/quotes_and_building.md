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

Both end in the same step: move the pools that the logs name, and put the changes under later trials. For a built block most pools are not looked at. The engine knows which storage each pool goes by, and the block tells what it changed. What contracts read to tell about Fluid's pools, Slipstream's fees and Ring's limits is learned once for each head. The tests build the same transactions both ways and compare all pools and a tried swap, for each kind of pool that the chain tests cover.

### Following the builder

With quotes on (`--quote.any` or `--quote.pairs`), the node quotes on the blocks it builds for its validator:

1. `initiate_payload_build` and its rebuild loop leave each block they keep in `crates/blockchain/built_blocks.rs`. The builder never waits for the quotes. Only the latest block counts: one that was not picked up in time is dropped, and so are the quotes on it.
2. `BuildingQuotes::run` takes the block and runs `after_block` on a thread of its own. If the engine does not have the pools of the parent yet, it tries again once it does. Pools that are known by trying swaps, and that the block touched, are left out at first. They are tried again on the state of the block, and then the quotes come once more with all pools: `Building::complete` tells which it is.
3. Code in the node asks `BuildingQuotes::latest`. It answers while that block is the latest, its build goes on, and the engine's snapshot is the one the quotes started from. After `engine_getPayload`, at the end of the slot, or with a new head there is nothing.

Nothing in the node asks yet. This is for a block builder that runs inside it.

A swap tried on such a block runs under the block's own header, after its last transaction and before its withdrawals. As in `eth_call` and the other quotes, `BASEFEE` is zero. What the system contracts wrote at the end of the block is there already.

If quoting fails or panics, the block stays as it is. The work runs on a copy of what the engine knows, so it leaves no mark on the confirmed quotes, and holds the engine's lock only to make that copy. Shutdown waits up to five seconds for it before the store closes.

### Only inside the node

Quotes on a block being built tell what is in it before it is proposed. They stay in the node:

- `BuildingQuotes` is not part of `QuoteEngine`, and the RPC server only has the engine. Every `quote_*` method and subscription goes by the engine's snapshot, which is of a block of the chain, or by the mempool with `after`.
- `Blockchain::follow_built_blocks` works once. The node calls it before it serves anybody.
- Nothing is logged, warnings about pools included. Only a panic shows, as a line without details from the node and whatever Rust itself prints to stderr.
- State is read through views of their own, so it does not end up in the memory that RPC methods read from. The caches of contract code and of the file system are shared, as they are with the builder.

The tests in `crates/quote/engine/tests/live.rs` run the build loop with the RPC handlers and two subscriptions next to it and compare every answer while the node has the quotes, catch anything logged, and fail if a server's source names these types.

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

The database is a small one, made from saved mainnet pools, and fits in memory. For the block being built there are numbers [from Mainnet](#on-mainnet). What the pinned reads save there has not been measured.

### What the builder pays

Blocks of 50 swaps from two builders on one store, one of them followed or neither. From the ignored test `building_costs`, same machine and database as above, three runs of each kind, interleaved. Ranges of the medians, in microseconds:

| | Nobody follows | Followed |
|---|---|---|
| Starting a build, until the block can be fetched | 2,433 to 2,469 | 2,496 to 2,584 |
| The same, one build right after another | 2,381 to 2,401 | 2,459 to 2,478 |
| Fetching the block, as `engine_getPayload` does | 14 to 16 | 14 to 16 |

So a followed builder takes 3 to 4% longer, some 75 to 100 µs for each block, going by the median of the runs of each kind. It is the same whichever of the two is followed, and also when the quotes are done long before the next build, so it is not waiting for them. Why it happens was not looked into. The node builds at most about once a second for a slot. Quotes are ready 0.26 ms after the block, and 0.4 ms at the 90th percentile.

With the views of its own that keep it apart, `after_block` with 10 swaps now takes 58 µs, in one run, and not the 50 in the table.

### On Mainnet

From `cmd/ethrex/examples/quote_costs`, on a copy of a Mainnet database of 179 GiB at block 26,723,627, on a Ryzen 9 7950X3D with 32 threads that did nothing else. At each of the next 40 heights, three builders on one store made a block from the transactions of the real one, six times each and in turns, and quotes followed the third. The blocks had 242 transactions and 30 Mgas at the median, without those that carry blobs. The engine followed 1,201 to 1,256 pools: those of the 100 tokens with the most transfers in the last 100 blocks, besides the five it always follows.

| | Median | 90% | 99% |
|---|---|---|---|
| Build, not followed | 30.2 and 30.5 ms | 46 ms | 140 and 161 ms |
| Build, followed | 30.0 ms | 46 ms | 200 ms |
| The third builder when nobody is followed | 30.0 ms | 46 ms | 202 ms |
| Fetching the block, followed or not | 0.25 ms | 0.3 ms | 0.4 ms |
| Quotes ready after the block | 24.7 ms | 27.2 ms | 29.0 ms |
| `after_block` | 21.2 ms | 24.7 ms | 27.8 ms |
| `swap_after`, 10 WETH to USDC | 2.8 ms | 3.2 ms | 3.9 ms |
| `QuoteEngine::swap`, the same | 2.3 ms | 2.9 ms | 3.2 ms |
| `QuoteEngine::update` after a block | 153 ms | 157 ms | 159 ms |

**What the builder pays is lost in the noise.** Compared build by build at the same height, without the first and coldest round, the followed builder took 0.07% and 0.20% longer than the other two (95% of resamples between -0.1% and 0.5%). The other two differ by 0.16%. Against a second run of the same blocks with nobody followed, that makes some 70 to 80 µs, about what the small database shows, but here it is a quarter of a percent of a build.

**The quotes take far longer than there**, 25 ms and not 0.3, as there are 1,200 pools and not a handful. That is on another thread. For a builder in the node it is the time from a block to the first quote on it, and it comes before every new build at most once a second.

**Since then** only what a block touched is worked out again. Two thirds of the 21 ms went into reading once more what pools known by trying swaps had read. On the same database, with about 1,240 pools, medians over the next 6 heights:

| | Then | Now |
|---|---|---|
| `after_block` | 20.0 ms | 0.95 ms |
| `with_all_pools`: the touched pools that have to be tried again, 5 of them | left out | 36 ms |
| First quotes on a confirmed block | 25.9 ms | 4.4 ms |
| `QuoteEngine::update`, with all pools | 130 ms | 49 ms |

## What comes next

1. **Use the quotes on the block being built.** A builder in the node can ask `BuildingQuotes` for routes and trials, and add what pays to its next block.
2. **One ordering.** Replace the ordering in `pending.rs` with the builder's, so that the table above goes away for nodes that do not build.
3. **Several orderings of one block.** `crates/builder` runs alternatives from a shared prefix, but on maps in memory and with Shanghai rules. The same checkpoints can sit on a `StateView`: `ReplayedVmDatabase` already layers changes over one. Bundles then need the builder to take back more than one transaction: `apply_tx_to_payload_if` takes back the last.
4. **Seal late.** The build loop keeps the more valuable block already, but works out a state root for every candidate. [#7496](https://github.com/lambdaclass/ethrex/pull/7496) and [#7513](https://github.com/lambdaclass/ethrex/pull/7513) split filling from sealing. Both start from an older build loop.

Out of scope until reviewed on their own: signing, bids to relays, and deploying the quote router, which has had no audit.
