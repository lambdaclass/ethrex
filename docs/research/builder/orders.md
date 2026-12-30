# Replaying orders

Use the [quickstart](../../../tooling/lab/builder/README.md#quickstart) to build `ethrex-builder`. An order is one transaction or an ordered, atomic bundle. Every transaction must be present in the selected signed block fixture. Store private traces and generated requests outside Git.

## Trace format

This example offers the first transaction of the bundled block and cancels it eight milliseconds later. Times are Unix milliseconds. An order arriving before `start_ms` is already visible when replay starts.

```json
{
  "block": 25087668,
  "parent": "0x9d82d2f4d5e5fa8f9a070a510317baa199af615e3174ca4c1ba3b56f2f59021a",
  "start_ms": 1770000000000,
  "events": [
    {
      "id": "offer",
      "at_ms": 1770000000000,
      "txs": ["0x2b1943ab01e9bfec282cfb0991d24d3dcde6deef1f98bb572893131d6bd1a481"],
      "allow_reverts": false
    },
    {"id": "offer", "at_ms": 1770000000008, "txs": []}
  ]
}
```

Events must be in nondecreasing timestamp order. Use the same ID to replace a previous offer. Empty `txs` cancels it. A candidate referencing an old revision loses eligibility, even if a later revision offers identical transactions. A disallowed revert discards the entire order. Setting `allow_reverts` to true permits reverted transactions throughout that order. It never waives nonce or gas checks.

## Commands

Run `"$bin" orders MODE TRACE.json [OUTPUT.json]` for a timed policy. Each policy retains earlier verified candidates while working on a challenger. The optional output is the best eligible request at 100 ms. The process can finish later because an operation already running at the deadline is allowed to complete. No late result receives credit.

| Mode | Search |
| --- | --- |
| `early` | Builds an empty fallback, then a small paying candidate, alongside a full search. Recommended starting point. |
| `parallel` | Builds an empty fallback concurrently with tip and arrival order. |
| `search` | Finishes the empty fallback before tip and arrival order. |
| `longer` | Prefers longer bundles when maximum tips tie, then tries tip and arrival order. |
| `conflict` | Searches conflicts first, then tries the three greedy policies. |
| `conflict-late` | Tries the three greedy policies before searching conflicts. |

Run `"$bin" orders compare TRACE.json [visible_us]` for a deterministic policy comparison. The optional number selects the order snapshot in microseconds after the start, defaulting to 100,000. It does not bound computation time. The output includes signed balance changes, indices, order revisions and payload digests.

For full examples see [public first sightings](results/orders/README.md), [reconstructed bundles](results/conflicts/README.md) and [paired selection against rbuilder](results/early/README.md#order-selection-against-rbuilder).
