mod carry;
#[cfg(feature = "rayon")]
mod discovery;
#[cfg(feature = "rayon")]
mod io;
mod results;
mod stats;
#[cfg(feature = "rayon")]
mod units;

pub use carry::carry_block_writes;
#[cfg(feature = "rayon")]
pub use io::{WarmWritesSink, spawn_warm_io};
pub use results::{WarmedTx, WarmedTxs};
pub(crate) use stats::WarmedOutcome;
pub use stats::WarmerStats;

#[cfg(feature = "rayon")]
use self::discovery::{
    DISCOVERY_PROBE_EVERY, DiscoveryBudget, DiscoveryDb, HANDOFF_SLOW_READS, HANDOFF_TRICKLE_AFTER,
    HANDOFF_TRICKLE_PASSES, HANDOFF_TRICKLE_SLOTS, HEAVY_LANE_WORKERS, HEAVY_UNIT_GAS,
    MAX_DISCOVERY_ROUNDS, UP_FRONT_DISCOVERY, WarmMisses, slot_placeholder, up_front_candidates,
};
#[cfg(feature = "rayon")]
use self::io::{fetch_misses, speculative_writes, store_reads_are_cold};
#[cfg(feature = "rayon")]
use self::results::coinbase_balance;
#[cfg(feature = "rayon")]
use self::units::{WarmUnit, group_by_sender, split_heavy_sender_groups};
use super::LEVM;
#[cfg(feature = "rayon")]
use crate::EvmError;
#[cfg(feature = "rayon")]
use ethrex_common::constants::EMPTY_KECCAK_HASH;
#[cfg(feature = "rayon")]
use ethrex_common::seeded_hash::SeededHashMap;
#[cfg(feature = "rayon")]
use ethrex_common::types::block_access_list::{AccountChanges, BlockAccessList};
#[cfg(feature = "rayon")]
use ethrex_common::types::{Block, BlockHeader, InitcodeBuffer, Transaction};
#[cfg(feature = "rayon")]
use ethrex_common::{Address, BigEndianHash, H256};
#[cfg(feature = "rayon")]
use ethrex_crypto::Crypto;
#[cfg(feature = "rayon")]
use ethrex_levm::EVMConfig;
#[cfg(feature = "rayon")]
use ethrex_levm::call_frame::Stack;
#[cfg(feature = "rayon")]
use ethrex_levm::constants::STACK_LIMIT;
#[cfg(feature = "rayon")]
use ethrex_levm::db::Database;
#[cfg(feature = "rayon")]
use ethrex_levm::db::gen_db::{GeneralizedDatabase, TxReads};
#[cfg(feature = "rayon")]
use ethrex_levm::errors::{TxValidationError, VMError};
#[cfg(feature = "rayon")]
use ethrex_levm::memory::Memory;
#[cfg(feature = "rayon")]
use ethrex_levm::utils::get_base_fee_per_blob_gas;
#[cfg(feature = "rayon")]
use ethrex_levm::vm::VMType;
#[cfg(feature = "rayon")]
use rayon::iter::{IntoParallelIterator, ParallelIterator};
#[cfg(feature = "rayon")]
use rayon::slice::ParallelSlice;
#[cfg(feature = "rayon")]
use std::sync::Arc;
#[cfg(feature = "rayon")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "rayon")]
use std::time::Instant;

/// Accounts per task in [`LEVM::warm_block_from_bal`]. Small enough that the first
/// warmed states and code reach the executor within a few point reads, large enough
/// to keep the per-chunk batch read worthwhile.
#[cfg(feature = "rayon")]
const BAL_WARM_CHUNK_ACCOUNTS: usize = 64;

/// Block access lists with at most this many accounts are warmed on the calling
/// thread instead of the pool, see [`LEVM::warm_block_from_bal`].
#[cfg(feature = "rayon")]
const BAL_WARM_INLINE_ACCOUNTS: usize = 2 * BAL_WARM_CHUNK_ACCOUNTS;

/// Floor on the BAL warmer's thread count, and its size when the host does not
/// report its parallelism, see [`bal_warm_pool`].
#[cfg(feature = "rayon")]
const BAL_WARM_MIN_THREADS: usize = 64;

/// Thread pool for [`LEVM::warm_block_from_bal`].
///
/// Warming is a stream of point reads that block on storage, not on CPU. On the
/// global pool (one thread per core) it kept at most one read in flight per core
/// and competed with the parallel transaction execution for those same threads,
/// so a block touching tens of thousands of cold accounts was bound by read
/// latency at a queue depth of a handful. A dedicated pool wider than the core
/// count keeps enough reads in flight to use the device's parallelism; when the
/// data is already cached the chunks finish in microseconds either way.
#[cfg(feature = "rayon")]
fn bal_warm_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map_or(BAL_WARM_MIN_THREADS, |cpus| cpus.get().saturating_mul(2))
            .max(BAL_WARM_MIN_THREADS);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("bal-warmer-{i}"))
            .build()
            .expect("Failed to create BAL warmer thread pool")
    })
}

impl LEVM {
    /// Pre-warms state by executing all transactions in parallel, grouped by sender.
    ///
    /// The `store` parameter should be a `CachingDatabase`-wrapped store so that
    /// parallel workers can benefit from shared caching. The same cache should
    /// be used by the sequential execution phase.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    pub fn warm_block(
        block: &Block,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        cancelled: &AtomicBool,
        writes: Option<WarmWritesSink<'_>>,
        results: Option<&WarmedTxs>,
        // Whether units may run discovery passes while the store reads from the disk.
        discovery: bool,
    ) -> Result<(), EvmError> {
        Self::warm_block_with(
            block,
            store,
            vm_type,
            crypto,
            cancelled,
            writes,
            results,
            discovery,
            store_reads_are_cold(),
        )
    }

    /// [`Self::warm_block`], with `cold` saying whether warming reads have lately been going to
    /// the disk.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    fn warm_block_with(
        block: &Block,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        cancelled: &AtomicBool,
        writes: Option<WarmWritesSink<'_>>,
        results: Option<&WarmedTxs>,
        discovery: bool,
        cold: bool,
    ) -> Result<(), EvmError> {
        let txs_with_sender = block
            .body
            .get_transactions_with_sender(crypto)
            .map_err(|error| {
                EvmError::Transaction(format!("Couldn't recover addresses with error: {error}"))
            })?;

        let units = split_heavy_sender_groups(
            group_by_sender(&txs_with_sender),
            rayon::current_num_threads(),
        );
        let should_stop = || cancelled.load(Ordering::Relaxed);
        // The coinbase and withdrawal recipients are written after the transactions; fetch
        // them alongside the transactions' warming rather than after it.
        let mut recipients = WarmMisses::default();
        recipients.accounts.insert(block.header.coinbase);
        recipients.accounts.extend(
            block
                .body
                .withdrawals
                .iter()
                .flatten()
                .map(|withdrawal| withdrawal.address),
        );
        // Counts for a block whose results nobody takes, and so nobody reports.
        let unreported = WarmerStats::default();
        let budget = DiscoveryBudget::new(
            block.header.gas_limit,
            results.map_or(&unreported, WarmedTxs::stats),
        );
        let (fetched, warmed) = rayon::join(
            || fetch_misses(&store, recipients),
            || {
                Self::warm_units_discovering(
                    units,
                    &block.header,
                    store.clone(),
                    vm_type,
                    crypto,
                    &should_stop,
                    writes,
                    results,
                    discovery,
                    cold,
                    &budget,
                )
            },
        );
        budget.count_panics(fetched.panics);
        warmed
    }

    /// Speculatively executes an arbitrary transaction set against `header`'s
    /// parent state to warm shared caches (used by the mempool prewarmer and
    /// `warm_block`). Sequential within a sender group, parallel across groups.
    /// `should_stop` is polled before each sender group and again before each
    /// transaction, so cancellation latency is bounded by one transaction's
    /// execution. Execution results are discarded — only cache population
    /// matters.
    #[cfg(feature = "rayon")]
    pub fn warm_txs(
        txs_with_sender: &[(&Transaction, Address)],
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), EvmError> {
        Self::warm_units(
            group_by_sender(txs_with_sender),
            header,
            store,
            vm_type,
            crypto,
            should_stop,
        )
    }

    /// Warms units in parallel, each one finding its reads before it waits on the store.
    ///
    /// A unit first runs against a [`DiscoveryDb`], which answers keys missing from the cache
    /// as absent and records them; the recorded keys are fetched together on the I/O pool and
    /// the unit runs again, reaching further into its transactions each time. A run that
    /// records nothing read only cached state, so it was the unit's warming. A unit still
    /// finding keys after [`MAX_DISCOVERY_ROUNDS`] passes, or once the block's discovery has
    /// fetched its slot budget, runs against the store as before. Units loop independently, so
    /// a short unit never waits for a long one, except that the units in a pass at the same
    /// time hold at most the block's gas limit between them (see [`DiscoveryBudget`]).
    ///
    /// Discovery runs on every unit while `cold` says reads go to the disk, and on one unit in
    /// [`DISCOVERY_PROBE_EVERY`] otherwise. A unit that runs no discovery pass is handed to
    /// discovery as a candidate once one of its transactions waits on the disk for
    /// [`HANDOFF_SLOW_READS`] storage slots, while the block has candidates left (see
    /// [`DiscoveryBudget::try_claim_candidate`]); `discovery` off, as on a block the mempool
    /// prewarmer warmed, leaves that hand-off on. Units with a heavy contract call discover up
    /// front, ahead of the others on the heavy lanes (see [`up_front_candidates`]). A unit
    /// that panics is counted and left unwarmed.
    #[cfg(feature = "rayon")]
    #[allow(clippy::too_many_arguments)]
    fn warm_units_discovering(
        units: Vec<WarmUnit<'_>>,
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
        writes: Option<WarmWritesSink<'_>>,
        results: Option<&WarmedTxs>,
        discovery: bool,
        cold: bool,
        budget: &DiscoveryBudget<'_>,
    ) -> Result<(), EvmError> {
        let chain_config = store.get_chain_config()?;
        let evm_config = EVMConfig::new_from_chain_config(&chain_config, header);
        let chain_id = chain_config.chain_id;
        let base_blob_fee_per_gas = get_base_fee_per_blob_gas(header.excess_blob_gas, &evm_config)?;

        let discover = discovery && cold;
        // Trie paths are only worth reading ahead while reads come from the disk; from a warm
        // store the merkleizer finds them in memory and the reads only take cores.
        // A unit handed to discovery after a slow walk is reading from the disk whatever the
        // block's reads do, so its trie paths are read ahead too.
        let handoff_writes = writes;
        let writes = writes.filter(|_| discover);
        // Workers take units in order from a shared counter, so units start in the order
        // they were sorted: a parallel iterator would split the list and start halfway in.
        let next = std::sync::atomic::AtomicUsize::new(0);
        // A split-out transaction runs against the parent state, which is the state execution
        // finds only for its sender's first transaction of the block.
        let mut first_split: SeededHashMap<Address, usize> = SeededHashMap::default();
        for unit in units.iter().filter(|unit| unit.split) {
            let first = first_split.entry(unit.sender).or_insert(usize::MAX);
            *first = (*first).min(unit.first_position());
        }
        let passed = |unit: &WarmUnit<'_>| results.is_some_and(|results| results.passed(unit));
        let warm_one = |stack_pool: &mut Vec<Stack>,
                        unit: &WarmUnit<'_>,
                        passes: usize,
                        up_front: bool| {
            let mut memory_pool = Vec::with_capacity(1);
            let mut initcode_pool = Vec::new();
            // A whole sender group runs each transaction after the ones before it, as execution
            // will, so its results are kept for execution to take.
            let results = results.filter(|_| {
                !unit.split || first_split.get(&unit.sender) == Some(&unit.first_position())
            });
            let keep_results = results.is_some();
            // Whether the last discovery pass had a transaction that did not succeed.
            let pass_failed = std::cell::Cell::new(false);
            // Without discovery a run reads the store itself, so each result is ready as its
            // transaction ends; a discovery pass only knows at its end whether it read the
            // parent state. With `read_budget`, a transaction that waits on the disk for
            // HANDOFF_SLOW_READS storage slots stops there, and the run reports that it handed
            // off.
            let run = |db: &mut GeneralizedDatabase,
                       stack_pool: &mut Vec<Stack>,
                       memory_pool: &mut Vec<Memory>,
                       initcode_pool: &mut Vec<InitcodeBuffer>,
                       disable_nonce_check: bool,
                       publish: bool,
                       read_budget: bool| {
                // Only a run that may hand off times its reads, and only on this thread.
                let _timing = read_budget.then(ethrex_levm::db::time_slow_slot_reads);
                let over_budget = |db: &GeneralizedDatabase| {
                    db.stop_after_slow_reads
                        .is_some_and(|limit| ethrex_levm::db::slow_slot_reads() >= limit)
                };
                let mut warmed = Vec::new();
                let mut handed_off = false;
                for (tx, &position) in unit.txs.iter().zip(&unit.positions) {
                    if should_stop() {
                        break;
                    }
                    db.stop_after_slow_reads = read_budget.then(|| {
                        ethrex_levm::db::slow_slot_reads().saturating_add(HANDOFF_SLOW_READS)
                    });
                    if keep_results {
                        // The balance check stays on: turning it off also skips charging the
                        // sender, which would leave its balance wrong.
                        let coinbase_before = coinbase_balance(db, header.coinbase).ok();
                        db.tx_reads = Some(TxReads::default());
                        let result = Self::run_tx_in_block(
                            tx,
                            unit.sender,
                            header,
                            db,
                            vm_type,
                            base_blob_fee_per_gas,
                            stack_pool,
                            memory_pool,
                            initcode_pool,
                            false,
                            disable_nonce_check,
                            crypto,
                            evm_config,
                            chain_id,
                            None,
                        );
                        match result {
                            Ok(Ok(report)) => {
                                // The transaction ran to its end: reads that complete its
                                // result must not count against its read budget.
                                db.stop_after_slow_reads = None;
                                if !publish && !report.is_success() {
                                    pass_failed.set(true);
                                }
                                if let Some(coinbase_before) = coinbase_before
                                    && let Some(result) = WarmedTx::capture(
                                        db,
                                        report,
                                        header.coinbase,
                                        coinbase_before,
                                    )
                                {
                                    match results {
                                        Some(results) if publish => results.put(position, result),
                                        _ => warmed.push((position, result)),
                                    }
                                }
                                db.tx_reads = None;
                                continue;
                            }
                            // Checked before anything changed: warm it unchecked as before.
                            Ok(Err(VMError::TxValidation(
                                TxValidationError::InsufficientAccountFunds,
                            ))) => db.tx_reads = None,
                            _ => {
                                db.tx_reads = None;
                                if over_budget(db) {
                                    handed_off = true;
                                    break;
                                }
                                continue;
                            }
                        }
                    }
                    let _ = Self::execute_tx_in_block(
                        tx,
                        unit.sender,
                        header,
                        db,
                        vm_type,
                        base_blob_fee_per_gas,
                        stack_pool,
                        memory_pool,
                        initcode_pool,
                        true,
                        disable_nonce_check,
                        crypto,
                        evm_config,
                        chain_id,
                        None,
                    );
                    if over_budget(db) {
                        handed_off = true;
                        break;
                    }
                }
                db.stop_after_slow_reads = None;
                (warmed, handed_off)
            };
            // Runs up to `passes` discovery passes; true once the unit is warmed or no longer
            // needed. A `candidate`, handed to discovery after a slow walk, moves its missing
            // slots to the next placeholder after a pass whose transaction failed, and stops
            // once HANDOFF_TRICKLE_PASSES passes in a row past the HANDOFF_TRICKLE_AFTER-th
            // each find at most HANDOFF_TRICKLE_SLOTS new slots: it follows a chain of reads
            // that each depend on the one before, which reading one by one already serves best.
            let discover = |stack_pool: &mut Vec<Stack>,
                            memory_pool: &mut Vec<Memory>,
                            initcode_pool: &mut Vec<InitcodeBuffer>,
                            passes: usize,
                            writes: Option<WarmWritesSink<'_>>,
                            candidate: bool|
             -> bool {
                // A pass whose transaction failed may have stopped on a placeholder (a field read
                // as zero failing a `> 0` check, one read as all ones failing a deadline check),
                // and then finds one loop iteration's keys per pass: the next passes read missing
                // slots as the next placeholder instead.
                let mut placeholder = 0;
                // Passes in a row that found at most HANDOFF_TRICKLE_SLOTS new slots.
                let mut trickling = 0;
                for round in 1..=passes {
                    if should_stop() || passed(unit) {
                        return true;
                    }
                    // Past the block's slot budget, the unit runs against the store; accounts
                    // and code are not budgeted.
                    if budget.slots_exhausted() {
                        return false;
                    }
                    // A unit execution has passed, or a cancelled warm, stops waiting and ends.
                    let Some(pass) =
                        budget.enter_pass(unit.gas_limit(), || should_stop() || passed(unit))
                    else {
                        return true;
                    };
                    budget.count_round(round);
                    #[cfg(test)]
                    if header.number == self::discovery::PANIC_IN_DISCOVERY_PASS_BLOCK {
                        panic!("injected panic in a discovery pass");
                    }
                    let view = Arc::new(DiscoveryDb::new(
                        store.clone(),
                        slot_placeholder(placeholder),
                    ));
                    let mut db = GeneralizedDatabase::new(view.clone());
                    pass_failed.set(false);
                    // Absent answers can leave the sender's nonce wrong.
                    let (warmed, _) = run(
                        &mut db,
                        stack_pool,
                        memory_pool,
                        initcode_pool,
                        true,
                        false,
                        false,
                    );
                    // The gas cap bounds the passes' reruns, not their fetches.
                    drop(pass);
                    let mut misses = view.take_misses();
                    if misses.is_empty() {
                        // Every read came from the cache, so these ran on the parent state.
                        if let Some(results) = results {
                            warmed
                                .into_iter()
                                .for_each(|(position, warmed)| results.put(position, warmed));
                        }
                        if let Some(writes) = writes {
                            let (slots, accounts) = speculative_writes(&db);
                            writes(slots, accounts);
                        }
                        return true;
                    }
                    let new_slots = misses.slots.len();
                    let granted = budget.claim_slots(new_slots);
                    if granted < new_slots {
                        misses.slots = misses.slots.into_iter().take(granted).collect();
                    }
                    let start = Instant::now();
                    let fetched = fetch_misses(&store, misses);
                    budget.count_fetch(&fetched, start.elapsed());
                    if candidate {
                        if pass_failed.get() {
                            placeholder = (placeholder + 1) % 3;
                            trickling = 0;
                        } else if round > HANDOFF_TRICKLE_AFTER
                            && new_slots <= HANDOFF_TRICKLE_SLOTS
                        {
                            trickling += 1;
                            if trickling >= HANDOFF_TRICKLE_PASSES {
                                return false;
                            }
                        } else {
                            trickling = 0;
                        }
                    }
                }
                false
            };
            if discover(
                stack_pool,
                &mut memory_pool,
                &mut initcode_pool,
                passes,
                writes,
                up_front,
            ) {
                return;
            }
            // A unit that did not discover hands off to discovery once one of its transactions
            // waits on the disk for HANDOFF_SLOW_READS storage slots, while the block has
            // candidates left.
            let read_budget = passes == 0 && budget.has_candidates();
            let mut db = GeneralizedDatabase::new(store.clone());
            let (_, handed_off) = run(
                &mut db,
                stack_pool,
                &mut memory_pool,
                &mut initcode_pool,
                unit.split,
                true,
                read_budget,
            );
            if handed_off {
                if should_stop() || passed(unit) {
                    return;
                }
                if budget.try_claim_candidate() {
                    budget.count_handoff();
                    if discover(
                        stack_pool,
                        &mut memory_pool,
                        &mut initcode_pool,
                        MAX_DISCOVERY_ROUNDS,
                        handoff_writes,
                        true,
                    ) {
                        return;
                    }
                }
                // No candidate was left, or discovery stopped short of warming the unit: it runs
                // against the store as before.
                db = GeneralizedDatabase::new(store.clone());
                run(
                    &mut db,
                    stack_pool,
                    &mut memory_pool,
                    &mut initcode_pool,
                    unit.split,
                    true,
                    false,
                );
            }
            if let Some(writes) = writes
                && !should_stop()
            {
                let (slots, accounts) = speculative_writes(&db);
                writes(slots, accounts);
            }
        };
        // Units are taken in block order, except that the first few workers start on the
        // up-front candidates and then the heaviest units: those take several discovery passes,
        // so in block order they are still warming when execution reaches them.
        let up_front = up_front_candidates(&units, UP_FRONT_DISCOVERY, discovery, cold, budget);
        let mut is_up_front = vec![false; units.len()];
        for &i in &up_front {
            is_up_front[i] = true;
        }
        let mut heavy: Vec<usize> = (0..units.len())
            .filter(|&i| !is_up_front[i] && units[i].gas_limit() >= HEAVY_UNIT_GAS)
            .collect();
        heavy.sort_by_key(|&i| std::cmp::Reverse(units[i].gas_limit()));
        let heavy: Vec<usize> = up_front.into_iter().chain(heavy).collect();
        let claimed: Vec<std::sync::atomic::AtomicBool> = units
            .iter()
            .map(|_| std::sync::atomic::AtomicBool::new(false))
            .collect();
        let next_heavy = std::sync::atomic::AtomicUsize::new(0);
        let worker = |lane: usize| {
            let mut stack_pool = Vec::with_capacity(STACK_LIMIT);
            let take = |i: usize, stack_pool: &mut Vec<Stack>| {
                if claimed[i].swap(true, Ordering::Relaxed) {
                    return;
                }
                let unit = &units[i];
                if passed(unit) {
                    return;
                }
                // While reads come from memory, a discovery pass only reruns transactions to
                // save reads that cost next to nothing, so units warm directly; one in
                // DISCOVERY_PROBE_EVERY still discovers, which keeps the share of disk reads
                // current.
                let up_front = is_up_front[i];
                let passes = if up_front
                    || discover
                    || (discovery && i.is_multiple_of(DISCOVERY_PROBE_EVERY))
                {
                    MAX_DISCOVERY_ROUNDS
                } else {
                    0
                };
                let warming =
                    std::panic::AssertUnwindSafe(|| warm_one(stack_pool, unit, passes, up_front));
                if std::panic::catch_unwind(warming).is_err() {
                    budget.count_panics(1);
                    ::tracing::debug!(
                        block = header.number,
                        position = unit.first_position(),
                        "Warming unit panicked"
                    );
                }
            };
            if lane < HEAVY_LANE_WORKERS {
                while let Some(&i) = heavy.get(next_heavy.fetch_add(1, Ordering::Relaxed)) {
                    if should_stop() {
                        return;
                    }
                    take(i, &mut stack_pool);
                }
            }
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= units.len() || should_stop() {
                    return;
                }
                take(i, &mut stack_pool);
            }
        };
        rayon::scope(|scope| {
            for i in 0..rayon::current_num_threads() {
                let worker = &worker;
                scope.spawn(move |_| worker(i));
            }
        });
        Ok(())
    }

    /// Runs warming units in parallel, the transactions of each unit in order. A unit is
    /// either a sender's whole group, whose state carries from one transaction to the next,
    /// or a single transaction split out of a heavy group (see `split_heavy_sender_groups`),
    /// which runs against the parent state with the nonce check off.
    #[cfg(feature = "rayon")]
    fn warm_units(
        units: Vec<WarmUnit<'_>>,
        header: &BlockHeader,
        store: Arc<dyn Database>,
        vm_type: VMType,
        crypto: &dyn Crypto,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), EvmError> {
        // Block-invariant EVM config + chain id, computed once and shared (by copy)
        // across the parallel warming workers.
        let chain_config = store.get_chain_config()?;
        let evm_config = EVMConfig::new_from_chain_config(&chain_config, header);
        let chain_id = chain_config.chain_id;
        // Block-invariant base blob fee, computed once and shared across workers.
        let base_blob_fee_per_gas = get_base_fee_per_blob_gas(header.excess_blob_gas, &evm_config)?;

        // Parallel across units, sequential within each unit. The stack pool is reused across
        // all units a worker handles (it is `Send`).
        units
            .into_par_iter()
            .for_each_with(Vec::with_capacity(STACK_LIMIT), |stack_pool, unit| {
                if should_stop() {
                    return;
                }
                // Memory holds an `Rc` (not `Send`), so its pool can't ride the `for_each_with`
                // init; keep it local to this unit's run, where it still amortizes the buffer
                // alloc across the unit's txs.
                let mut memory_pool = Vec::with_capacity(1);
                // Local to the unit like `memory_pool`, reused across the unit's txs.
                let mut initcode_pool = Vec::new();
                // Each unit gets its own db instance for state propagation
                let mut group_db = GeneralizedDatabase::new(store.clone());
                for tx in unit.txs {
                    if should_stop() {
                        return;
                    }
                    let _ = Self::execute_tx_in_block(
                        tx,
                        unit.sender,
                        header,
                        &mut group_db,
                        vm_type,
                        base_blob_fee_per_gas,
                        stack_pool,
                        &mut memory_pool,
                        &mut initcode_pool,
                        true,
                        unit.split,
                        crypto,
                        evm_config,
                        chain_id,
                        // Warming discards results; the EXECUTE precompile is not run
                        // here (the real execution path carries the validator).
                        None,
                    );
                }
            });
        Ok(())
    }

    /// Flattened (address, slot) storage worklist for a BAL, in natural account
    /// order (slots grouped per account for storage-trie locality).
    #[cfg(feature = "rayon")]
    pub fn bal_storage_slots(bal: &BlockAccessList) -> Vec<(Address, H256)> {
        bal.accounts()
            .iter()
            .flat_map(|ac| {
                ac.all_storage_slots()
                    .map(move |slot| (ac.address, H256::from_uint(&slot)))
            })
            .collect()
    }

    /// Concurrent block warmer for the BAL path: prefetches account states and
    /// contract code while execution runs.
    ///
    /// Storage slots are deliberately NOT warmed here. They are prefetched
    /// synchronously before the executor starts (see `bal_storage_slots` and the
    /// call site in `blockchain.rs`); warming them concurrently here let the
    /// executor race the warmer to the trie for SSTORE original values and cost
    /// ~22% of CPU. Keep storage warming synchronous and up front.
    #[cfg(feature = "rayon")]
    pub fn warm_block_from_bal(
        bal: &BlockAccessList,
        store: Arc<dyn Database>,
        cancelled: &AtomicBool,
    ) -> Result<(), EvmError> {
        let accounts = bal.accounts();
        if accounts.is_empty() {
            return Ok(());
        }

        // Warm the accounts in chunks, in parallel, each chunk's states and then its
        // code, so that whatever is warmed first is usable by the executor right away.
        // Fetching every state as one batch before any code published nothing until
        // the whole batch was read: on a block whose transactions walk thousands of
        // distinct contracts, the executor cold-loaded each one itself while the
        // warmer read the same data in the background, and both finished together.
        // Storage slots are prefetched synchronously before the executor starts (see
        // `bal_storage_slots` at the call site), so only states and code are left here.
        let warm_chunk = |chunk: &[AccountChanges]| -> Result<(), EvmError> {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(());
            }
            let addresses: Vec<Address> = chunk.iter().map(|ac| ac.address).collect();
            store
                .prefetch_accounts(&addresses)
                .map_err(|e| EvmError::Custom(format!("prefetch_accounts: {e}")))?;
            for address in addresses {
                if cancelled.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if let Ok(state) = store.get_account_state(address)
                    && state.code_hash != *EMPTY_KECCAK_HASH
                {
                    let _ = store.get_account_code(state.code_hash);
                }
            }
            Ok(())
        };

        // A short list is read on this thread: waking dozens of pool threads costs
        // more than the handful of reads, and on a short block that wake-up shows.
        if accounts.len() <= BAL_WARM_INLINE_ACCOUNTS {
            return accounts
                .chunks(BAL_WARM_CHUNK_ACCOUNTS)
                .try_for_each(warm_chunk);
        }
        bal_warm_pool().install(|| {
            accounts
                .par_chunks(BAL_WARM_CHUNK_ACCOUNTS)
                .try_for_each(warm_chunk)
        })
    }
}

#[cfg(all(test, feature = "rayon"))]
mod tests;
