# Ethrex Quote

Swap quotes, routes and ready-to-send transactions from inside the node.

- `ethrex-quote`: the maths of each kind of pool, and the search for the best route. It depends on no node code.
- `ethrex-quote-engine`: follows the pools in the node's state, block by block.
- The `quote` RPC namespace, in `crates/networking/rpc/quote.rs`.

The node has all this only when built with the `quote` feature, which is off by default:

```
cargo build --release --bin ethrex --features quote
ethrex --http.api eth,quote --ws.enabled --quote.any
```

`ethrex --help` then describes `--quote.any`, `--quote.pairs` and `--quote.makers`. Amounts are hex. Address zero is ETH.

## Any token, or some pairs

With `--quote.any` the node quotes any token, with nothing to set up. It always follows WETH, USDC, USDT, WBTC and DAI. The first request that names another token looks up its pools with those five, and with the other token of the request, in the node's own state. From then on they are followed block by block like the rest. There is room for 1,000 tokens, and pairs of tokens outside those five, and past that the ones asked for longest ago go. Those of subscriptions stay, up to half of the room: then the node refuses subscriptions to more.

- A route goes through those five tokens and the two of the request, never through a token that somebody else asked for.
- The node follows the 1,000 tokens asked for last, counting two tokens outside the five that are asked for together as one more. A token asked for again after an hour gets its new pools looked up too. What had no pool is looked up again after ten blocks.
- The five are looked up against each other and followed always. To have routes go through more tokens, add them with `--quote.pairs`.
- On mainnet (Ryzen 9 7950X3D, 26 December 2026) the first request for a token took 40 to 90 ms soon after the node started, and 8 to 40 ms later. After that a route takes about 1 ms over HTTP.
- V4 pools with unusual settings are known by their events. They are only found if they had one in the last 300 blocks before the node started, or since.
- Anybody can make a token. `quote_swap` runs the swap, so it catches those that refuse to be sold or take a fee on the way to the router. A token bought that takes a fee on transfers delivers less than `minAmountOut`: the router checks what it pays out, not what arrives. `quote_route` and `quote_exactInput` go by the pools alone.

With `--quote.pairs 0xa0b8…eb48/0xc02a…6cc2,0xa0b8…eb48/0xdac1…1ec7` alone, the node follows those pairs only, and routes go through all of them.

## Methods

| Method | Answer |
|---|---|
| `quote_exactInput` | the best single pool |
| `quote_route` | the best split over all pools and through other tokens |
| `quote_swap` | that route as a transaction, with the output and gas it had when the node ran it |
| `quote_pools` | the pools followed |
| `eth_subscribe` `quoteRoute` | the answer of `quote_route` now and whenever it changes |
| `eth_subscribe` `quotePools` | every pool with its state, and then what changes: see [Streams](#streams) |

```json
{"method": "quote_swap", "params": [{
  "tokenIn": "0xa0b8…eb48", "tokenOut": "0x0000…0000", "amountIn": "0x3b9aca00",
  "sender": "0x…", "slippageBps": 50, "gasPrice": "0x3b9aca00", "after": "pending"
}]}
```

- `gasPrice` (wei) or `legCost` (what 120,000 gas cost, in `tokenOut`) leaves out pools that do not earn their gas. Each kind of pool counts with the gas it was measured to take, and a V3 swap with each tick it passes. `gas` in the answer is the estimate for the whole transaction.
- `after` quotes for the state after transactions in the mempool: `"pending"` for all that fit in the next block, or a list of at most 64 hashes.
- `makers: true` counts market makers in. See below.
- `priorityFee` (wei, only `quote_swap`) has the test run pay that tip. Some contracts charge those who tip more: V4 hooks can, and Slipstream has a tax for it that is not switched on on Ethereum (28 December 2026: `mevTaxModule()` of its fee contract is zero, and pools ask the same fee at any tip). Routes are searched with the fees for no tip, so if that changes, `quote_route` and `quote_exactInput` are too high for transactions that tip a lot, while `quote_swap` with `priorityFee` gives what comes out.
- `minChangeBps`, for subscriptions, skips changes smaller than that.

## Streams

`quotePools` is for those who search routes on their own machine. The first messages bring every pool followed, with all that a quote depends on. After that, each block brings what changed.

```json
{"method": "eth_subscribe", "params": ["quotePools", {"pairs": [["0xa0b8…eb48", "0x7fc6…dae9"]]}]}
```

`pairs`, at most 64, limits it to the pools that routes between the two tokens of each pair can use. Without it come all the pools that the node follows, those for tokens that others asked for too.

```json
{"blockNumber": "0x1967b3c", "blockHash": "0x…", "complete": true,
 "changed": [{"pool": 3, "state": {"v3": {"sqrtPrice": "0x…", "tick": 201234, "liquidity": "0x…", "fees": [500, 500]}}}]}
```

- `added` pools come with their protocol, address, tokens and state, and get a number, which is theirs until they are `removed`. `changed` ones come with their new state, and `removed` is a list of numbers.
- The state is one of `v2`, `v3` (V4 too), `ekubo`, `curve`, `fluid` and `sampled`. A `v3` or `ekubo` state without `ticks` has the ones it had before. Its fields are documented in `ethrex_quote::stream`.
- A message holds the difference to the last one sent, whatever happened in between. After a reorg, or when the client was too slow for some blocks, there is nothing to undo and nothing to ask again.
- `complete` marks the last message of a block. Until then, pools that the node knows by trying swaps in them can be missing.
- Market makers are left out, as their prices are for one block.
- V4 hooks that only pass a swap on to other pools followed here are left out too, or the same money would count twice.
- On mainnet, with 579 pools followed, the first message of a block came 13 ms after `newHeads` and the complete one after 117 ms (medians of 7 blocks). The start is 1.3 MB. A block takes about 100 kB, nearly all of it for the pools known by trying: a swap in a V3 pool is 130 bytes.

`ethrex_quote::stream::Book` is a client. It takes the messages in, quotes each pool exactly as the node does, and searches routes. It needs no node code. `crates/quote/examples/follow.rs` shows it at work.

## Market makers

Some traders sell their own tokens from a contract, at prices they send to a block builder many times a second. The chain's state hardly ever shows a price that can still be had. The builder Titan publishes what it would write, and the node can read it:

```
ethrex ... --quote.makers https://eu.data.titanbuilder.xyz/data
```

The node then runs swaps in those contracts with the new prices in place, as for other pools with rules of their own. Tests compare the quotes with mainnet's answers for six makers: at most 0.01% off.

- 13 makers are known by name and tried for every pair. Any other maker of the feed is taken in too, for the pairs that the feed lists, if one of its contracts fills a swap through the same call as the 13. On 28 December 2026 that added Efficient (wstETH and ETH). Kaliber and Kipseli's new contract refuse that call, so they stay out. A route uses only one contract of a maker, as they may share their money, and none that fills its swaps from pools followed here. What does not trade is tried again after 300 blocks.
- Off by default, and each request has to ask with `makers: true`. If the node has no prices for the next block, it quotes without them.
- `makerPrices: true` in the answer means the route needs those prices. Titan built 51% of blocks on 25 December 2026, and other blocks can lack them. So `quote_swap` puts a second route without makers in the same transaction. The router runs it when the first one fails, or gives less than the second was to give. `fallback` in the answer has that route, and what the transaction gave when tried without the prices.
- The second route can split over pools and tokens like any other. A maker that uses up its gas does not stop it. What failed costs its gas all the same, so makers are only used where what they add is worth more than the gas lost in a block without them, taking both kinds of block as equally likely.
- `minAmountOut` holds for both routes. Send `gasLimit` along: an estimate on the head's state only sees the second. If no other pool fills the swap, there is no `fallback`, and it reverts in blocks without the prices.
- What they add, on three blocks of that day, over the best route through 145 pools. Mean over eight pairs of WETH, WBTC, USDC and USDT, after gas at the block's price: 2.0 bps for $1,000, 2.4 for $10,000, 5.7 for $100,000 and 25 for $1,000,000. Next to nothing between USDC and USDT. The 145 pools leave out Curve's pools for unequal tokens, Balancer, Maverick and V4 pools with swap hooks.
- Makers trade in some blocks of other builders too: of 600 blocks in a row, 58% of Titan's had such a trade, 55% of BuilderNet's and 10% of the rest. Which prices those blocks had is not known ahead.
- Changes of the feed to tokens, to the pools followed and their hooks, and to the router are ignored. It can change any other contract, also ones that pools ask for a fee or a rate. That only shows in answers for `makers: true`, so use a feed you trust.

## A market maker by request

Euclid signs an order for one trade by one sender, good for about half a minute. It asks for no account. With

```
ethrex ... --quote.euclid https://rfq.liquideuclid.com/tycho
```

a `quote_swap` with `requests: true` and a `sender` looks at the prices that Euclid shows. If they beat the best route, the node asks for a signed order, checks that it is for this trade, runs it on the head's state, and answers with it if it gives more after gas.

- The answer has `order` with the maker and the Unix time `until` which it is good, and `legs` is empty. `to` is 1inch's fifth router, which the sender has to approve instead of ours. The order pays `amountOut` or fails: it has no second route. It never lasts longer than `deadline`. A token that takes a fee on transfers delivers less.
- **Asking tells Euclid of the trade, the sender and the recipient.** So it is off by default, each request has to ask for it, and only trades that its prices would win are told.
- The node asks for one order at a time and at most five a second. Swaps that come meanwhile get their route.
- It is for whole swaps between tokens, on the head's state: not with `after`. Routes do not split over it, `quote_route` leaves it out, and ETH has to be wrapped first.
- On 28 December 2026 it had one pair, WETH and USDC, with 10 dollars to be had one way and 4 the other. The prices were 1.3% apart and did not move for an hour. So it hardly ever wins now.

## The router

`quote_swap` calls `engine/contracts/Router.sol`. Its address follows from its code, so it is the same wherever it is deployed. **It is not deployed on mainnet yet and has had no audit.** Until then `routerDeployed` is false, and the node lends the code to its own test run.

## Pools

| Exact, to the last unit | By trying swaps |
|---|---|
| Uniswap V2, V3, V4; SushiSwap V2, V3; PancakeSwap V2, V3; Lista; Ring Swap; Slipstream; Curve StableSwap; Fluid; Ekubo V2 and V3 with liquidity in ranges or over all prices, without an extension that runs at swaps other than the oracle of V3 | V4 pools whose hooks change swaps; ERC-4626 vaults; Curve pools for tokens of unequal value, or with rates that other contracts set; Balancer V2; Maverick V2; staking with Lido (wstETH), ether.fi (weETH) and Rocket Pool (rETH); Sky's DAI, USDS and USDC at par; market makers |

For the second kind the node runs swaps in the pool and joins the results with lines. It watches the storage those swaps read and tries again when some of it changes. In the tests such quotes are at most 0.01% under what the pool gives. `quote_pools` marks them as `sampled`.

Ring's pools count wrapped tokens and quote deeper than they can pay. Their quotes stop at what the wrappers hold.

Lido and ether.fi only go from ETH to their token, as the way back takes days. Rocket Pool pays ETH back while it has some at hand. For stETH and eETH themselves, use their wrapped forms: their balances change by themselves, so swaps of them cannot be tried.

Curve's and Maverick's pools are found by asking their registries on chain for each pair, and the six largest of each are followed. Balancer V2 has no such registry: ten of its pools are named in the code, and others are found when they trade. Tests compare 109 quotes with mainnet's answers: at most 0.03% under, and 0.0001% over.

A vault is found when one token of a pair is the vault's own share, so give the pair of the token and its share.
