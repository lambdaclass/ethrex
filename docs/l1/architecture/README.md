# L1 Architecture

This section covers the internal architecture of ethrex as an Ethereum L1 execution client. It explains how the different components interact, how blocks flow through the system, and the design decisions behind the implementation.

- [System Overview](./overview.md) - High-level architecture and component interactions
- [Block Execution Pipeline](./block_execution.md) - How blocks are validated and executed
- [Mempool](./mempool.md) - Pending-transaction pool, admission validation, RBF, and P2P propagation
- [Sync State Machine](./sync_state_machine.md) - Full sync and snap sync algorithms
- [Crate Map](./crate_map.md) - Overview of all crates and their responsibilities
- [Downloading clone snapshots](./clone_download.md) - Trust model and design for bootstrapping from an untrusted snapshot host
- [How a node chooses its first sync](./sync_auto.md) - What `--syncmode auto` decides, on what grounds, and what happens after failures
