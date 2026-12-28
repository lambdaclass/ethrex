# Block builder research

Notes and measurements on how much value fits into a valid block before a deadline. Everything here was measured **offline**, on saved blocks. Nothing here sends bids to relays or builds live blocks.

- [Execution experiments](experiments.md) and [order traces and search modes](orders.md): how to run them.
- [Benchmark protocol](BENCHMARKS.md): what counts as a fair comparison.
- [Results](results/README.md), with the raw data of each.
- [Roadmap](ROADMAP.md) and [changelog](CHANGELOG.md).

The code is in [`tooling/lab/builder`](../../../tooling/lab/builder) and [`crates/builder`](../../../crates/builder).

It came from [lambdaclass/ethrex-builder](https://github.com/lambdaclass/ethrex-builder) at commit `aae0e9eb5b7a054ae485f1ea1d71adbefb1b22f5`, where the history is. The pages under `results/` were measured there, with ethrex at `aff30915be23fee314a3f3f86116e75c96095f68`. Their commands are for a checkout of that repository, and the numbers have not been measured again here. To check the saved data, run `python3 docs/research/builder/results/<name>/summarize.py`.
