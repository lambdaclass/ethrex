use super::LEVM;
use super::discovery::{CandidatePasses, DiscoveryDb, MAX_DISCOVERY_ROUNDS};
use super::io::fetch_misses;
use super::results::WarmedTxs;
use crate::EvmError;
use ethrex_common::Address;
use ethrex_common::types::{Block, BlockHeader, Transaction};
use ethrex_crypto::Crypto;
use ethrex_levm::EVMConfig;
use ethrex_levm::constants::STACK_LIMIT;
use ethrex_levm::db::Database;
use ethrex_levm::db::gen_db::GeneralizedDatabase;
use ethrex_levm::utils::get_base_fee_per_blob_gas;
use ethrex_levm::vm::VMType;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::Instant;

/// Ends a block's read-ahead when dropped, a panicking execution included: no transaction is
/// read ahead any more, and the reading thread stops waiting for requests.
struct BlockOver<'a> {
    warmed: &'a WarmedTxs,
    over: &'a AtomicBool,
}

impl Drop for BlockOver<'_> {
    fn drop(&mut self) {
        self.over.store(true, Ordering::Relaxed);
        self.warmed.take_read_ahead_requests();
    }
}

/// What a read-ahead needs of the block, fixed for all its transactions.
struct ReadAhead<'a> {
    block: &'a Block,
    store: Arc<dyn Database>,
    vm_type: VMType,
    crypto: &'a dyn Crypto,
    evm_config: EVMConfig,
    chain_id: u64,
    base_blob_fee_per_gas: ethrex_common::U256,
    warmed: &'a WarmedTxs,
    over: &'a AtomicBool,
}

impl LEVM {
    /// Runs `execute`, the block's execution, while a thread of its own reads ahead the storage
    /// of a transaction execution finds cold.
    ///
    /// Execution counts its storage reads that miss the cache (see
    /// [`WarmedTxs::observe_misses`]); once the transaction it runs has missed
    /// [`super::discovery::READ_AHEAD_MISSES`] slots, and its unit is neither discovering nor
    /// a candidate already, the transaction becomes one of the block's discovery candidates
    /// and this thread runs discovery passes of it over the parent state, fetching what they
    /// find into the cache while execution walks the same storage. A read-ahead stops once
    /// execution moves past its transaction. Every read-ahead stops, and its thread is joined,
    /// before this returns, whatever `execute` returns, so nothing writes to the cache after.
    pub fn with_read_ahead<R>(
        block: &Block,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        warmed: Option<&WarmedTxs>,
        execute: impl FnOnce() -> R,
    ) -> R {
        let Some(warmed) = warmed else {
            return execute();
        };
        let Ok((evm_config, chain_id, base_blob_fee_per_gas)) =
            block_constants(&store, &block.header)
        else {
            return execute();
        };
        let (requests, received) = std::sync::mpsc::channel();
        let over = AtomicBool::new(false);
        let ahead = ReadAhead {
            block,
            store,
            vm_type,
            crypto,
            evm_config,
            chain_id,
            base_blob_fee_per_gas,
            warmed,
            over: &over,
        };
        std::thread::scope(|scope| {
            let _over = BlockOver {
                warmed,
                over: &over,
            };
            let reader = std::thread::Builder::new()
                .name("warm-ahead".to_string())
                .spawn_scoped(scope, || serve(&ahead, received));
            if reader.is_ok() {
                warmed.set_read_ahead_requests(requests);
            }
            execute()
        })
    }
}

/// The EVM configuration, chain id and blob base fee of the block `header` heads.
fn block_constants(
    store: &Arc<dyn Database>,
    header: &BlockHeader,
) -> Result<(EVMConfig, u64, ethrex_common::U256), EvmError> {
    let chain_config = store.get_chain_config()?;
    let evm_config = EVMConfig::new_from_chain_config(&chain_config, header);
    let base_blob_fee_per_gas = get_base_fee_per_blob_gas(header.excess_blob_gas, &evm_config)?;
    Ok((evm_config, chain_config.chain_id, base_blob_fee_per_gas))
}

/// Reads ahead each transaction execution asks for, one at a time, until the block is over.
fn serve(ahead: &ReadAhead<'_>, received: Receiver<usize>) {
    let warmed = ahead.warmed;
    let budget = warmed.budget();
    while let Ok(position) = received.recv() {
        if ahead.over.load(Ordering::Relaxed)
            || warmed.executed.load(Ordering::Relaxed) > position
            || warmed.discovering(position)
            || !budget.try_claim_candidate()
        {
            continue;
        }
        let Some(tx) = ahead.block.body.transactions.get(position) else {
            continue;
        };
        let Ok(sender) = tx.sender(ahead.crypto) else {
            continue;
        };
        warmed.start_read_ahead(position);
        budget
            .stats
            .tier3_inflight_started
            .fetch_add(1, Ordering::Relaxed);
        let reading = std::panic::AssertUnwindSafe(|| read_ahead(ahead, tx, sender, position));
        if std::panic::catch_unwind(reading).is_err() {
            budget.count_panics(1);
            ::tracing::debug!(
                block = ahead.block.header.number,
                position,
                "Read-ahead panicked"
            );
        }
    }
}

/// Discovery passes of the transaction at `position` over the parent state, as a handed-off
/// unit's: missing slots move to the next placeholder after a failed pass, and the passes stop
/// once they trickle, after [`MAX_DISCOVERY_ROUNDS`], or as soon as execution moves past the
/// transaction or the block is over. They share the block's slot budget, but not its gas cap:
/// the transaction is the one execution runs.
fn read_ahead(ahead: &ReadAhead<'_>, tx: &Transaction, sender: Address, position: usize) {
    let warmed = ahead.warmed;
    let budget = warmed.budget();
    let moved_on =
        || ahead.over.load(Ordering::Relaxed) || warmed.executed.load(Ordering::Relaxed) > position;
    let mut stack_pool = Vec::with_capacity(STACK_LIMIT);
    let mut memory_pool = Vec::with_capacity(1);
    let mut initcode_pool = Vec::new();
    let mut passes = CandidatePasses::default();
    for round in 1..=MAX_DISCOVERY_ROUNDS {
        if moved_on() || budget.slots_exhausted() {
            return;
        }
        budget.count_round(round);
        #[cfg(test)]
        if ahead.block.header.number == super::discovery::PANIC_IN_READ_AHEAD_BLOCK {
            panic!("injected panic in a read-ahead");
        }
        let view = Arc::new(DiscoveryDb::new(ahead.store.clone(), passes.placeholder()));
        let mut db = GeneralizedDatabase::new(view.clone());
        // Absent answers can leave the sender's nonce and balance wrong.
        let result = LEVM::run_tx_in_block(
            tx,
            sender,
            &ahead.block.header,
            &mut db,
            ahead.vm_type,
            ahead.base_blob_fee_per_gas,
            &mut stack_pool,
            &mut memory_pool,
            &mut initcode_pool,
            true,
            true,
            ahead.crypto,
            ahead.evm_config,
            ahead.chain_id,
            None,
        );
        let failed = matches!(&result, Ok(Ok(report)) if !report.is_success());
        let mut misses = view.take_misses();
        if misses.is_empty() || moved_on() {
            return;
        }
        let new_slots = misses.slots.len();
        let granted = budget.claim_slots(new_slots);
        if granted < new_slots {
            misses.slots = misses.slots.into_iter().take(granted).collect();
        }
        let start = Instant::now();
        let fetched = fetch_misses(&ahead.store, misses);
        budget.count_fetch(&fetched, start.elapsed());
        if passes.stop_after(round, failed, new_slots) {
            return;
        }
    }
}
