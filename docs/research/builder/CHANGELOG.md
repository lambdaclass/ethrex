# Changelog

## Unreleased

- Added a [public quickstart](../../../tooling/lab/builder/README.md#quickstart) for signed mainnet replay. The root build uses public dependencies only. Use the [integration manifest](../../../tooling/lab/builder/integration/README.md) for the optional ethrexdb commands previously enabled by `--features branches`.
- Forked authenticated witness roots for independent construction and validation. Added the `orders early` policy to prepare a paying candidate during search.
- Added [deadline results and paired order selection](results/early/README.md) with a read-only local witness provider for pinned rbuilder.

- Replayed five landed Flashbots MEV-Share sequences against RPC prestates and checked transaction and receipt roots. Kept these public observations separate from reconstructed order tests.
- Added bounded conflict search, an equal-tip bundle preference and [paired deadline measurements](results/conflicts/README.md). Existing search modes keep their policy order.

- Pinned [ethrexdb PR #1 at 3855137](https://github.com/lambdaclass/ethrexdb/commit/3855137cdb71484ca8e44cfa0cba9948b61890c0) and added isolated Format v6 snapshot replay.
- Added authenticated execution block construction, RLP validation, REVM receipt and beneficiary checks and offline Engine request export.
- Added timestamped orders, bundle rollback, nonce conflict handling, revisions, cancellations and serial or parallel fallback scheduling.
- Compared three Flashbots builders with greedy and exact sender-prefix selection on restricted public transfers. Added shadow checks for reuse after removing a sender. See [measurements and limitations](results/orders/README.md).

- Added the optional `branches` replay mode with pinned [ethrexdb snapshot branches](https://github.com/lambdaclass/ethrexdb/pull/1). Candidate state remains private to the experiment.
- Added signed continuations, simple reordered pairs, independent projected trie rebuilds, missing-read checks and stable winner selection.
- Published [four finalization strategies on ten witnesses](results/branches/README.md), three runs and a summary script. Candidate roots represent the witness working set only.
- Added the [roadmap](ROADMAP.md) for deadline-based comparisons, research experiments and shadow operation.

## Initial prototypes

- [7bbab72](https://github.com/lambdaclass/ethrex-builder/commit/7bbab72) added compressed prefix lookup, shared parent reads and LEVM scratch reuse.
- [c847d1f](https://github.com/lambdaclass/ethrex-builder/commit/c847d1f) added signed witness replay and comparison with the rbuilder simulation cache.
- [a373565](https://github.com/lambdaclass/ethrex-builder/commit/a373565) introduced immutable LEVM checkpoints and synthetic candidate replay.
- [1a23a70](https://github.com/lambdaclass/ethrex-builder/commit/1a23a70) documented the builder design and comparison protocol.
