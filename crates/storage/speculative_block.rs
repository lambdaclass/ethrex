//! Undoes a block whose state is committed but that never became canonical.

use crate::{Store, error::StoreError};
use ethrex_common::{H256, types::BlockHeader};
use tracing::error;

/// A block whose state is the head of the state database, until it is canonical.
///
/// On inline-Merkle storage the next block can only extend that head, so a block whose
/// publication fails has to be taken back or no other one can be produced. Call
/// [`Self::roll_back`] on an error, to get to know if that fails too. Dropping it does the same,
/// for a publication that is cancelled, and logs the error.
pub struct SpeculativeBlock {
    store: Store,
    generation_before: u64,
    number: u64,
    hash: H256,
    state_root: H256,
    is_settled: bool,
}

impl SpeculativeBlock {
    /// `generation_before` is the store's generation from before the block was committed.
    pub(crate) fn new(store: &Store, generation_before: u64, header: &BlockHeader) -> Self {
        Self {
            store: store.clone(),
            generation_before,
            number: header.number,
            hash: header.hash(),
            state_root: header.state_root,
            is_settled: false,
        }
    }

    /// The block is canonical: there is nothing to undo.
    pub(crate) fn published(mut self) {
        self.is_settled = true;
    }

    /// Takes the block back, unless it became canonical in spite of the error.
    pub(crate) fn roll_back(mut self) -> Result<(), StoreError> {
        self.is_settled = true;
        self.take_back()
            .inspect_err(|_| self.store.require_l2_recovery())
    }

    fn take_back(&self) -> Result<(), StoreError> {
        if self.store.l2_recovery_required() {
            return Err(StoreError::Custom(
                "journal outcome unknown, reopen before rollback".into(),
            ));
        }
        if !self.store.is_inline_merkle_v2() {
            return Ok(());
        }
        // Forkchoice updates take this lock, so one that outlives a cancelled publication is
        // either done or finds the block gone.
        let _branch_guard = self.store.lock_v2_branch_mutation()?;
        // If this can't be told, the block has to stay: it may be canonical.
        if self.store.get_canonical_block_hash_sync(self.number)? == Some(self.hash) {
            return Ok(());
        }
        // The state database was replaced, and the block went with the old one.
        if self.store.inline_merkle_v2_generation() != self.generation_before {
            return Ok(());
        }
        self.store
            .rollback_inline_merkle_v2_if_head(self.number, self.hash, self.state_root)
            .map(drop)
    }
}

impl Drop for SpeculativeBlock {
    fn drop(&mut self) {
        if self.is_settled {
            return;
        }
        if let Err(err) = self.take_back() {
            self.store.require_l2_recovery();
            error!(
                "Can't take back block {} ({:#x}), which was not published. No other block can be produced until the node restarts: {err}",
                self.number, self.hash
            );
        }
    }
}
