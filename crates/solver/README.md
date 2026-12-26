# ethrex Solver

Fills other people's signed orders. `ethrex-solver` takes [CoW Protocol](https://docs.cow.fi/cow-protocol/tutorials/solvers/onboard) auctions over HTTP, picks the orders that the market can fill, asks an ethrex node for routes, and answers with solutions.

It is a program of its own. The node does not depend on it, and only needs the `quote` feature:

```
ethrex --network mainnet --quote.any ...
ethrex-solver --node http://127.0.0.1:8545 --listen 127.0.0.1:8090
```

`POST /solve` is the endpoint of CoW's solver interface. `/notify` writes what became of a solution to the log.

## How it works

1. An auction has thousands of orders. The reference prices that come with it tell which are within 1% of the market. Of those, the 100 with the most to win are tried (`--orders`).
2. Each gets the best route for what it sells. Buy orders get the least input that brings enough, and orders that allow parts are halved until one fits.
3. The node runs the swap. The output and the gas in the answer are what came out of that run, not an estimate.
4. The owner pays for the gas out of what they sell, or the share of it given with `--gas-share`. An order whose limit does not hold after that is left out.
5. The settlement contract calls the router, which takes the tokens and brings the output back.

Solutions found before the deadline are sent, less half a second (`--spare-ms`).

## Limits

- **It cannot settle yet.** The router is not audited and not deployed. Until it is, the solver answers with nothing, unless `--without-router` is given for tests.
- Taking part takes CoW's approval, an identity check and a bond.
- It has not been run with CoW's driver, and nothing was sent to the chain. Whole settlements were only simulated, see below.
- What an order asks to run before or after it (hooks) is left to the driver.
- One order per solution. It does not match orders with each other, use the tokens in the settlement contract, or take flashloans.
- It does not check that owners have the tokens.

## Whole settlements

On 26 December 2026 answers were turned into calls to CoW's settlement contract and run on a mainnet node, from the address of an approved solver, with the router's code put in place for the run.

- 121 real signed orders settled, all sell orders. What the owner gave and got and the fee matched the answer to the unit in all of them. Most were run on the block before their real settlement, with routes from a few blocks later.
- 66 made-up orders of $1,000 to $3 million, half of them buy orders, with a stand-in for the signature: all exact and within their limits.
- In the last run, 95 of 113 settled. The others had been filled already, needed a hook or ETH wrapping that the test does not do, lacked the tokens, had moved in price by more than the 1% allowed, had a signature their contract refused, or needed state the node no longer had. In an earlier run orders that need a flash loan failed too, and two others for reasons that were not found. One of those two settled on a later try.
- Settling took 95,000 to 130,000 gas besides the swap for most orders. The solver counts 120,000. Routes and runs on different blocks make some of these numbers less exact.

## Against the winners

On 26 December 2026 the node's routes were compared with the winning bids of 74 auctions, 127 orders, by CoW's score. The cost of settling was left out, which favours us, and our prices were one block later than the start of the auction.

- All orders: a median of 1.2 basis points behind the winner.
- Orders with one bid (58): 0.7 behind, never ahead.
- Orders with five or more bids (52): 2.3 behind, ahead in 9. Eight of those were worth less than 0.03 ETH, where the cost left out would decide.

So it does not win auctions yet.

In a second run of 51 orders the gap was split. Before gas, the median order was exactly even with the winner: what is missing is the gas, about 0.6 basis points for the swap and 0.3 for the settlement. The winners of such orders charge little or none of it to the owner. `--gas-share 0` does the same, at the solver's own cost. Even then most of them would be ties.

The orders with the largest gaps (up to 230) are mostly for tokens with little on-chain liquidity. Of those that could be looked up, several were filled by market makers that sign prices privately, which are not in any pool.
