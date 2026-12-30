# rbuilder benchmark dependency

[Flashbots rbuilder](https://github.com/flashbots/rbuilder/blob/6037fa728b13bf1806e16fff2586414216f6b8fa/crates/rbuilder/src/building/builders/parallel_builder/simulation_cache.rs) at commit `6037fa728b13bf1806e16fff2586414216f6b8fa`, included under the [MIT license](LICENSE-MIT).

The production portion of `simulation_cache.rs` is included verbatim except for the import of `OrderId`. Its upstream test module is omitted. The benchmark declares the two variants and derives the same equality and hashing as [rbuilder-primitives](https://github.com/flashbots/rbuilder/blob/6037fa728b13bf1806e16fff2586414216f6b8fa/crates/rbuilder-primitives/src/lib.rs#L1053). Only transaction hashes are used as order IDs.

The cache stores REVM 38.0.0 bundle state. See Cargo.lock for the resolved dependencies. The benchmark supplies its own witness reader and execution loop. Flashbots' conflict resolver, search algorithms, bidding and relay code are outside the experiment.
