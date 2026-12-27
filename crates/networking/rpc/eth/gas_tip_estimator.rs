use std::{collections::VecDeque, sync::Arc};

use arc_swap::ArcSwapOption;
use ethrex_common::{
    H256, U256,
    types::{BlockHeader, BlockNumber, MIN_GAS_TIP},
};
use ethrex_storage::Store;
use tokio::sync::Mutex;
use tracing::error;

use crate::utils::RpcErr;

// TODO: Maybe these constants should be some kind of config.
/// How many transactions to take as a price sample from a block.
const TXS_SAMPLE_SIZE: usize = 3;
/// How many blocks we'll go back to calculate the estimate.
const BLOCK_RANGE_LOWER_BOUND_DEC: u64 = 20;

/// Performs gas tip estimations and keeps the latest one for the following calls.
///
/// The estimate for the current head is read without a lock, so polling `eth_gasPrice` or
/// `eth_maxPriorityFeePerGas` costs no database read and waits on no one. When the head
/// moves, one caller refreshes the estimate while the others wait for it; the refresh
/// samples only the blocks it has not sampled yet, one per new head on a chain that
/// follows its tip, rather than all the blocks in the range again.
///
/// Clones share the same state. The RPC handlers reach it through the context's mutex
/// with [`estimate_gas_tip`], which holds that mutex only to take a handle.
#[derive(Debug, Clone)]
pub struct GasTipEstimator {
    shared: Arc<SharedGasTip>,
}

#[derive(Debug)]
struct SharedGasTip {
    /// The latest estimate and the head it was computed at.
    latest: ArcSwapOption<CachedGasTip>,
    /// The per-block samples behind the latest estimate. Held while refreshing.
    samples: Mutex<SampledBlocks>,
}

/// The context's gas tip estimate. The mutex around the estimator is held only to take a
/// handle to its shared state, never while the store is read.
pub(crate) async fn estimate_gas_tip(
    estimator: &tokio::sync::Mutex<GasTipEstimator>,
    storage: &Store,
    min_tip_wei: u64,
) -> Result<U256, RpcErr> {
    let shared = match estimator.try_lock() {
        Ok(estimator) => estimator.shared.clone(),
        Err(_) => estimator.lock().await.shared.clone(),
    };
    shared.estimate(storage, min_tip_wei).await
}

#[derive(Debug)]
struct CachedGasTip {
    block_hash: H256,
    /// The estimate before the `--mempool.min-tip` floor, so a later change of the floor
    /// is reflected without waiting for a new block.
    tip: U256,
}

#[derive(Debug)]
struct SampledBlocks {
    /// Oldest first; on a chain walked by parent hash, each block is the parent of the
    /// next one.
    blocks: VecDeque<BlockSample>,
    /// The latest estimate, used when the sampled blocks have no transactions.
    last_tip: U256,
}

#[derive(Debug)]
struct BlockSample {
    number: BlockNumber,
    hash: H256,
    parent_hash: H256,
    /// The block's lowest effective tips, at most [`TXS_SAMPLE_SIZE`].
    tips: Vec<U256>,
}

impl GasTipEstimator {
    // Creates a new GasTipEstimator with default tip
    pub fn new() -> GasTipEstimator {
        Self {
            shared: Arc::new(SharedGasTip {
                latest: ArcSwapOption::empty(),
                samples: Mutex::new(SampledBlocks {
                    blocks: VecDeque::new(),
                    last_tip: U256::from(MIN_GAS_TIP),
                }),
            }),
        }
    }

    // The following comment is taken from the implementation of gas_price and is still valid, the logic was just moved here.

    // Disclaimer:
    // This estimation is somewhat based on how currently go-ethereum does it.
    // Reference: https://github.com/ethereum/go-ethereum/blob/368e16f39d6c7e5cce72a92ec289adbfbaed4854/eth/gasprice/gasprice.go#L153
    // Although it will (probably) not yield the same result.
    // The idea here is to:
    // - Take the last 20 blocks (100% arbitrary, this could be more or less blocks)
    // - For each block, take the 3 txs with the lowest gas price (100% arbitrary)
    // - Join every fetched tx into a single vec and sort it.
    // - Return the one in the middle (what is also known as the 'median sample')
    // The intuition here is that we're sampling already accepted transactions,
    // fetched from recent blocks, so they should be real, representative values.
    // This specific implementation probably is not the best way to do this
    // but it works for now for a simple estimation, in the future
    // we can look into more sophisticated estimation methods, if needed.
    /// Estimate Gas Price based on already accepted transactions,
    /// as per the spec, this will be returned in wei.
    /// `min_tip_wei` is the node's mempool admission floor
    /// (`--mempool.min-tip`). The estimate is clamped up to it so this RPC can
    /// never suggest a tip our own admission would then reject: the samples are
    /// historical effective tips, which can sit below the floor on a quiet
    /// chain, right after an operator raises the floor, or via the empty-block
    /// fallback to `last_tip`.
    pub async fn estimate_gas_tip(
        &self,
        storage: &Store,
        min_tip_wei: u64,
    ) -> Result<U256, RpcErr> {
        self.shared.estimate(storage, min_tip_wei).await
    }
}

impl SharedGasTip {
    async fn estimate(&self, storage: &Store, min_tip_wei: u64) -> Result<U256, RpcErr> {
        let min_tip = U256::from(min_tip_wei);
        let head = storage.try_get_latest_block_header()?;
        let head_hash = head.hash();
        if let Some(tip) = self.cached_tip(head_hash) {
            return Ok(tip.max(min_tip));
        }
        let mut samples = self.samples.lock().await;
        // The head may have moved while this caller waited for the lock. Refreshing for the
        // head read before the wait could store an estimate for an older head over the one
        // another caller just stored for the newer head.
        let head = storage.try_get_latest_block_header()?;
        let head_hash = head.hash();
        // Another caller may have refreshed it while this one waited.
        if let Some(tip) = self.cached_tip(head_hash) {
            return Ok(tip.max(min_tip));
        }
        let tip = samples.refresh(storage, &head).await?;
        self.latest.store(Some(Arc::new(CachedGasTip {
            block_hash: head_hash,
            tip,
        })));
        Ok(tip.max(min_tip))
    }

    fn cached_tip(&self, head_hash: H256) -> Option<U256> {
        self.latest
            .load()
            .as_deref()
            .filter(|cached| cached.block_hash == head_hash)
            .map(|cached| cached.tip)
    }
}

impl SampledBlocks {
    /// Brings the samples up to `head` and returns the new estimate. Walks back from the
    /// head by parent hash until it reaches a block already sampled, so after a reorg the
    /// replaced blocks are sampled again and the ones it kept are reused.
    async fn refresh(&mut self, storage: &Store, head: &BlockHeader) -> Result<U256, RpcErr> {
        let lowest = head.number.saturating_sub(BLOCK_RANGE_LOWER_BOUND_DEC);
        let mut fresh = Vec::new();
        let mut header = head.clone();
        let reused = loop {
            let hash = header.hash();
            if let Some(index) = self.blocks.iter().position(|block| block.hash == hash) {
                break index + 1;
            }
            let body = storage.get_block_body_by_hash(hash).await?;
            fresh.push(BlockSample::new(
                &header,
                hash,
                body.map(|body| body.transactions),
            )?);
            if header.number <= lowest {
                break 0;
            }
            match storage.get_block_header_by_hash(header.parent_hash)? {
                Some(parent) if parent.number.checked_add(1) == Some(header.number) => {
                    header = parent;
                }
                // Not a chain linked by parent hash: sample the range by number instead.
                _ => return self.resample_by_number(storage, lowest, head.number).await,
            }
        };
        self.blocks.truncate(reused);
        self.blocks.retain(|block| block.number >= lowest);
        self.blocks.extend(fresh.into_iter().rev());
        // A head lower than the last one (a reorg to a shorter chain) reaches further back
        // than the samples kept: sample the older blocks it needs too.
        while let Some(oldest) = self.blocks.front()
            && oldest.number > lowest
        {
            let (number, parent_hash) = (oldest.number, oldest.parent_hash);
            match storage.get_block_header_by_hash(parent_hash)? {
                Some(parent) if parent.number.checked_add(1) == Some(number) => {
                    let body = storage.get_block_body_by_hash(parent_hash).await?;
                    self.blocks.push_front(BlockSample::new(
                        &parent,
                        parent_hash,
                        body.map(|body| body.transactions),
                    )?);
                }
                _ => return self.resample_by_number(storage, lowest, head.number).await,
            }
        }
        Ok(self.estimate())
    }

    /// Samples every canonical block from `lowest` to `latest` by number.
    async fn resample_by_number(
        &mut self,
        storage: &Store,
        lowest: BlockNumber,
        latest: BlockNumber,
    ) -> Result<U256, RpcErr> {
        let mut blocks = VecDeque::new();
        for number in lowest..=latest {
            let body = storage.get_block_body(number).await?;
            let header = storage.get_block_header(number).ok().flatten();
            let hash = header.as_ref().map(BlockHeader::hash).unwrap_or_default();
            let parent_hash = header
                .as_ref()
                .map(|header| header.parent_hash)
                .unwrap_or_default();
            let base_fee = header.and_then(|header| header.base_fee_per_gas);
            blocks.push_back(BlockSample::from_transactions(
                number,
                hash,
                parent_hash,
                base_fee,
                body.map(|body| body.transactions),
            )?);
        }
        self.blocks = blocks;
        Ok(self.estimate())
    }

    /// The median of the sampled tips, or the previous estimate when there are none.
    fn estimate(&mut self) -> U256 {
        let mut results: Vec<U256> = self
            .blocks
            .iter()
            .flat_map(|block| block.tips.iter().copied())
            .collect();
        results.sort();

        // If we cannot get a median sample due to blocks being empty, use the last calculated tip
        if let Some(median) = results.get(results.len() / 2) {
            self.last_tip = *median;
        }
        self.last_tip
    }
}

impl BlockSample {
    fn new(
        header: &BlockHeader,
        hash: H256,
        transactions: Option<Vec<ethrex_common::types::Transaction>>,
    ) -> Result<Self, RpcErr> {
        Self::from_transactions(
            header.number,
            hash,
            header.parent_hash,
            header.base_fee_per_gas,
            transactions,
        )
    }

    fn from_transactions(
        number: BlockNumber,
        hash: H256,
        parent_hash: H256,
        base_fee: Option<u64>,
        transactions: Option<Vec<ethrex_common::types::Transaction>>,
    ) -> Result<Self, RpcErr> {
        let Some(transactions) = transactions else {
            error!(
                "Block body for block number {number} is missing but is below the latest known block!"
            );
            return Err(RpcErr::Internal(
                "Error calculating gas price: missing data".to_string(),
            ));
        };
        // Previously we took the gas_price, now we take the effective_gas_tip and add the base_fee in the RPC
        // call if needed.
        let mut tips = transactions
            .into_iter()
            .filter_map(|tx| tx.effective_gas_tip(base_fee))
            .collect::<Vec<U256>>();
        tips.sort();
        tips.truncate(TXS_SAMPLE_SIZE);
        Ok(Self {
            number,
            hash,
            parent_hash,
            tips,
        })
    }
}

impl Default for GasTipEstimator {
    fn default() -> Self {
        Self::new()
    }
}

// Tests for the estimate_gas_tip function.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        BASE_PRICE_IN_WEI, add_blocks_with_transactions, add_eip1559_tx_blocks, add_empty_blocks,
        add_legacy_tx_blocks, add_mixed_tx_blocks, setup_store, tx_with_tip,
    };

    #[tokio::test]
    async fn test_for_legacy_txs() {
        let storage = setup_store().await;
        add_legacy_tx_blocks(&storage, 20, 10).await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        assert_eq!(gas_tip, U256::from(BASE_PRICE_IN_WEI));
    }

    #[tokio::test]
    async fn test_for_eip1559_txs() {
        let storage = setup_store().await;
        add_eip1559_tx_blocks(&storage, 20, 10).await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        assert_eq!(gas_tip, U256::from(BASE_PRICE_IN_WEI));
    }

    #[tokio::test]
    async fn test_for_mixed_txs() {
        let storage = setup_store().await;
        add_mixed_tx_blocks(&storage, 20, 10).await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        assert_eq!(gas_tip, U256::from(BASE_PRICE_IN_WEI));
    }

    #[tokio::test]
    async fn test_for_no_blocks() {
        let storage = setup_store().await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        assert_eq!(gas_tip, U256::from(MIN_GAS_TIP));
    }

    #[tokio::test]
    async fn estimate_is_floored_at_the_mempool_min_tip() {
        // The suggestion this RPC returns must never sit below the node's own
        // admission floor, or a client following it would have its tx rejected
        // by our mempool. Samples here are far below the floor, and the
        // empty-block fallback path is exercised too.
        let storage = setup_store().await;
        add_empty_blocks(&storage, 20).await;

        const FLOOR: u64 = 1_000_000;
        let estimator = GasTipEstimator::new();
        let floored = estimator.estimate_gas_tip(&storage, FLOOR).await.unwrap();
        assert!(
            floored >= U256::from(FLOOR),
            "estimate {floored} must not be below the configured floor {FLOOR}"
        );

        // The cached value is the raw estimate, so lowering the floor on a
        // later call returns the unfloored estimate rather than a stale clamp.
        let unfloored = estimator.estimate_gas_tip(&storage, 0).await.unwrap();
        assert_eq!(
            unfloored,
            U256::from(MIN_GAS_TIP),
            "cache must hold the raw estimate, not the previously floored value"
        );
    }

    #[tokio::test]
    async fn a_median_tip_above_u64_is_kept_in_full() {
        let storage = setup_store().await;
        let two_pow_64 = U256::from(u64::MAX) + 1;
        let tips = [1, 5, 9].map(|low| tx_with_tip(two_pow_64 + low));
        add_blocks_with_transactions(&storage, 1, tips.to_vec()).await;
        let estimator = GasTipEstimator::new();
        for call in ["computed", "cached"] {
            let tip = estimator.estimate_gas_tip(&storage, 0).await.unwrap();
            assert_eq!(tip, two_pow_64 + 5, "{call}");
        }
        // Once the sampled range has no transactions, the last estimate stands, in full.
        add_empty_blocks(&storage, BLOCK_RANGE_LOWER_BOUND_DEC + 2).await;
        let tip = estimator.estimate_gas_tip(&storage, 0).await.unwrap();
        assert_eq!(tip, two_pow_64 + 5);
    }

    #[tokio::test]
    async fn test_for_empty_blocks() {
        let storage = setup_store().await;
        add_empty_blocks(&storage, 20).await;
        let gas_tip = GasTipEstimator::new()
            .estimate_gas_tip(&storage, 0)
            .await
            .unwrap();
        assert_eq!(gas_tip, U256::from(MIN_GAS_TIP));
    }

    /// A block on top of `parent` whose transactions pay `tips` over its base fee.
    async fn extend_chain(
        storage: &Store,
        parent: &BlockHeader,
        tips: &[u64],
        fork: u8,
    ) -> BlockHeader {
        use ethrex_common::types::{Block, BlockBody, LegacyTransaction, Transaction};
        const BASE_FEE: u64 = 7;
        let transactions = tips
            .iter()
            .enumerate()
            .map(|(nonce, tip)| {
                Transaction::LegacyTransaction(LegacyTransaction {
                    nonce: nonce as u64,
                    gas_price: U256::from(BASE_FEE + tip),
                    ..Default::default()
                })
            })
            .collect();
        let header = BlockHeader {
            number: parent.number + 1,
            parent_hash: parent.hash(),
            base_fee_per_gas: Some(BASE_FEE),
            extra_data: vec![fork].into(),
            ..Default::default()
        };
        storage
            .add_block(Block::new(
                header.clone(),
                BlockBody {
                    transactions,
                    ommers: Vec::new(),
                    withdrawals: None,
                },
            ))
            .await
            .unwrap();
        storage
            .forkchoice_update(vec![], header.number, header.hash(), None, None)
            .await
            .unwrap();
        header
    }

    /// Kept up to date one head at a time, and across a reorg, the estimate equals the
    /// one a new estimator computes from scratch.
    #[tokio::test]
    async fn incremental_estimate_matches_a_full_recompute() {
        let storage = setup_store().await;
        let estimator = GasTipEstimator::new();
        let mut head = (*storage.get_latest_block_header()).clone();
        let mut chain = vec![head.clone()];
        for number in 1..=30u64 {
            let tips: Vec<u64> = (0..number % 5)
                .map(|i| (number * 13 + i * 7) % 50)
                .collect();
            head = extend_chain(&storage, &head, &tips, 0).await;
            chain.push(head.clone());
            assert_eq!(
                estimator.estimate_gas_tip(&storage, 0).await.unwrap(),
                GasTipEstimator::new()
                    .estimate_gas_tip(&storage, 0)
                    .await
                    .unwrap(),
                "at block {number}"
            );
        }
        // Replace the last three blocks with others paying different tips.
        let mut fork_head = chain[27].clone();
        for tips in [[100u64, 90, 80], [5, 4, 3], [60, 61, 62]] {
            fork_head = extend_chain(&storage, &fork_head, &tips, 1).await;
            assert_eq!(
                estimator.estimate_gas_tip(&storage, 0).await.unwrap(),
                GasTipEstimator::new()
                    .estimate_gas_tip(&storage, 0)
                    .await
                    .unwrap(),
                "at fork block {}",
                fork_head.number
            );
        }
    }

    /// Concurrent callers at one head all get the same estimate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_callers_share_one_refresh() {
        let storage = setup_store().await;
        add_mixed_tx_blocks(&storage, 20, 10).await;
        let estimator = std::sync::Arc::new(GasTipEstimator::new());
        let calls = (0..32).map(|_| {
            let (estimator, storage) = (estimator.clone(), storage.clone());
            tokio::spawn(async move { estimator.estimate_gas_tip(&storage, 0).await.unwrap() })
        });
        for tip in futures::future::join_all(calls).await {
            assert_eq!(tip.unwrap(), U256::from(BASE_PRICE_IN_WEI));
        }
    }

    /// A caller that waited for the refresh while the head moved caches its estimate for
    /// the head it finds after the wait, not for the older head it read before.
    #[tokio::test]
    async fn a_caller_that_waited_through_a_head_change_caches_the_new_head() {
        let storage = setup_store().await;
        let genesis = (*storage.get_latest_block_header()).clone();
        let first = extend_chain(&storage, &genesis, &[10], 0).await;
        let estimator = GasTipEstimator::new();
        let refresh_in_progress = estimator.shared.samples.lock().await;
        let waiting = tokio::spawn({
            let (estimator, storage) = (estimator.clone(), storage.clone());
            async move { estimator.estimate_gas_tip(&storage, 0).await.unwrap() }
        });
        // Let the spawned caller read `first` as the head and wait for the refresh.
        tokio::task::yield_now().await;
        let second = extend_chain(&storage, &first, &[20], 0).await;
        drop(refresh_in_progress);
        assert_eq!(waiting.await.unwrap(), U256::from(20));
        let cached = estimator.shared.latest.load_full().unwrap();
        assert_eq!(cached.block_hash, second.hash());
    }
}
