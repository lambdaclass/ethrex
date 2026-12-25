# Proofs

```
./run.sh                 # everything, about 15 minutes on 8 cores
./run.sh router lean     # some of it: router, fixed, attacks, rust, lean, mutants
```

It needs Nix and a network for the tools the first time. They go to `target/`. `JOBS=4` uses fewer cores.

## The router, on its bytecode

[Halmos](https://github.com/a16z/halmos) 0.3.3 runs `Router.hex` with symbolic input. `run.sh` first checks that `Router.sol` compiles to that file.

| | Proven for every call | Test |
|---|---|---|
| a | `transferFrom` takes from the caller of `swap` and pays the router. No other call the router makes spends an approval given to it. A vault's shares are only redeemed from the router itself. | `check_swap`, `check_leg0..6` |
| b | `unlockCallback` works only for the V4 manager while a swap runs. The V3 callbacks work only for the V3 pool being traded. With no swap running, all of them revert. | `check_idle`, and at every call out in the others |
| c | A `swap` that returns has sent `out >= minOut` to `to`, before the deadline. `msg.value` was `amountIn` for ETH and zero for a token. | `check_swap` |
| d | A `swap` inside a `swap` reverts. | at every call out |
| e | A swap leaves BUSY and PAYEE at zero. | `check_swap` |

Tokens, pools, WETH and the V4 manager are one hostile contract (`Actor` in `World.sol`). It answers 96 free bytes. For `transfer` and `transferFrom` it can also answer nothing or fail. Before it answers, any address can call any function of the router.

**Many legs.** `check_swap` runs a swap with no legs. `check_leg` runs one leg of each kind from the middle of a swap, with any debt in the token sold. It ends in a state it can start from. So the properties hold for any number of legs. That last step, and the same step for repeated callbacks (`check_callback`), is an argument on paper.

**Assumptions**

- The V4 manager calls `unlockCallback` only on the contract that called `unlock`, with the same bytes.
- No leg sells token `0x…01`. See the faults below. The fixed router needs no such rule.
- Calls to an address without code succeed and return nothing. Precompiles count as such.
- "Sent" means the token was told to transfer that amount. A token that takes a fee delivers less.
- Gas is not modelled. The router starts with 2^128 wei, so that running out of ETH hides no path.
- The solver has 120 seconds per query. A timeout or a warning counts as a failure of the proof.

## Faults found in the router

`./run.sh attacks` runs them against the bytecode. The tests pass while the faults are there.

1. **A loan outside the V4 lock leaves its debt behind.** Legs that start with byte 0 can still carry `LOAN`. Inside a lock of its own, an attacker makes the router note a debt and pays the manager with `settleFor`. Only `unlockCallback` clears the note, so it stays for the rest of the transaction. The next swap of that token, by anyone, sells that much less, and the attacker collects the rest from the router. The victim loses up to its slippage. A larger debt makes every swap of the token revert. It takes one transaction with both swaps in it, as bundlers and settlement contracts make.
2. **Token `0x…01` shares its slot with PAYEE.** A loan of that token writes the amount where the pool allowed to call back is kept. Then an address below 2^128 can use the V3 callbacks. The real V4 manager cannot be paid in that token, so the transaction reverts. The proof does not hold without that fact.

`router/fix.diff` ends both. `./run.sh fixed` proves everything for the patched router, without the rule about token 1, and that loans outside the lock revert (`check_loan`).

The comment "There is nothing to take but during a swap" is true, but the allowance stays. For one unit of a token, anybody gets an endless allowance over the router's balance of it. During a later swap, whoever holds one and gets to run code can take what is in the router. `minOut` bounds the loss.

## Rust

[Kani](https://github.com/model-checking/kani) 0.69 on the real `math.rs` and `v2.rs`, for all inputs unless a row says otherwise.

| Function | Proven |
|---|---|
| `float_below` | The largest float at or below `n`, for every `n` but `u128::MAX` |
| `mul_div` | `floor(a b / d)` and whether there is a rest. `None` just when `d` is 0 or the quotient needs over 256 bits |
| `mul_div_up`, `div_up` | One more when there is a rest. `None` where that overflows |
| `V2Pool::quote`, 256 bits | `floor(997 a y / (1000 x + 997 a))`. `None` just when an amount is 0, the numerator needs over 256 bits, or the quotient over 128 |
| `V2Pool::quote`, 128 bits | Taken for all inputs where everything fits, asks for the right numerator, always has an answer |
| The same, bounded | The answer is that formula for every input and both reserves below 512, by trying all 133 million (`small.rs`) |

Assumption: `ruint` multiplies and divides correctly, and so does `u128::checked_mul`. The proofs replace those with "any answer" and check what they are asked and what becomes of the answer.

The solvers did not finish on "one 128-bit division equals another": z3, cvc5, CaDiCaL and Kissat all ran out of the 2 to 20 minutes they got. So the last division of the 128-bit path is only checked in the bounded row.

- **Fault:** `float_below(u128::MAX)` is 2^128, one too many. The cast back stops at `u128::MAX`, so the check does not see it. The route search casts back the same way, so no route is wrong today.
- `quote` gives an answer in two cases where the V2 pair reverts, though its comment says `None`: an output of 0, and an input that takes the reserve to 2^112 or more.

## Lean

`lean/V2.lean` is a **model** of a V2 pool on natural numbers, not the code. For all reserves above zero and all inputs:

- `out_lt`: the output is less than the reserve.
- `fits`: with the bought reserve below 2^112 and an input below 2^128, `quote` has no overflow.
- `out_mono`: more in never gives less out.
- `product_grows`: the product of the reserves never falls.
- `split`: two swaps in a row never pay more than one of both amounts.

## Can they fail?

`./run.sh mutants` plants the bugs in `mutants.txt` one at a time. Each must be rejected by the proof named there. `Reach` in `Router.t.sol` checks that a swap and each kind of leg can succeed, and `kani::cover` does so in Rust. `V2.lean` ends with changed claims that are false.
