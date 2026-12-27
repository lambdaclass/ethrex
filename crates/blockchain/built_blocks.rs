//! Hands the blocks that the node builds for its validator to one follower inside the node.
//!
//! What is in such a block is nobody else's business until it is proposed. So there is one
//! follower at most, which the node picks when it starts, and nothing here is served outside.
//!
//! The builder never waits for the follower: it leaves the latest block and goes on. A block that
//! was not picked up by then is dropped.

use crate::payload::PayloadBuildResult;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use tokio::sync::Notify;

#[derive(Debug, Default)]
struct Slot {
    latest: Mutex<Option<Arc<PayloadBuildResult>>>,
    ready: Notify,
}

impl Slot {
    fn swap(&self, block: Option<Arc<PayloadBuildResult>>) -> Option<Arc<PayloadBuildResult>> {
        let mut latest = self.latest.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut *latest, block)
    }
}

/// The builder's end. Costs one atomic load per block while nobody follows.
#[derive(Debug, Default)]
pub(crate) struct BuiltBlocks(OnceLock<Weak<Slot>>);

impl BuiltBlocks {
    /// `None` if somebody has asked before.
    pub(crate) fn follow(&self) -> Option<BuiltBlockFeed> {
        let slot = Arc::default();
        self.0.set(Arc::downgrade(&slot)).ok()?;
        Some(BuiltBlockFeed(slot))
    }

    /// Gives back the block that nobody picked up, if any. It can be large, so let go of it with
    /// no lock held.
    #[must_use]
    pub(crate) fn publish(
        &self,
        block: Arc<PayloadBuildResult>,
    ) -> Option<Arc<PayloadBuildResult>> {
        let slot = self.0.get()?.upgrade()?;
        let missed = slot.swap(Some(block));
        slot.ready.notify_one();
        missed
    }
}

/// The follower's end.
#[derive(Debug)]
pub struct BuiltBlockFeed(Arc<Slot>);

impl BuiltBlockFeed {
    /// The latest block not seen yet, once there is one. Nothing is lost if this is cancelled.
    pub async fn next(&mut self) -> Arc<PayloadBuildResult> {
        loop {
            if let Some(block) = self.0.swap(None) {
                return block;
            }
            self.0.ready.notified().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::{
        U256,
        types::{BlobsBundle, Block, BlockBody, BlockHeader},
    };
    use std::time::Duration;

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

    #[tokio::test]
    async fn the_builder_does_not_wait_and_the_follower_gets_the_latest() {
        let blocks = BuiltBlocks::default();
        // Nobody follows yet.
        assert!(blocks.publish(block(1)).is_none());
        let mut feed = blocks.follow().unwrap();
        assert!(blocks.publish(block(2)).is_none());
        let missed = blocks.publish(block(3)).unwrap();
        assert_eq!(missed.payload.header.number, 2);
        assert_eq!(feed.next().await.payload.header.number, 3);
        let nothing = tokio::time::timeout(Duration::from_millis(20), feed.next());
        assert!(nothing.await.is_err());
        // Giving up on waiting loses nothing.
        assert!(blocks.publish(block(4)).is_none());
        assert_eq!(feed.next().await.payload.header.number, 4);
    }

    #[test]
    fn there_is_one_follower_and_nothing_is_kept_without_it() {
        let blocks = BuiltBlocks::default();
        let feed = blocks.follow().unwrap();
        assert!(blocks.follow().is_none());
        drop(feed);
        let last = block(1);
        assert!(blocks.publish(Arc::clone(&last)).is_none());
        assert_eq!(Arc::strong_count(&last), 1);
        assert!(blocks.follow().is_none(), "not even after it is gone");
    }
}
