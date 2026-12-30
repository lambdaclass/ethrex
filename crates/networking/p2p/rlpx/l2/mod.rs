use super::p2p::Capability;

/// Peers on version 1 don't sign blocks and batches with the key of the sequencer, nor the same
/// message.
pub const SUPPORTED_BASED_CAPABILITIES: [Capability; 1] = [Capability::based(2)];
pub const PERIODIC_BLOCK_BROADCAST_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(500);
pub const PERIODIC_BATCH_BROADCAST_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(500);
pub mod block_importer;
pub mod l2_connection;
pub mod messages;
pub mod signed_queue;
pub mod signer;
