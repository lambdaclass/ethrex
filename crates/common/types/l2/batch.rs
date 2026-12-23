use crate::{
    H256,
    types::{BlobsBundle, balance_diff::BalanceDiff},
};
use serde::{Deserialize, Serialize};

/// The most blocks a batch can have. Storing a batch takes a row per block, so without a limit a
/// single one from a peer could ask for any amount of work. With a block per second, a sequencer
/// only gets to it after 36 hours without committing a batch.
pub const MAX_BLOCKS_PER_BATCH: u64 = 1 << 17;

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Batch {
    pub number: u64,
    pub first_block: u64,
    pub last_block: u64,
    /// Hash of the batch's last block, which tells its blocks apart from others with the same
    /// numbers. `None` if it isn't known: peers don't send it, and older versions didn't store it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_block_hash: Option<H256>,
    pub state_root: H256,
    pub l1_in_messages_rolling_hash: H256,
    pub l2_in_message_rolling_hashes: Vec<(u64, H256)>,
    pub l1_out_message_hashes: Vec<H256>,
    pub non_privileged_transactions: u64,
    pub balance_diffs: Vec<BalanceDiff>,
    pub blobs_bundle: BlobsBundle,
    pub commit_tx: Option<H256>,
    pub verify_tx: Option<H256>,
}
