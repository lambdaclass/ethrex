# ethrex-builder

Checkpoints of LEVM state, for running several transaction orderings from a shared prefix. `workload` makes the synthetic blocks that the tests and benchmarks use. Shanghai rules, trusted senders, everything in memory.

It is a research library for **offline** work. It does not sign, bid, or build live blocks, and the ethrex node does not use it. The program that rebuilds mainnet blocks and compares orderings is in [`tooling/lab/builder`](../../tooling/lab/builder).
