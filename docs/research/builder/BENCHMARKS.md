# Benchmarking ethrex-builder against rbuilder

## Primary outcome

For each slot and deadline, score the highest **deliverable proposer payment in wei** among valid candidates the builder completed by that deadline. Use the same payment policy, required builder margin and zero subsidy for both engines. Use integer wei throughout.

Calculate the affordable payment from realized builder revenue, accounting for refunds, rebates, payment transaction costs and all other obligations exactly once. Verify that the final payload actually delivers the reported payment under the agreed fee-recipient rules. Exclude unrelated transfers and subsidies. Keep the margin fixed across builders. An optimistic simulation score does not qualify.

If no valid payload is ready, record zero and a miss. Retain an earlier valid payload if it remains eligible. An invalid submission is a correctness failure even if another candidate was available. Log late candidates separately and never credit them retroactively.

For each paired slot compute the signed difference in wei between ethrex-builder and rbuilder. Report mean, median, total, win/tie/loss counts, missed deadlines and invalid outputs. Report aggregate relative uplift as the sum of paired differences divided by the sum of rbuilder payments when that denominator is positive. Do not average per-slot percentages.

## Fair replay

- Pin both revisions, build flags, algorithms, thread counts, memory budgets, storage settings and hardware. Give both builders equivalent tuning time. Compare against the strongest eligible rbuilder configuration selected on separate calibration data. Include its ordering and parallel builders where supported.
- Feed both engines the same parent state, execution environment and orders in arrival order at their recorded times. Include cancellations, replacements, bundle constraints and blob data. Distinguish public-only traces from authorized private-flow traces. A canonical block alone cannot reconstruct competing orders or their arrival times.
- Use monotonic time and a common clock origin. Preselect one primary submission deadline. Also sample several deadlines to plot value over time. Count all work through finalization and serialization. For relay measurements, use the time the relay receives the bid and report transport separately.
- Run matched warm and cold trials in alternating order on isolated hardware. Repeat noisy runs. Use a held-out set spanning different days, fee regimes and order conflicts. Separate tuning from evaluation.
- Independently replay each scored payload against its parent and verify execution outputs, payment and order constraints. Recheck fallback eligibility after cancellations and parent changes.

## Isolating the benefit of branching

First force the same sequence of candidate orderings through a sequential reference and a branching executor. Compare outputs exactly. Vary shared prefix length, suffix size, number of branches and how late the new order arrives. Include a zero-overlap control. Then let each builder choose its own search strategy on the same timed stream.

Compare four configurations where available.

1. Pinned rbuilder with its own caching enabled.
2. Sequential Ethrex with no shared execution checkpoints.
3. Ethrex with in-memory branches sharing a parent and transaction prefix.
4. The same branching executor with incremental Merkle reuse during finalization.

Record p50, p95 and p99 for time to first valid block, late order to improved payload, branch creation, first branch write and finalization. Also record CPU time, bytes copied, peak RSS, read I/O, prefix hit rate, transactions re-executed and valid candidates completed. Count distinct candidates so replaying duplicates cannot inflate throughput.

## Decision rule

Before the held-out run, set a minimum economically meaningful uplift and tolerances for misses and resource use. Require a paired confidence interval for mean uplift whose lower bound exceeds that threshold, with no invalid submissions or unacceptable deadline regressions. Resample contiguous slot windows to account for correlated observations. Show how much of the result comes from the largest slots.

A replay demonstrates builder quality on matched inputs. Live auction performance also depends on access to order flow, bid policy, relay coverage and network delay. Report actual winning bids, landed blocks per eligible slot and net builder profit separately. Never infer live market share from a faster replay.

## Baseline references

- [rbuilder backtesting](https://github.com/flashbots/rbuilder#backtesting)
- [Parallel builder simulation cache](https://github.com/flashbots/rbuilder/blob/develop/crates/rbuilder/src/building/builders/parallel_builder/simulation_cache.rs)
- [Parallel builder result assembly](https://github.com/flashbots/rbuilder/blob/develop/crates/rbuilder/src/building/builders/parallel_builder/block_building_result_assembler.rs)
- [Who Wins Ethereum Block Building Auctions and Why?](https://rig.ethereum.org/paper/who-wins-ethereum-block-building-auctions-and-why)
