//! Quotes on the block that the node is building.
//!
//! Only for code inside the node, such as a block builder. They tell what is in a block before
//! anybody has proposed it, so no RPC method or subscription may answer from them. That is why
//! they are not part of [`QuoteEngine`], which the RPC server has.

use crate::{Ahead, AheadError, QuoteEngine, Snapshot};
use arc_swap::ArcSwapOption;
use ethrex_blockchain::{built_blocks::BuiltBlockFeed, payload::PayloadBuildResult};
use ethrex_common::H256;
use std::{sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

/// The pools after a block that the node has built.
pub struct Building {
    /// The hash of that block, not of the one it is built on.
    pub block: H256,
    /// Routes and swaps can be asked of it as of any other. See [`QuoteEngine::swap_after`].
    pub ahead: Arc<Ahead>,
}

/// Follows the blocks that the node builds. It works on a thread of its own, after the builder
/// has let go of the block, so building never waits for it.
pub struct BuildingQuotes {
    engine: Arc<QuoteEngine>,
    latest: ArcSwapOption<Building>,
}

impl BuildingQuotes {
    pub fn new(engine: Arc<QuoteEngine>) -> Self {
        Self {
            engine,
            latest: ArcSwapOption::empty(),
        }
    }

    /// The pools after the latest block built on the engine's snapshot. `None` if the node is
    /// building none, or its quotes are not ready.
    pub fn latest(&self) -> Option<Arc<Building>> {
        let head = self.engine.snapshot()?;
        self.latest
            .load_full()
            .filter(|building| building.ahead.snapshot.hash == head.hash)
    }

    /// Follows the builder until cancelled.
    pub async fn run(self: Arc<Self>, mut blocks: BuiltBlockFeed, cancel: CancellationToken) {
        let mut changes = self.engine.changes();
        // Kept until the head moves on. The first block often comes before the engine has the
        // pools of its parent, and those can change once more when it has found them all.
        let mut built: Option<Arc<PayloadBuildResult>> = None;
        // The snapshot that the latest quotes for `built` started from.
        let mut done: Option<Arc<Snapshot>> = None;
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                block = blocks.next() => (built, done) = (Some(block), None),
                changed = changes.changed() => if changed.is_err() { return },
            }
            let (Some(block), Some(head)) = (&built, self.engine.snapshot()) else {
                continue;
            };
            let header = &block.payload.header;
            if header.parent_hash != head.hash {
                self.latest.store(None);
                if head.number >= header.number {
                    built = None;
                }
                continue;
            }
            if done.as_ref().is_some_and(|done| Arc::ptr_eq(done, &head)) {
                continue;
            }
            let started = Instant::now();
            let (engine, block) = (Arc::clone(&self.engine), Arc::clone(block));
            let quoted = tokio::task::spawn_blocking(move || {
                let ahead = Arc::new(engine.after_block(&block)?);
                let block = block.payload.header.hash();
                Ok::<_, AheadError>(Building { block, ahead })
            });
            match quoted.await {
                Ok(Ok(building)) => {
                    debug!(
                        number = head.number + 1,
                        transactions = building.ahead.transactions,
                        took = ?started.elapsed(),
                        "Quotes follow the block being built"
                    );
                    self.latest.store(Some(Arc::new(building)));
                    done = Some(head);
                }
                // The next change tries again.
                Ok(Err(error)) => debug!(%error, "No quotes on the block being built"),
                Err(error) => warn!(%error, "Quoting on the block being built failed"),
            }
        }
    }
}
