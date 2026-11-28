use super::io::FetchCounts;
use super::stats::WarmerStats;
use super::units::WarmUnit;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::seeded_hash::SeededHashSet;
use ethrex_common::types::{Code, TxKind};
use ethrex_common::{Address, H256, U256};
use ethrex_levm::db::Database;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// Keys a discovery pass asked for that the warming cache did not hold yet.
#[cfg(feature = "rayon")]
#[derive(Default)]
pub(super) struct WarmMisses {
    pub(super) accounts: SeededHashSet<Address>,
    pub(super) slots: SeededHashSet<(Address, H256)>,
    pub(super) codes: SeededHashSet<H256>,
    pub(super) code_lengths: SeededHashSet<H256>,
}

#[cfg(feature = "rayon")]
impl WarmMisses {
    pub(super) fn is_empty(&self) -> bool {
        self.accounts.is_empty()
            && self.slots.is_empty()
            && self.codes.is_empty()
            && self.code_lengths.is_empty()
    }
}

/// A view of the warming cache that never waits on the store. Keys the cache holds are
/// answered from it; any other key is recorded and answered as absent (an empty account, a
/// zero slot, empty code), so the transaction keeps running and asks for the keys it reads
/// next instead of stopping for each one. A transaction makes most of its reads one after
/// another, each waiting on the disk; a pass over this view finds them a few at a time per
/// dependency step, and the found keys are then fetched together.
#[cfg(feature = "rayon")]
pub(super) struct DiscoveryDb {
    cache: Arc<dyn Database>,
    misses: std::sync::Mutex<WarmMisses>,
    /// What a slot the cache does not hold reads as.
    slot_placeholder: U256,
}

#[cfg(feature = "rayon")]
impl DiscoveryDb {
    /// A view whose missing slots read as `slot_placeholder`: a field read as zero stops code
    /// that divides by it or requires it set, at the first iteration of a loop, while one with
    /// every byte set lets each byte-aligned field of a packed slot be nonzero.
    pub(super) fn new(cache: Arc<dyn Database>, slot_placeholder: U256) -> Self {
        Self {
            cache,
            misses: std::sync::Mutex::new(WarmMisses::default()),
            slot_placeholder,
        }
    }

    fn record(&self, add: impl FnOnce(&mut WarmMisses)) {
        if let Ok(mut misses) = self.misses.lock() {
            add(&mut misses);
        }
    }

    pub(super) fn take_misses(&self) -> WarmMisses {
        self.misses
            .lock()
            .map(|mut misses| std::mem::take(&mut *misses))
            .unwrap_or_default()
    }
}

#[cfg(feature = "rayon")]
impl Database for DiscoveryDb {
    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError> {
        if let Some(state) = self.cache.cached_account_state(address) {
            return Ok(state);
        }
        self.record(|misses| {
            misses.accounts.insert(address);
        });
        Ok(ethrex_common::types::AccountState::default())
    }

    fn get_storage_value(
        &self,
        address: Address,
        key: H256,
    ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
        if let Some(value) = self.cache.cached_storage_value(address, key) {
            return Ok(value);
        }
        self.record(|misses| {
            misses.slots.insert((address, key));
        });
        Ok(self.slot_placeholder)
    }

    fn get_block_hash(
        &self,
        block_number: u64,
    ) -> Result<H256, ethrex_levm::errors::DatabaseError> {
        self.cache.get_block_hash(block_number)
    }

    fn get_chain_config(
        &self,
    ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError> {
        self.cache.get_chain_config()
    }

    fn get_account_code(
        &self,
        code_hash: H256,
    ) -> Result<Code, ethrex_levm::errors::DatabaseError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if let Some(code) = self.cache.cached_account_code(code_hash) {
            return Ok(code);
        }
        self.record(|misses| {
            misses.codes.insert(code_hash);
        });
        Ok(Code::default())
    }

    fn get_code_metadata(
        &self,
        code_hash: H256,
    ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError> {
        if code_hash != *EMPTY_KECCAK_HASH {
            if let Some(code) = self.cache.cached_account_code(code_hash) {
                return Ok(ethrex_common::types::CodeMetadata {
                    length: u64::try_from(code.len()).unwrap_or(u64::MAX),
                });
            }
            self.record(|misses| {
                misses.code_lengths.insert(code_hash);
            });
        }
        Ok(ethrex_common::types::CodeMetadata { length: 0 })
    }

    fn precompile_cache(&self) -> Option<&ethrex_levm::precompiles::PrecompileCache> {
        self.cache.precompile_cache()
    }
}

/// While warming reads come from memory, one unit in this many still runs discovery passes.
#[cfg(feature = "rayon")]
pub(super) const DISCOVERY_PROBE_EVERY: usize = 16;

/// Gas limit from which a warming unit counts as heavy and may start ahead of block order.
#[cfg(feature = "rayon")]
pub(super) const HEAVY_UNIT_GAS: u64 = 1_000_000;

/// Warmers that start on the heaviest units before joining block order.
#[cfg(feature = "rayon")]
pub(super) const HEAVY_LANE_WORKERS: usize = 3;

/// Most discovery passes a warming unit makes before it runs against the store as before.
#[cfg(feature = "rayon")]
pub(super) const MAX_DISCOVERY_ROUNDS: usize = 6;

/// Most storage slots the discovery rounds of one block fetch. Once they are taken, units stop
/// discovering and run against the store as before, so however many cold slots a block's
/// transactions touch, discovery reads at most this many of them ahead of execution. Accounts
/// and code are not budgeted: a transaction pays far more gas per account or code it reads
/// cold than per slot.
#[cfg(feature = "rayon")]
pub(super) const MAX_DISCOVERED_SLOTS: usize = 8_192;

/// Most units of one block admitted as candidates for discovery chosen per unit: for its gas
/// limit, for the slow reads it meets, or for execution reaching it. Block-wide discovery,
/// which every unit runs while the store reads from the disk, claims no candidate.
#[cfg(feature = "rayon")]
pub(super) const MAX_DISCOVERY_CANDIDATES: usize = 16;

/// When units holding a heavy contract call start discovering up front, before any of their
/// reads proves slow; see [`up_front_candidates`].
#[cfg(feature = "rayon")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code, reason = "the constant below picks one variant")]
pub(super) enum UpFrontDiscovery {
    Off,
    Always,
    /// Only while warming reads have lately been going to the disk.
    WhenStoreCold,
}

#[cfg(feature = "rayon")]
pub(super) const UP_FRONT_DISCOVERY: UpFrontDiscovery = UpFrontDiscovery::WhenStoreCold;

/// Gas limit from which a transaction that calls a contract makes its unit discover up front.
#[cfg(feature = "rayon")]
pub(super) const UP_FRONT_DISCOVERY_GAS: u64 = 10_000_000;

/// The units that start discovering up front, heaviest first: those holding a transaction
/// of at least [`UP_FRONT_DISCOVERY_GAS`] gas limit that calls a contract, each admitted as
/// one of the block's discovery candidates while any are left. None when `discovery` is off
/// (on a block the mempool prewarmer warmed, discovery would only take cores from execution),
/// or as `mode` and `cold` say.
#[cfg(feature = "rayon")]
pub(super) fn up_front_candidates(
    units: &[WarmUnit<'_>],
    mode: UpFrontDiscovery,
    discovery: bool,
    cold: bool,
    budget: &DiscoveryBudget,
) -> Vec<usize> {
    let enabled = discovery
        && match mode {
            UpFrontDiscovery::Off => false,
            UpFrontDiscovery::Always => true,
            UpFrontDiscovery::WhenStoreCold => cold,
        };
    if !enabled {
        return Vec::new();
    }
    let mut candidates: Vec<usize> = (0..units.len())
        .filter(|&i| {
            units[i].txs.iter().any(|tx| {
                tx.gas_limit() >= UP_FRONT_DISCOVERY_GAS && matches!(tx.to(), TxKind::Call(_))
            })
        })
        .collect();
    candidates.sort_by_key(|&i| std::cmp::Reverse(units[i].gas_limit()));
    let candidates: Vec<usize> = candidates
        .into_iter()
        .take_while(|_| budget.try_claim_candidate())
        .collect();
    budget.stats.tier1_candidates.fetch_add(
        u64::try_from(candidates.len()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
    candidates
}

/// Storage slots one transaction's direct warming run may wait on the disk for before its unit
/// is handed to discovery passes: past this, it is walking cold storage one slot at a time, no
/// faster than execution will, while a discovery pass finds the rest of its keys to read
/// together. A dozen lets a transaction's few cold lookups finish on its own run and still
/// hands a long cold walk off near its start.
#[cfg(feature = "rayon")]
pub(super) const HANDOFF_SLOW_READS: u32 = 12;

/// Passes of a handed-off unit after which passes that find few new slots count toward
/// stopping its discovery.
#[cfg(feature = "rayon")]
pub(super) const HANDOFF_TRICKLE_AFTER: usize = 2;

/// New slots a handed-off unit's pass may find and still count as trickling.
#[cfg(feature = "rayon")]
pub(super) const HANDOFF_TRICKLE_SLOTS: usize = 2;

/// Trickling passes in a row after which a handed-off unit stops discovering.
#[cfg(feature = "rayon")]
pub(super) const HANDOFF_TRICKLE_PASSES: usize = 2;

/// Storage reads of one transaction that execution finds missing from the cache before it
/// asks for that transaction to be read ahead; see `LEVM::with_read_ahead`.
#[cfg(feature = "rayon")]
pub(super) const READ_AHEAD_MISSES: usize = 24;

/// How a discovery candidate's passes go on: a pass whose transaction failed may have stopped
/// on a placeholder (a field read as zero failing a `> 0` check, one read as all ones failing a
/// deadline check), and then finds one loop iteration's keys per pass, so the next passes read
/// missing slots as the next placeholder; and once HANDOFF_TRICKLE_PASSES passes in a row past
/// the HANDOFF_TRICKLE_AFTER-th each find at most HANDOFF_TRICKLE_SLOTS new slots, the passes
/// stop: they follow a chain of reads that each depend on the one before, which reading one by
/// one already serves best.
#[cfg(feature = "rayon")]
#[derive(Default)]
pub(super) struct CandidatePasses {
    placeholder: usize,
    /// Passes in a row that found at most HANDOFF_TRICKLE_SLOTS new slots.
    trickling: usize,
}

#[cfg(feature = "rayon")]
impl CandidatePasses {
    /// What the next pass reads a missing slot as.
    pub(super) fn placeholder(&self) -> U256 {
        slot_placeholder(self.placeholder)
    }

    /// Takes in pass `round` (from 1), whose transaction `failed` or not and which found
    /// `new_slots` slots, and says whether the passes stop.
    pub(super) fn stop_after(&mut self, round: usize, failed: bool, new_slots: usize) -> bool {
        if failed {
            self.placeholder = (self.placeholder + 1) % 3;
            self.trickling = 0;
            return false;
        }
        if round > HANDOFF_TRICKLE_AFTER && new_slots <= HANDOFF_TRICKLE_SLOTS {
            self.trickling += 1;
            return self.trickling >= HANDOFF_TRICKLE_PASSES;
        }
        self.trickling = 0;
        false
    }
}

/// What missing slots read as in a candidate's passes, moving on after each pass whose
/// transaction failed: zero, then one, then every byte set (to one), then zero again.
#[cfg(feature = "rayon")]
fn slot_placeholder(index: usize) -> U256 {
    match index {
        0 => U256::zero(),
        1 => U256::one(),
        _ => U256::from_big_endian(&[1; 32]),
    }
}

/// How often a pass waiting for room under the block's gas cap checks whether it should give
/// up: neither cancellation nor execution passing its unit wakes it.
#[cfg(feature = "rayon")]
const PASS_WAIT_RECHECK: Duration = Duration::from_millis(1);

/// Limits shared by every unit discovering in one block and by execution's read-ahead, and
/// what they did.
#[cfg(feature = "rayon")]
pub(super) struct DiscoveryBudget {
    pub(super) stats: WarmerStats,
    /// Most summed gas limit of the units in a discovery pass at the same time: the block's
    /// gas limit. A pass reruns its unit's transactions, so this bounds the work of the
    /// passes running at once by that of executing the block.
    gas_cap: u64,
    pass_gas: Mutex<u64>,
    pass_ended: Condvar,
    slots_left: AtomicUsize,
    candidates_left: AtomicUsize,
    /// Most gas ever in discovery passes at the same time.
    pub(super) peak_pass_gas: AtomicU64,
    /// Most discovery passes one unit made.
    pub(super) most_unit_rounds: AtomicUsize,
}

/// A unit's place in the discovery passes running at once, given back when dropped, a
/// panicking pass included.
#[cfg(feature = "rayon")]
pub(super) struct PassGuard<'a> {
    pass_gas: &'a Mutex<u64>,
    pass_ended: &'a Condvar,
    gas: u64,
}

#[cfg(feature = "rayon")]
impl Drop for PassGuard<'_> {
    fn drop(&mut self) {
        let mut pass_gas = self.pass_gas.lock().unwrap_or_else(PoisonError::into_inner);
        *pass_gas = pass_gas.saturating_sub(self.gas);
        drop(pass_gas);
        self.pass_ended.notify_all();
    }
}

#[cfg(feature = "rayon")]
impl DiscoveryBudget {
    pub(super) fn new(gas_cap: u64) -> Self {
        Self {
            stats: WarmerStats::default(),
            gas_cap,
            pass_gas: Mutex::new(0),
            pass_ended: Condvar::new(),
            slots_left: AtomicUsize::new(MAX_DISCOVERED_SLOTS),
            candidates_left: AtomicUsize::new(MAX_DISCOVERY_CANDIDATES),
            peak_pass_gas: AtomicU64::new(0),
            most_unit_rounds: AtomicUsize::new(0),
        }
    }

    /// Admits a pass of a unit with `gas` gas limit once the passes running leave room for it
    /// under the gas cap, or `None` as soon as `give_up` says the unit is no longer worth
    /// warming. A pass is admitted whenever no other runs, so a unit whose gas limit alone
    /// exceeds the cap still discovers.
    pub(super) fn enter_pass(&self, gas: u64, give_up: impl Fn() -> bool) -> Option<PassGuard<'_>> {
        let mut pass_gas = self.pass_gas.lock().unwrap_or_else(PoisonError::into_inner);
        let mut waited = false;
        while *pass_gas > 0 && pass_gas.saturating_add(gas) > self.gas_cap {
            if give_up() {
                return None;
            }
            waited = true;
            pass_gas = self
                .pass_ended
                .wait_timeout(pass_gas, PASS_WAIT_RECHECK)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(guard, _)| guard);
        }
        if waited {
            self.stats.gas_cap_waits.fetch_add(1, Ordering::Relaxed);
        }
        *pass_gas = pass_gas.saturating_add(gas);
        self.peak_pass_gas.fetch_max(*pass_gas, Ordering::Relaxed);
        Some(PassGuard {
            pass_gas: &self.pass_gas,
            pass_ended: &self.pass_ended,
            gas,
        })
    }

    /// Counts a unit's `round`-th discovery pass, from 1.
    pub(super) fn count_round(&self, round: usize) {
        if round == 1 {
            self.stats.discovery_units.fetch_add(1, Ordering::Relaxed);
        }
        self.stats.discovery_rounds.fetch_add(1, Ordering::Relaxed);
        self.most_unit_rounds.fetch_max(round, Ordering::Relaxed);
    }

    /// Takes up to `wanted` slots from the block's slot budget and returns how many it got.
    pub(super) fn claim_slots(&self, wanted: usize) -> usize {
        let (Ok(left) | Err(left)) =
            self.slots_left
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                    Some(left.saturating_sub(wanted))
                });
        if left <= wanted {
            self.stats
                .slots_budget_exhausted
                .store(true, Ordering::Relaxed);
        }
        let granted = left.min(wanted);
        self.stats.discovered_slots.fetch_add(
            u64::try_from(granted).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
        granted
    }

    pub(super) fn slots_exhausted(&self) -> bool {
        self.slots_left.load(Ordering::Relaxed) == 0
    }

    /// Whether the block can still admit a discovery candidate.
    pub(super) fn has_candidates(&self) -> bool {
        self.candidates_left.load(Ordering::Relaxed) > 0
    }

    /// Admits one more unit as a discovery candidate, or `false` once the block has
    /// [`MAX_DISCOVERY_CANDIDATES`] of them.
    pub(super) fn try_claim_candidate(&self) -> bool {
        self.candidates_left
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    }

    /// Counts what one discovery round fetched and how long it took.
    pub(super) fn count_fetch(&self, fetched: &FetchCounts, elapsed: Duration) {
        let add = |counter: &AtomicU64, n: usize| {
            counter.fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
        };
        add(&self.stats.discovered_accounts, fetched.accounts);
        add(&self.stats.discovered_codes, fetched.codes);
        self.count_read_samples(fetched);
        self.stats.discovery_io_nanos.fetch_add(
            u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// Counts the read times a fetch fed to the cold-store gauge, and its panicked jobs.
    pub(super) fn count_read_samples(&self, fetched: &FetchCounts) {
        let add = |counter: &AtomicU64, n: usize| {
            counter.fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
        };
        add(&self.stats.read_samples, fetched.read_samples);
        add(&self.stats.slow_read_samples, fetched.slow_read_samples);
        add(&self.stats.warm_panics, fetched.panics);
    }

    /// Counts a unit handed to discovery after a slow walk.
    pub(super) fn count_handoff(&self) {
        self.stats.tier2_handoffs.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a warming unit or I/O job that panicked.
    pub(super) fn count_panics(&self, panics: usize) {
        self.stats
            .warm_panics
            .fetch_add(u64::try_from(panics).unwrap_or(u64::MAX), Ordering::Relaxed);
    }
}

/// Block number whose discovery passes panic, for tests that check a panicking unit is
/// contained.
#[cfg(all(test, feature = "rayon"))]
pub(super) const PANIC_IN_DISCOVERY_PASS_BLOCK: u64 = 0xdead_0001;

/// Block number whose read-aheads panic, for tests that check a panicking read-ahead is
/// contained.
#[cfg(all(test, feature = "rayon"))]
pub(super) const PANIC_IN_READ_AHEAD_BLOCK: u64 = 0xdead_0002;

/// An account whose read in a discovery round's I/O job panics, for tests that check a
/// panicking job is contained.
#[cfg(all(test, feature = "rayon"))]
pub(super) fn panic_in_io_job_address() -> Address {
    Address::repeat_byte(0xdd)
}
