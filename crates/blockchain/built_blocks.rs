//! Hands the blocks that the node builds for its validator to one follower inside the node.
//!
//! What is in such a block is nobody else's business until it is proposed. So there is one
//! follower at most, which the node picks when it starts, and nothing here is served outside.
//!
//! The builder never waits for the work of the follower: it leaves the latest block and goes on.
//! They share no lock but those inside a cancellation token and a notification, which are held
//! for a few instructions. A block that was not picked up by then is dropped. That is
//! on purpose: only the latest block can still be proposed, so with several builds going on, or
//! a follower that is behind, the others are not worth the work.

use crate::payload::PayloadBuildResult;
use arc_swap::ArcSwapOption;
use std::{
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// A block that the node has built, and may still propose.
#[derive(Debug)]
pub struct BuiltBlock {
    pub result: Arc<PayloadBuildResult>,
    number: u64,
    newest: Arc<AtomicU64>,
    /// Cancelled when the consensus client takes the block, or its build ends otherwise.
    ended: CancellationToken,
    /// The end of its slot.
    until: Instant,
}

impl BuiltBlock {
    /// Whether this is still the latest block and its build is still going on.
    pub fn is_current(&self) -> bool {
        self.newest.load(Ordering::Acquire) == self.number
            && !self.ended.is_cancelled()
            && Instant::now() < self.until
    }

    /// Waits until its build has ended. A later block does not count.
    pub async fn ended(&self) {
        tokio::select! {
            () = self.ended.cancelled() => {}
            () = tokio::time::sleep_until(self.until) => {}
        }
    }
}

#[derive(Debug, Default)]
struct Slot {
    latest: ArcSwapOption<BuiltBlock>,
    ready: Notify,
    newest: Arc<AtomicU64>,
}

/// The builder's end. Costs one atomic load per block while nobody follows.
#[derive(Debug)]
pub(crate) struct BuiltBlocks {
    slot: OnceLock<Weak<Slot>>,
    /// Held by the follower while it reads the store.
    work: Arc<Semaphore>,
}

impl Default for BuiltBlocks {
    fn default() -> Self {
        Self {
            slot: OnceLock::new(),
            work: Arc::new(Semaphore::new(1)),
        }
    }
}

impl BuiltBlocks {
    /// `None` if somebody has asked before.
    pub(crate) fn follow(&self) -> Option<BuiltBlockFeed> {
        let slot = Arc::default();
        self.slot.set(Arc::downgrade(&slot)).ok()?;
        Some(BuiltBlockFeed {
            slot,
            work: Arc::clone(&self.work),
        })
    }

    /// Leaves a block for the follower. Call it under the lock that decides which block comes
    /// last. It never waits.
    ///
    /// Gives back the block that nobody picked up, if any. It can be large, so let go of it with
    /// no lock held.
    #[must_use]
    pub(crate) fn publish(
        &self,
        result: &Arc<PayloadBuildResult>,
        ended: &CancellationToken,
        until: Instant,
    ) -> Option<Arc<BuiltBlock>> {
        let slot = self.slot.get()?.upgrade()?;
        // Its slot is over, so it must not take the place of one that can still be proposed.
        if Instant::now() >= until {
            return None;
        }
        let number = slot.newest.fetch_add(1, Ordering::AcqRel) + 1;
        let missed = slot.latest.swap(Some(Arc::new(BuiltBlock {
            result: Arc::clone(result),
            number,
            newest: Arc::clone(&slot.newest),
            ended: ended.clone(),
            until,
        })));
        slot.ready.notify_one();
        missed
    }

    /// Waits for what the follower is doing now, and lets it start nothing more. Whether it was
    /// done in time.
    pub(crate) async fn drain(&self, timeout: Duration) -> bool {
        let done = tokio::time::timeout(timeout, self.work.acquire()).await;
        self.work.close();
        match done {
            Ok(Ok(_)) => true,
            // Closed by an earlier call, which can have given up.
            Ok(Err(_)) => self.work.available_permits() > 0,
            Err(_) => false,
        }
    }
}

/// The follower's end.
#[derive(Debug)]
pub struct BuiltBlockFeed {
    slot: Arc<Slot>,
    work: Arc<Semaphore>,
}

impl BuiltBlockFeed {
    /// The latest block not seen yet, once there is one. Nothing is lost if this is cancelled.
    pub async fn next(&mut self) -> Arc<BuiltBlock> {
        loop {
            if let Some(block) = self.slot.latest.swap(None) {
                return block;
            }
            self.slot.ready.notified().await;
        }
    }

    /// To be held by a thread for as long as it reads the store, so that the node does not close
    /// the store meanwhile. `None` once the node shuts down.
    pub async fn begin_work(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.work).acquire_owned().await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::{
        U256,
        types::{BlobsBundle, Block, BlockBody, BlockHeader},
    };

    fn block(number: u64) -> Arc<PayloadBuildResult> {
        let header = BlockHeader {
            number,
            ..Default::default()
        };
        Arc::new(PayloadBuildResult {
            blobs_bundle: BlobsBundle::default(),
            block_value: U256::zero(),
            receipts: Vec::new(),
            requests: Vec::new(),
            account_updates: Vec::new(),
            payload: Block::new(header, BlockBody::default()),
            block_access_list: None,
        })
    }

    fn number(block: &Arc<BuiltBlock>) -> u64 {
        block.result.payload.header.number
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[tokio::test]
    async fn the_builder_does_not_wait_and_the_follower_gets_the_latest() {
        let blocks = BuiltBlocks::default();
        let build = CancellationToken::new();
        // Nobody follows yet.
        assert!(blocks.publish(&block(1), &build, later()).is_none());
        let mut feed = blocks.follow().unwrap();
        assert!(blocks.publish(&block(2), &build, later()).is_none());
        let missed = blocks.publish(&block(3), &build, later()).unwrap();
        assert_eq!(number(&missed), 2);
        assert!(!missed.is_current());
        assert_eq!(number(&feed.next().await), 3);
        // Giving up on waiting loses nothing.
        let nothing = tokio::time::timeout(Duration::from_millis(20), feed.next());
        assert!(nothing.await.is_err());
        assert!(blocks.publish(&block(4), &build, later()).is_none());
        assert_eq!(number(&feed.next().await), 4);
    }

    #[tokio::test]
    async fn a_block_is_current_until_a_later_one_or_the_end_of_its_build() {
        let blocks = BuiltBlocks::default();
        let mut feed = blocks.follow().unwrap();
        let build = CancellationToken::new();
        let _ = blocks.publish(&block(1), &build, later());
        let first = feed.next().await;
        assert!(first.is_current());
        let _ = blocks.publish(&block(2), &build, later());
        assert!(!first.is_current(), "even before the next is picked up");
        let second = feed.next().await;
        assert!(second.is_current());
        assert!(blocks.publish(&block(9), &build, Instant::now()).is_none());
        assert!(second.is_current(), "what comes too late changes nothing");
        build.cancel();
        assert!(!second.is_current());
        second.ended().await;

        let soon = Instant::now() + Duration::from_millis(20);
        let _ = blocks.publish(&block(3), &CancellationToken::new(), soon);
        let third = feed.next().await;
        third.ended().await;
        assert!(!third.is_current(), "its slot is over");
    }

    #[test]
    fn there_is_one_follower_and_nothing_is_kept_without_it() {
        let blocks = BuiltBlocks::default();
        let feed = blocks.follow().unwrap();
        assert!(blocks.follow().is_none());
        drop(feed);
        let last = block(1);
        let build = CancellationToken::new();
        assert!(blocks.publish(&last, &build, Instant::now()).is_none());
        assert_eq!(Arc::strong_count(&last), 1);
        assert!(blocks.follow().is_none(), "not even after it is gone");
    }

    #[tokio::test]
    async fn the_node_waits_for_the_work_of_the_follower_before_it_ends() {
        let moment = Duration::from_millis(20);
        let blocks = BuiltBlocks::default();
        let feed = blocks.follow().unwrap();
        let work = feed.begin_work().await.unwrap();
        assert!(!blocks.drain(moment).await, "it is still at work");
        assert!(
            !blocks.drain(moment).await,
            "and asking again changes nothing"
        );
        assert!(feed.begin_work().await.is_none(), "and may start no more");
        drop(work);
        assert!(blocks.drain(moment).await);

        let blocks = BuiltBlocks::default();
        let feed = blocks.follow().unwrap();
        let work = feed.begin_work().await.unwrap();
        let (drained, ()) = tokio::join!(blocks.drain(1_000 * moment), async {
            tokio::time::sleep(moment).await;
            drop(work);
        });
        assert!(drained);
        assert!(feed.begin_work().await.is_none());
        // With no follower there is nothing to wait for.
        assert!(BuiltBlocks::default().drain(moment).await);
    }
}
