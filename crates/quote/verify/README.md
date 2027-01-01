# Proofs

```
./run.sh                 # everything, about 45 minutes on 8 cores
./run.sh router lean     # some of it: router, attacks, rust, lean, mutants
```

It needs Nix and a network for the tools the first time. They go to `target/`. `JOBS=4` uses fewer cores.

## The router, on its bytecode

[Halmos](https://github.com/a16z/halmos) 0.3.3 runs `Router.hex` with symbolic input. `run.sh` first checks that `Router.sol` compiles to that file.

| | Proven for every call | Test |
|---|---|---|
| a | `transferFrom` takes from the caller of `swap` and pays the router. No other call the router makes spends an approval given to it. A vault's shares are only redeemed from the router itself. Balancer's vault is told to take from the router, pay the router and leave internal balances alone. | `check_swap`, `check_leg0..11`, `check_unknown` |
| b | `unlockCallback` works only for the V4 manager while a swap runs. The V3 callbacks work only for the V3 pool being traded. With no swap running, all of them revert. | `check_idle`, and at every call out in the others |
| c | A `swap` that returns has sent `out >= minOut` to `to`, before the deadline. `msg.value` was `amountIn` for ETH and zero for a token. | `check_swap` |
| d | A `swap` inside a `swap` reverts. | at every call out |
| | (a) to (e) hold for a swap with a second route too, whichever of the two runs. Nobody but the router calls `attempt`. | `check_try`, `check_idle`, and at every call out |
| | A Maverick pool is paid the full amount before it is called, and gets no data, so it calls nobody back. | `check_leg10` |
| e | A swap leaves BUSY and PAYEE at zero, and no debt behind. | `check_swap`, `check_leg0..11`, `check_unknown`, `check_loan` |

Tokens, wrappers, pools, WETH and the V4 manager are one hostile contract (`Actor` in `World.sol`). It answers 96 free bytes. For `transfer` and `transferFrom` it can also answer nothing or fail. Before it answers, any address can call any function of the router.

**Many legs.** `check_swap` runs a swap with no legs. `check_leg` runs one leg of each kind from the middle of a swap, with any debt in the token sold. It ends in a state it can start from. So the properties hold for any number of legs. That last step, and the same step for repeated callbacks (`check_callback`), is an argument on paper.

**Assumptions**

- The V4 manager calls `unlockCallback` only on the contract that called `unlock`, with the same bytes.
- Calls to an address without code succeed and return nothing. Precompiles count as such. So "a Maverick pool is paid" is about tokens that are contracts.
- Balancer's vault is hostile code in `check_leg9`. In the other proofs its address has no code. The router names it only for legs of kind 9, so to the others it is one more pool, like `ALICE` and `BOB`.
- "Sent" means the token was told to transfer that amount. A token that takes a fee delivers less.
- Gas is not modelled. The router starts with 2^128 wei, so that running out of ETH hides no path.
- The solver has 120 seconds per query. A timeout or a warning counts as a failure of the proof.

**Not covered**

- **Legs of kind 12 and 13, Ekubo's pools.** The router got them after these proofs. `check_unknown` expects that all kinds above 11 fail, so it does not hold for this router any more.

- That a route is a good one, or that the router sells as much as planned. Only `minOut` protects the caller.
- That the node writes the legs the caller meant (`engine/src/swap.rs`).
- Whole swaps of several legs in one symbolic run. Two V2 legs did not finish in 25 minutes.

## Attacks

`./run.sh attacks` runs them. They fail on the router, and work on the same router without the guard, as it was once.

- **A debt left behind.** Legs that start with byte 0 could carry `LOAN`. Inside a lock of its own, an attacker made the router note a debt and paid the manager with `settleFor`. The note stayed for the rest of the transaction. The next swap of that token, by anyone, sold that much less, and the attacker collected the rest. The victim lost up to its slippage. A larger debt made every swap of the token revert. It took one transaction with both swaps in it, as bundlers make.
- **Token `0x…01` shared its slot with PAYEE**, so a loan of it could let an address below 2^128 use the V3 callbacks. The planted bug `slot` brings it back, and the proofs reject it.

What stays, by design: for one unit of a token, anybody gets an endless allowance over the router's balance of it (`test_allowance_outlives_the_swap`). During a later swap, whoever holds one and gets to run code can take what is in the router. `minOut` bounds the loss.

## Rust

[Kani](https://github.com/model-checking/kani) 0.69 on the real `math.rs` and `v2.rs`, for all inputs unless a row says otherwise.

| Function | Proven |
|---|---|
| `float_below` | The largest float at or below `n`, for every `n` |
| `mul_div` | `floor(a b / d)` and whether there is a rest. `None` just when `d` is 0 or the quotient needs over 256 bits |
| `mul_div_up`, `div_up` | One more when there is a rest. `None` where that overflows |
| `V2Pool::quote`, 256 bits | `floor(keep a y / (10000 x + keep a))` for any fee. `None` just when an amount or the output is 0, the input takes the reserve past 2^112 - 1, the numerator needs over 256 bits, the quotient over 128, or the pool cannot pay it (`most`) |
| `V2Pool::quote`, 128 bits | Taken for all inputs where everything fits, asks for the right numerator, has an answer unless that is 0 or the pool cannot pay it. Assumes that no amount is 0 and that the input keeps the reserve below 2^112. The row above covers the rest |
| The same, bounded | The answer is that formula, and `None` where it gives 0, for every input and both reserves below 512 and the fees of Uniswap and PancakeSwap, by trying all 267 million (`small.rs`) |

Assumption: `ruint` multiplies and divides correctly, and so does `u128::checked_mul`. The proofs replace those with "any answer" and check what they are asked and what becomes of the answer.

The solvers did not finish on "one 128-bit division equals another": z3, cvc5, CaDiCaL and Kissat all ran out of the 2 to 20 minutes they got. So the last division of the 128-bit path is only checked in the bounded row.

The proofs found three faults, all fixed since. The planted bugs `saturated`, `nothing` and `overfull` bring them back.

- `float_below(u128::MAX)` was 2^128, one too many.
- `quote` gave 0 where the pair reverts.
- `quote` gave an answer for an input that takes the reserve to 2^112 or more, where the pair reverts.

## Lean

`lean/V2.lean` is a **model** of a V2 pool on natural numbers, not the code. It leaves out the cap `most`, and gives 0 or a number where `quote` says `None`. For all reserves above zero, all inputs and any fee:

- `uniswap`: with 9970 of 10 000 kept, the output is Uniswap's own formula.
- `out_lt`: the output is less than the reserve.
- `fits`: with the bought reserve below 2^112 and an input that keeps the other one below 2^112, `quote` has no overflow.
- `out_zero`: the output is 0 just when the numerator is smaller than the denominator. There `quote` says `None`.
- `out_mono`: more in never gives less out.
- `product_grows`: the product of the reserves never falls.
- `split`: two swaps in a row never pay more than one of both amounts.

## Can they fail?

`./run.sh mutants` plants the bugs in `mutants.txt` one at a time. Each must be rejected by the proof named there. The logs in `target/bug-*/` end with the calls that broke it. `Reach` in `Router.t.sol` checks that a swap and each kind of leg can succeed, and `kani::cover` does so in Rust. `V2.lean` ends with changed claims that are false.

## Before it is deployed

The router needs a security review of its own. Known so far:

- `allow` lets the pool of a leg take any amount of a token from the router, for good, and anybody can name any contract as a pool. The router holds nothing between transactions. But a contract that is called in the middle of somebody's swap, such as a hook or a token, could take what is there at that moment. The swap still pays `minOut` or fails, so what is at stake is what is above that. Allow the exact amount, or take the allowance back.
- `minOut` is checked against what the router holds, not what the recipient gets. A token that takes a fee on transfers delivers less.
