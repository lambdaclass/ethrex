//! Quotes on the block that the node is building.
//!
//! Only for code inside the node, such as a block builder. They tell what is in a block before
//! anybody has proposed it, so no RPC method or subscription may answer from them, and nothing
//! here writes about them to the logs. That is why they are not part of [`QuoteEngine`], which
//! the RPC server has.

use crate::{Ahead, AheadError, QuoteEngine, Snapshot};
use arc_swap::ArcSwapOption;
use ethrex_blockchain::built_blocks::{BuiltBlock, BuiltBlockFeed};
use ethrex_common::H256;
use std::sync::{Arc, atomic::Ordering};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{Dispatch, dispatcher, warn};

/// The pools after a block that the node has built.
pub struct Building {
    /// The hash of that block, not of the one it is built on.
    pub block: H256,
    /// Routes and swaps can be asked of it as of any other. See [`QuoteEngine::swap_after`].
    pub ahead: Arc<Ahead>,
    /// Whether those known by trying swaps, and that the block touched, have been tried again.
    tried: bool,
    built: Arc<BuiltBlock>,
    /// The confirmed pools it started from.
    base: Arc<Snapshot>,
    /// Tells the follower to stop.
    stop: CancellationToken,
}

impl Building {
    /// Whether all pools are there. Quotes come first without those that are known by trying swaps
    /// and that the block touched, and again once they have been tried. The confirmed pools it
    /// started from can lack some for a moment too, and this tells as soon as they do not.
    pub fn complete(&self) -> bool {
        self.tried && self.base.complete()
    }
}

/// Follows the blocks that the node builds. It works on a thread of its own, after the builder
/// has let go of the block, so building never waits for it.
pub struct BuildingQuotes {
    engine: Arc<QuoteEngine>,
    latest: ArcSwapOption<Building>,
}

/// Leaves no quotes behind when the follower ends, however it does.
struct Forget<'a>(&'a BuildingQuotes);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.latest.store(None);
    }
}

impl BuildingQuotes {
    pub fn new(engine: Arc<QuoteEngine>) -> Self {
        engine.followed.store(true, Ordering::Relaxed);
        Self {
            engine,
            latest: ArcSwapOption::empty(),
        }
    }

    /// The pools after the latest block that the node has built and may still propose. `None`
    /// from when there is a later block, or later confirmed pools, until those are worked out,
    /// and once the consensus client has taken the block or its slot is over.
    pub fn latest(&self) -> Option<Arc<Building>> {
        // The snapshot is read last. Read first, it could be an old one that still fits.
        let building = self.latest.load_full()?;
        let base = self.engine.snapshot()?;
        let holds = building.built.is_current()
            && !building.stop.is_cancelled()
            && Arc::ptr_eq(&building.base, &base);
        holds.then_some(building)
    }

    /// The same quotes with all pools, if they are still wanted by then.
    fn with_all_pools(&self, building: &Building) -> Option<Building> {
        let wanted = || {
            let base = self.engine.snapshot();
            building.built.is_current()
                && !building.stop.is_cancelled()
                && base.is_some_and(|base| Arc::ptr_eq(&base, &building.base))
        };
        let ahead = self
            .engine
            .try_lost(&building.base, &building.ahead, wanted);
        // Without them there is what there was.
        let ahead = ahead.ok().flatten()?;
        Some(Building {
            block: building.block,
            ahead: Arc::new(ahead),
            tried: true,
            built: Arc::clone(&building.built),
            base: Arc::clone(&building.base),
            stop: building.stop.clone(),
        })
    }

    /// Follows the builder until cancelled.
    pub async fn run(self: Arc<Self>, mut blocks: BuiltBlockFeed, cancel: CancellationToken) {
        let _forget = Forget(&self);
        let mut changes = self.engine.changes();
        // Kept while its build lasts. The first block often comes before the engine has the
        // pools of its parent, and those can change once more when it has found them all.
        let mut built: Option<Arc<BuiltBlock>> = None;
        // The snapshot that the quotes for `built` started from.
        let mut done: Option<Arc<Snapshot>> = None;
        // The same quotes with the pools that take longer. Dropped when there is something newer:
        // the work ends by itself then.
        let mut rest: Option<JoinHandle<Option<Building>>> = None;
        loop {
            let ended = async {
                match &built {
                    Some(built) => built.ended().await,
                    None => std::future::pending().await,
                }
            };
            let tried = async {
                match &mut rest {
                    Some(rest) => rest.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = cancel.cancelled() => return,
                tried = tried => {
                    rest = None;
                    match tried {
                        Ok(Some(all)) if self.latest().is_some_and(|b| b.block == all.block) => {
                            self.latest.store(Some(Arc::new(all)));
                        }
                        Ok(_) => {}
                        Err(_) => warn!("Quoting inside the node failed unexpectedly"),
                    }
                    continue;
                }
                block = blocks.next() => (built, done) = (Some(block), None),
                changed = changes.changed() => if changed.is_err() { return },
                () = ended => built = None,
            }
            let Some(block) = built.as_ref().filter(|block| block.is_current()) else {
                // Do not hold on to a large block that is of no use any more.
                (built, done, rest) = (None, None, None);
                self.latest.store(None);
                continue;
            };
            let Some(base) = self.engine.snapshot() else {
                continue;
            };
            let on_base = block.result.payload.header.parent_hash == base.hash;
            if !on_base || done.as_ref().is_some_and(|done| Arc::ptr_eq(done, &base)) {
                continue;
            }
            let Some(work) = blocks.begin_work().await else {
                return;
            };
            let (engine, block) = (Arc::clone(&self.engine), Arc::clone(block));
            let stop = cancel.clone();
            let quoted = tokio::task::spawn_blocking(move || {
                let _work = work;
                if stop.is_cancelled() || !block.is_current() {
                    return Ok(None);
                }
                let (base, ahead) = engine.ahead_of_block(&block.result)?;
                Ok::<_, AheadError>(Some(Building {
                    tried: ahead.lost.is_empty(),
                    block: block.result.payload.header.hash(),
                    ahead: Arc::new(ahead),
                    built: block,
                    base,
                    stop,
                }))
            });
            match quoted.await {
                Ok(_) if cancel.is_cancelled() => return,
                Ok(Ok(Some(building))) => {
                    done = Some(Arc::clone(&building.base));
                    let building = Arc::new(building);
                    self.latest.store(Some(Arc::clone(&building)));
                    rest = None;
                    if !building.tried
                        && let Some(work) = blocks.begin_work().await
                    {
                        let quotes = Arc::clone(&self);
                        rest = Some(tokio::task::spawn_blocking(move || {
                            let _work = work;
                            quotes.with_all_pools(&building)
                        }));
                    }
                }
                // The next block or the next change tries again.
                Ok(Ok(None) | Err(_)) => {}
                // Says nothing of the block, not even why.
                Err(_) => warn!("Quoting inside the node failed unexpectedly"),
            }
        }
    }
}

/// Runs something without a word in the logs, whatever it calls. For work on a block that nobody
/// has proposed: a warning about a pool would tell what the block does to it.
pub(crate) fn quietly<T>(work: impl FnOnce() -> T) -> T {
    dispatcher::with_default(&Dispatch::none(), work)
}
