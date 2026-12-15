//! Block-STM speculative parallel execution primitives, adaptive conflict circuit breaker,
//! competitive in-flight join policy, and EIP-7928 BAL whole-block planner seam.
//!
//! All components here are 100% pure Rust, lock-free on the hot path, and preserve strict
//! sequential consensus equivalence: every speculative result is still validated against the
//! exact committed prefix `0..i-1` before applying to canonical state.

#[cfg(feature = "rayon")]
use ethrex_common::Address;
#[cfg(feature = "rayon")]
use ethrex_common::seeded_hash::SeededHashMap;
#[cfg(feature = "rayon")]
use ethrex_common::types::Transaction;
#[cfg(feature = "rayon")]
use ethrex_common::types::block_access_list::BlockAccessList;
#[cfg(feature = "rayon")]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Minimum total validated captures before Level-1 re-speculation throttling (`reexec_tripped`)
/// can halt Wave 2, `SpeculativeSlotIndex`, and Core-0 overlay publishing on conflict storms.
#[cfg(feature = "rayon")]
pub(crate) const REEXEC_BREAKER_MIN_SAMPLES: usize = 48;

/// Minimum total validated captures before Level-2 full-block fallback (`circuit_tripped`) can
/// also halt Wave-1 speculative warming on hostile ~100%-conflict DoS blocks (Codex `6.3`
/// anti-DoS guardrail). Requiring `holds_passed <= 2` across `>= 64` samples (`>= 96.9%` conflict
/// rate) guarantees mixed Mainnet blocks (30–60% reuse) never lose independent Wave-1 hits.
#[cfg(feature = "rayon")]
pub(crate) const CIRCUIT_BREAKER_MIN_SAMPLES: usize = 64;

/// Maximum `holds_passed` allowed for Level-2 full-block Wave-1 shutdown at
/// [`CIRCUIT_BREAKER_MIN_SAMPLES`].
#[cfg(feature = "rayon")]
pub(crate) const CIRCUIT_BREAKER_MAX_HITS: usize = 2;

/// Minimum total speculative-forwarded captures before `SpeculativeSlotIndex` can be throttled.
#[cfg(feature = "rayon")]
pub(crate) const SPEC_FWD_THROTTLE_MIN_SAMPLES: usize = 16;

/// Minimum total Wave-2 rewarmed captures before Wave-2 throttling activates.
#[cfg(feature = "rayon")]
pub(crate) const WAVE2_THROTTLE_MIN_SAMPLES: usize = 32;

/// Lock-free per-block conflict circuit breaker shared between Core 0 and all speculative warmer
/// lanes (Wave 1, Wave 2, and `SpeculativeSlotIndex`).
///
/// Tracks canonical `holds()` outcomes for overall captures, Wave-2 rewarms, and
/// `SpeculativeForwardDb` captures so that:
/// - `SpeculativeSlotIndex` throttles on `>= 80%` miss over `>= 16` forwarded samples;
/// - Wave-2 speculative fan-out throttles to priority-only (`dynamic_max_rewarms = 1`) on
///   `>= 85%` miss over `>= 32` rewarmed samples;
/// - Level-1 (`reexec_tripped`) trips at `>= 48` consecutive conflicts OR `>= 90%` conflict rate
///   over `>= 48` samples, halting Wave 2, `SpeculativeSlotIndex`, and Core-0 overlay publishing
///   while preserving 1× Wave-1 reuse for independent transactions on mixed blocks;
/// - Level-2 (`circuit_tripped`) trips on genuinely hostile ~100%-conflict DoS blocks (`>= 64`
///   samples with `<= 2` total hits, i.e. `>= 96.9%` conflict rate), cleanly halting Wave-1
///   speculative warming as well so worst-case blocks stay near `1.0×` sequential Core-0 speed.
#[cfg(feature = "rayon")]
#[derive(Default)]
pub(crate) struct ConflictCircuitBreaker {
    holds_passed: AtomicUsize,
    holds_failed: AtomicUsize,
    consecutive_conflicts: AtomicUsize,
    rewarm_passed: AtomicUsize,
    rewarm_failed: AtomicUsize,
    spec_fwd_passed: AtomicUsize,
    spec_fwd_failed: AtomicUsize,
    reexec_tripped: AtomicBool,
    circuit_tripped: AtomicBool,
    wave2_throttled: AtomicBool,
    spec_fwd_throttled: AtomicBool,
}

/// Action signals returned by [`ConflictCircuitBreaker::record_outcome`] so the caller can
/// immediately disable `SpeculativeSlotIndex` or wake sleeping workers on state transitions.
#[cfg(feature = "rayon")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CircuitBreakerTransition {
    pub newly_reexec_tripped: bool,
    pub newly_tripped: bool,
    pub newly_throttled_spec_fwd: bool,
    pub newly_throttled_wave2: bool,
}

#[cfg(feature = "rayon")]
impl ConflictCircuitBreaker {
    /// Raw atomic flag for Level-1 (`reexec_tripped`) so Wave-2 `AtomicCancel` can abort
    /// active re-executions immediately when Level 1 trips.
    #[inline]
    pub(crate) fn reexec_tripped_flag(&self) -> &AtomicBool {
        &self.reexec_tripped
    }

    /// Raw atomic flag for Level-2 (`circuit_tripped`) so Wave-1 `AtomicCancel` can abort
    /// active speculative executions immediately when Level 2 trips.
    #[inline]
    pub(crate) fn circuit_tripped_flag(&self) -> &AtomicBool {
        &self.circuit_tripped
    }
    /// Level-1 trip: halts Wave 2, `SpeculativeSlotIndex`, and Core-0 overlay publishing on
    /// high-conflict storms while keeping 1× Wave-1 reuse active for independent transactions.
    #[inline]
    pub(crate) fn is_reexec_tripped(&self) -> bool {
        self.reexec_tripped.load(Ordering::Acquire) || self.is_tripped()
    }

    /// Level-2 trip: halts all speculative warming (including Wave 1) on hostile ~100%-conflict
    /// DoS blocks so Core 0 falls back cleanly to sequential speed (`<= 1.05×`).
    #[inline]
    pub(crate) fn is_tripped(&self) -> bool {
        self.circuit_tripped.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn is_wave2_throttled(&self) -> bool {
        self.wave2_throttled.load(Ordering::Acquire) || self.is_reexec_tripped()
    }

    #[inline]
    pub(crate) fn is_spec_fwd_throttled(&self) -> bool {
        self.spec_fwd_throttled.load(Ordering::Acquire) || self.is_reexec_tripped()
    }

    /// Records the canonical `holds()` validation outcome of one captured transaction on Core 0.
    ///
    /// Updates counters first, then evaluates rate-based thresholds on both hits and misses so
    /// crossing a minimum sample boundary on a hit never misses or permanently bypasses a trip.
    pub(crate) fn record_outcome(
        &self,
        passed: bool,
        was_rewarmed: bool,
        used_spec_forward: bool,
    ) -> CircuitBreakerTransition {
        let mut transition = CircuitBreakerTransition::default();

        let (hits, failed, streak) = if passed {
            let h = self.holds_passed.fetch_add(1, Ordering::Relaxed) + 1;
            self.consecutive_conflicts.store(0, Ordering::Relaxed);
            (h, self.holds_failed.load(Ordering::Relaxed), 0)
        } else {
            let f = self.holds_failed.fetch_add(1, Ordering::Relaxed) + 1;
            let s = self.consecutive_conflicts.fetch_add(1, Ordering::Relaxed) + 1;
            (self.holds_passed.load(Ordering::Relaxed), f, s)
        };
        let total = hits + failed;
        // Level 1: halt re-speculation (Wave 2 + SpeculativeSlotIndex + overlay publish) on
        // heavy conflict storms (>= 90% conflict over >= 48 samples or >= 48 straight misses).
        let reexec_exceeded = streak >= REEXEC_BREAKER_MIN_SAMPLES
            || (total >= REEXEC_BREAKER_MIN_SAMPLES && failed.saturating_mul(10) >= total * 9);
        if reexec_exceeded && !self.reexec_tripped.swap(true, Ordering::AcqRel) {
            transition.newly_reexec_tripped = true;
        }
        // Level 2: halt Wave 1 as well on genuinely hostile ~100%-conflict DoS blocks
        // (>= 64 samples with <= 2 total reuse hits, i.e. >= 96.9% conflict rate).
        if total >= CIRCUIT_BREAKER_MIN_SAMPLES
            && hits <= CIRCUIT_BREAKER_MAX_HITS
            && !self.circuit_tripped.swap(true, Ordering::AcqRel)
        {
            transition.newly_tripped = true;
        }

        if was_rewarmed {
            let (rw_hits, rw_failed) = if passed {
                (
                    self.rewarm_passed.fetch_add(1, Ordering::Relaxed) + 1,
                    self.rewarm_failed.load(Ordering::Relaxed),
                )
            } else {
                (
                    self.rewarm_passed.load(Ordering::Relaxed),
                    self.rewarm_failed.fetch_add(1, Ordering::Relaxed) + 1,
                )
            };
            let rw_total = rw_hits + rw_failed;
            if rw_total >= WAVE2_THROTTLE_MIN_SAMPLES
                && rw_failed.saturating_mul(20) >= rw_total * 17
                && !self.wave2_throttled.swap(true, Ordering::AcqRel)
            {
                transition.newly_throttled_wave2 = true;
            }
        }

        if used_spec_forward {
            let (sf_hits, sf_failed) = if passed {
                (
                    self.spec_fwd_passed.fetch_add(1, Ordering::Relaxed) + 1,
                    self.spec_fwd_failed.load(Ordering::Relaxed),
                )
            } else {
                (
                    self.spec_fwd_passed.load(Ordering::Relaxed),
                    self.spec_fwd_failed.fetch_add(1, Ordering::Relaxed) + 1,
                )
            };
            let sf_total = sf_hits + sf_failed;
            if sf_total >= SPEC_FWD_THROTTLE_MIN_SAMPLES
                && sf_failed.saturating_mul(5) >= sf_total * 4
                && !self.spec_fwd_throttled.swap(true, Ordering::AcqRel)
            {
                transition.newly_throttled_spec_fwd = true;
            }
        }

        transition
    }

    /// Returns the dynamic per-slot rewarm cap for Wave-2 workers.
    ///
    /// - `0` when Level-1 re-speculation or Level-2 full-block circuit breaker has tripped;
    /// - `1` when Wave-2 has been throttled (`>= 85%` miss over `>= 32` samples);
    /// - `default_max` otherwise.
    #[inline]
    pub(crate) fn dynamic_max_rewarms(&self, default_max: u8) -> u8 {
        if self.is_reexec_tripped() {
            return 0;
        }
        if self.wave2_throttled.load(Ordering::Acquire) {
            return 1.min(default_max);
        }
        default_max
    }

    /// Returns the total number of canonical `holds()` validations that passed (reused on Core 0).
    #[inline]
    pub(crate) fn holds_passed_count(&self) -> usize {
        self.holds_passed.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn snapshot_counts(&self) -> (usize, usize, usize, usize, usize, usize) {
        (
            self.holds_passed.load(Ordering::Relaxed),
            self.holds_failed.load(Ordering::Relaxed),
            self.rewarm_passed.load(Ordering::Relaxed),
            self.rewarm_failed.load(Ordering::Relaxed),
            self.spec_fwd_passed.load(Ordering::Relaxed),
            self.spec_fwd_failed.load(Ordering::Relaxed),
        )
    }
}

/// One ordered chain of transactions assigned to a single parallel worker lane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxLane {
    /// Block transaction indices (`0..N`) executed sequentially within this lane.
    pub tx_indices: Vec<usize>,
    /// Cumulative transaction gas limit of this lane (used for LPT scheduling).
    pub total_gas: u64,
}

/// Whole-block parallel execution schedule shared by speculative Block-STM and EIP-7928 BAL
/// execution.
///
/// Each wave in [`Self::waves`] contains independent [`TxLane`]s ordered longest-processing-time
/// first (`total_gas` descending, then earliest `tx_index` ascending for determinism).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockExecutionPlan {
    pub waves: Vec<Vec<TxLane>>,
    pub total_txs: usize,
}

impl BlockExecutionPlan {
    /// Builds an LPT-ordered execution permutation of `0..tx_gas_limits.len()` for BAL-seeded
    /// parallel execution (where every transaction's exact pre-state is supplied by the BAL so
    /// all transactions form one embarrassingly parallel wave).
    pub fn lpt_order(tx_gas_limits: &[u64]) -> Vec<usize> {
        let mut order: Vec<usize> = (0..tx_gas_limits.len()).collect();
        order.sort_unstable_by(|&a, &b| {
            tx_gas_limits[b]
                .cmp(&tx_gas_limits[a])
                .then_with(|| a.cmp(&b))
        });
        order
    }

    /// Groups transactions into same-sender nonce-chain lanes for speculative Block-STM execution
    /// (current Mainnet without BAL), ordered by LPT gas weight within each priority wave.
    #[cfg(feature = "rayon")]
    pub fn plan_speculative(txs_with_sender: &[(&Transaction, Address)]) -> Self {
        let mut by_sender: SeededHashMap<Address, (Vec<usize>, u64)> = SeededHashMap::default();
        for (idx, &(tx, sender)) in txs_with_sender.iter().enumerate() {
            let entry = by_sender.entry(sender).or_default();
            entry.0.push(idx);
            entry.1 = entry.1.saturating_add(tx.gas_limit());
        }
        let mut lanes: Vec<TxLane> = by_sender
            .into_values()
            .map(|(tx_indices, total_gas)| TxLane {
                tx_indices,
                total_gas,
            })
            .collect();
        lanes.sort_unstable_by(|a, b| {
            b.total_gas
                .cmp(&a.total_gas)
                .then_with(|| a.tx_indices.first().cmp(&b.tx_indices.first()))
        });
        Self {
            waves: if lanes.is_empty() {
                Vec::new()
            } else {
                vec![lanes]
            },
            total_txs: txs_with_sender.len(),
        }
    }

    /// Whole-block EIP-7928 BAL dependency planner.
    ///
    /// Given a validated [`BlockAccessList`] and per-tx gas limits:
    /// - When `use_bal_prestate_seeding == true` (standard Amsterdam+ BAL validation where every
    ///   tx reads its exact pre-tx values from `LazyBalCursor`), every transaction is mutually
    ///   independent and scheduled in one LPT-ordered wave.
    /// - When `use_bal_prestate_seeding == false` (write-conflict wave scheduling for
    ///   state-forwarding / speculative lane planning alongside commit-time read validation),
    ///   builds the exact DAG of write dependencies across `storage_changes`, `nonce_changes`,
    ///   `code_changes`, and `balance_changes` (conservatively retaining all `balance_changes`,
    ///   including `coinbase`, since a BAL alone does not distinguish fee credits from direct
    ///   ETH transfers or coinbase-originated spends), computes exact topological longest-path
    ///   wave levels independent of account ordering, and sorts each wave LPT-first.
    #[cfg(feature = "rayon")]
    pub fn plan_from_bal(
        bal: &BlockAccessList,
        tx_gas_limits: &[u64],
        _coinbase: Address,
        use_bal_prestate_seeding: bool,
    ) -> Self {
        let n_txs = tx_gas_limits.len();
        if n_txs == 0 {
            return Self {
                waves: Vec::new(),
                total_txs: 0,
            };
        }
        if use_bal_prestate_seeding {
            let lanes = Self::lpt_order(tx_gas_limits)
                .into_iter()
                .map(|idx| TxLane {
                    tx_indices: vec![idx],
                    total_gas: tx_gas_limits[idx],
                })
                .collect();
            return Self {
                waves: vec![lanes],
                total_txs: n_txs,
            };
        }

        // Collect strictly forward dependency edges `u -> v` (u < v) from BAL write sets
        // (1-indexed tx indices in EIP-7928), then run exact topological longest-path DP so
        // transitive chains across multiple accounts are completely independent of account order.
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n_txs];
        let mut writers = Vec::new();
        let add_chain = |writers: &mut Vec<usize>, adj: &mut [Vec<usize>]| {
            writers.sort_unstable();
            writers.dedup();
            for pair in writers.windows(2) {
                adj[pair[0]].push(pair[1]);
            }
        };

        for acct in bal.accounts() {
            // Storage slots: each written slot produces exact WAW chain edges across writers.
            for sc in &acct.storage_changes {
                writers.clear();
                for ch in &sc.slot_changes {
                    let idx = ch.block_access_index as usize;
                    if idx >= 1 && idx <= n_txs {
                        writers.push(idx - 1);
                    }
                }
                if writers.len() > 1 {
                    add_chain(&mut writers, &mut adj);
                }
            }

            // Account-level metadata mutations (nonce, code, and balance). Conservatively retain
            // coinbase balance edges as well because a BAL alone cannot distinguish fee credits
            // from direct ETH transfers, SELFDESTRUCT sweeps, or coinbase-originated spends.
            writers.clear();
            for ch in &acct.nonce_changes {
                let idx = ch.block_access_index as usize;
                if idx >= 1 && idx <= n_txs {
                    writers.push(idx - 1);
                }
            }
            for ch in &acct.code_changes {
                let idx = ch.block_access_index as usize;
                if idx >= 1 && idx <= n_txs {
                    writers.push(idx - 1);
                }
            }
            for ch in &acct.balance_changes {
                let idx = ch.block_access_index as usize;
                if idx >= 1 && idx <= n_txs {
                    writers.push(idx - 1);
                }
            }
            if writers.len() > 1 {
                add_chain(&mut writers, &mut adj);
            }
        }

        // Because every edge satisfies `u < v`, iterating `0..n_txs` visits nodes in exact
        // topological order and computes the true longest dependency depth in O(V + E).
        let mut level = vec![0usize; n_txs];
        let mut max_level = 0usize;
        for u in 0..n_txs {
            let next_lvl = level[u] + 1;
            for &v in &adj[u] {
                if next_lvl > level[v] {
                    level[v] = next_lvl;
                }
            }
            if level[u] > max_level {
                max_level = level[u];
            }
        }

        let mut waves: Vec<Vec<TxLane>> = vec![Vec::new(); max_level + 1];
        for (idx, &l) in level.iter().enumerate() {
            waves[l].push(TxLane {
                tx_indices: vec![idx],
                total_gas: tx_gas_limits[idx],
            });
        }
        for wave in &mut waves {
            wave.sort_unstable_by(|a, b| {
                b.total_gas
                    .cmp(&a.total_gas)
                    .then_with(|| a.tx_indices.first().cmp(&b.tx_indices.first()))
            });
        }
        waves.retain(|w| !w.is_empty());

        Self {
            waves,
            total_txs: n_txs,
        }
    }
}

#[cfg(all(test, feature = "rayon"))]
mod tests {
    use super::*;
    use ethrex_common::U256;
    use ethrex_common::types::block_access_list::{
        AccountChanges, BalanceChange, NonceChange, SlotChange, StorageChange,
    };

    #[test]
    fn circuit_breaker_trips_on_consecutive_conflict_chain() {
        let cb = ConflictCircuitBreaker::default();
        for i in 0..CIRCUIT_BREAKER_MIN_SAMPLES - 1 {
            let tr = cb.record_outcome(false, false, false);
            assert!(!tr.newly_tripped, "should not trip at sample {}", i + 1);
            assert!(!cb.is_tripped());
            if i + 1 == REEXEC_BREAKER_MIN_SAMPLES {
                assert!(tr.newly_reexec_tripped);
                assert!(cb.is_reexec_tripped());
                assert_eq!(cb.dynamic_max_rewarms(3), 0);
            }
        }
        let tr = cb.record_outcome(false, false, false);
        assert!(tr.newly_tripped);
        assert!(cb.is_tripped());
        assert!(cb.is_reexec_tripped());
        assert_eq!(cb.dynamic_max_rewarms(3), 0);
    }

    #[test]
    fn circuit_breaker_does_not_false_trip_on_mixed_block() {
        let cb = ConflictCircuitBreaker::default();
        // 30% reuse / 70% conflicts across 200 txs (representative of mixed Mainnet blocks)
        // must NOT trip the full-block circuit breaker.
        for i in 0..200 {
            cb.record_outcome(i % 10 < 3, false, false);
        }
        assert!(!cb.is_tripped());
        // Even a 60-tx conflict burst after 40 hits stays below 90% global conflict rate.
        let cb2 = ConflictCircuitBreaker::default();
        for _ in 0..40 {
            cb2.record_outcome(true, false, false);
        }
        for _ in 0..60 {
            cb2.record_outcome(false, false, false);
        }
        assert!(!cb2.is_tripped());
    }

    #[test]
    fn circuit_breaker_throttles_spec_fwd_and_wave2_independently() {
        let cb = ConflictCircuitBreaker::default();
        // 3 hits + 13 misses on spec_fwd -> >80% miss over 16 samples trips spec_fwd_throttled
        // without tripping Level-1 or Level-2 if overall hits are healthy.
        for _ in 0..40 {
            cb.record_outcome(true, false, false);
        }
        for _ in 0..3 {
            cb.record_outcome(true, false, true);
        }
        for i in 0..13 {
            let tr = cb.record_outcome(false, false, true);
            if i < 12 {
                assert!(!tr.newly_throttled_spec_fwd);
            } else {
                assert!(tr.newly_throttled_spec_fwd);
            }
            if i % 2 == 1 {
                cb.record_outcome(true, false, false);
            }
        }
        assert!(cb.is_spec_fwd_throttled());
        assert!(!cb.is_reexec_tripped());
        assert!(!cb.is_tripped());

        // 4 hits + 28 misses on Wave 2 -> 87.5% miss over 32 samples caps dynamic_max_rewarms to 1.
        for _ in 0..4 {
            cb.record_outcome(true, true, false);
        }
        for i in 0..28 {
            let tr = cb.record_outcome(false, true, false);
            if i == 27 {
                assert!(tr.newly_throttled_wave2);
            }
            cb.record_outcome(true, false, false);
        }
        assert!(cb.is_wave2_throttled());
        assert_eq!(cb.dynamic_max_rewarms(3), 1);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn bal_planner_handles_transitive_multi_account_chains_order_independently() {
        let coinbase = Address::from_low_u64_be(0xc01b);
        let acct_early = Address::from_low_u64_be(0x0001);
        let acct_late = Address::from_low_u64_be(0xffff);
        let mut bal = BlockAccessList::default();
        // Account listed FIRST connects tx 1 -> tx 2; account listed SECOND connects tx 0 -> tx 1.
        // Exact topological DP must assign wave 0: [0], wave 1: [1], wave 2: [2].
        bal.add_account_changes(AccountChanges {
            address: acct_early,
            storage_changes: vec![SlotChange {
                slot: U256::from(1u64),
                slot_changes: vec![
                    StorageChange {
                        block_access_index: 2,
                        post_value: U256::from(1u64),
                    },
                    StorageChange {
                        block_access_index: 3,
                        post_value: U256::from(2u64),
                    },
                ],
            }],
            ..Default::default()
        });
        bal.add_account_changes(AccountChanges {
            address: acct_late,
            storage_changes: vec![SlotChange {
                slot: U256::from(2u64),
                slot_changes: vec![
                    StorageChange {
                        block_access_index: 1,
                        post_value: U256::from(10u64),
                    },
                    StorageChange {
                        block_access_index: 2,
                        post_value: U256::from(20u64),
                    },
                ],
            }],
            ..Default::default()
        });

        let gas = [100_000, 100_000, 100_000];
        let plan = BlockExecutionPlan::plan_from_bal(&bal, &gas, coinbase, false);
        assert_eq!(plan.waves.len(), 3);
        assert_eq!(plan.waves[0][0].tx_indices, vec![0]);
        assert_eq!(plan.waves[1][0].tx_indices, vec![1]);
        assert_eq!(plan.waves[2][0].tx_indices, vec![2]);
    }

    #[test]
    fn circuit_breaker_trips_when_threshold_sample_is_a_hit() {
        // 63 failures followed by 1 hit still reaches 64 samples with <= 2 hits -> MUST trip Level 2.
        let cb = ConflictCircuitBreaker::default();
        for _ in 0..(CIRCUIT_BREAKER_MIN_SAMPLES - 1) {
            cb.record_outcome(false, false, false);
        }
        assert!(!cb.is_tripped());
        let tr = cb.record_outcome(true, false, false);
        assert!(tr.newly_tripped);
        assert!(cb.is_tripped());

        // 15 spec_fwd failures + 1 spec_fwd hit reaches 16 samples at 93.75% miss -> MUST throttle.
        let cb2 = ConflictCircuitBreaker::default();
        for _ in 0..(SPEC_FWD_THROTTLE_MIN_SAMPLES - 1) {
            cb2.record_outcome(false, false, true);
        }
        assert!(!cb2.is_spec_fwd_throttled());
        let tr2 = cb2.record_outcome(true, false, true);
        assert!(tr2.newly_throttled_spec_fwd);
        assert!(cb2.is_spec_fwd_throttled());

        // 31 Wave-2 failures + 1 Wave-2 hit reaches 32 samples at 96.9% miss -> MUST throttle.
        let cb3 = ConflictCircuitBreaker::default();
        for _ in 0..(WAVE2_THROTTLE_MIN_SAMPLES - 1) {
            cb3.record_outcome(false, true, false);
        }
        assert!(!cb3.is_wave2_throttled());
        let tr3 = cb3.record_outcome(true, true, false);
        assert!(tr3.newly_throttled_wave2);
        assert!(cb3.is_wave2_throttled());
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn bal_planner_builds_exact_lpt_and_dependency_waves() {
        let coinbase = Address::from_low_u64_be(0xc01b);
        let contract = Address::from_low_u64_be(0x1111);
        let sender_a = Address::from_low_u64_be(0xaaaa);
        let mut bal = BlockAccessList::default();
        // tx 0 and tx 2 write the same storage slot -> tx 2 must be in wave >= 1.
        // tx 1 is independent -> wave 0 alongside tx 0.
        // tx 3 shares sender_a nonce chain with tx 0 -> wave >= 1.
        bal.add_account_changes(AccountChanges {
            address: contract,
            storage_changes: vec![SlotChange {
                slot: U256::from(1u64),
                slot_changes: vec![
                    StorageChange {
                        block_access_index: 1,
                        post_value: U256::from(10u64),
                    },
                    StorageChange {
                        block_access_index: 3,
                        post_value: U256::from(20u64),
                    },
                ],
            }],
            ..Default::default()
        });
        bal.add_account_changes(AccountChanges {
            address: sender_a,
            nonce_changes: vec![
                NonceChange {
                    block_access_index: 1,
                    post_nonce: 1,
                },
                NonceChange {
                    block_access_index: 4,
                    post_nonce: 2,
                },
            ],
            ..Default::default()
        });

        let gas = [100_000, 500_000, 300_000, 200_000];
        let seeded_plan = BlockExecutionPlan::plan_from_bal(&bal, &gas, coinbase, true);
        assert_eq!(seeded_plan.waves.len(), 1);
        let seeded_order: Vec<usize> = seeded_plan.waves[0]
            .iter()
            .flat_map(|l| l.tx_indices.iter().copied())
            .collect();
        assert_eq!(seeded_order, vec![1, 2, 3, 0]);

        let dep_plan = BlockExecutionPlan::plan_from_bal(&bal, &gas, coinbase, false);
        assert_eq!(dep_plan.waves.len(), 2);
        let wave0: Vec<usize> = dep_plan.waves[0]
            .iter()
            .flat_map(|l| l.tx_indices.iter().copied())
            .collect();
        let wave1: Vec<usize> = dep_plan.waves[1]
            .iter()
            .flat_map(|l| l.tx_indices.iter().copied())
            .collect();
        // Wave 0 has tx 1 (500k) and tx 0 (100k), LPT-ordered; Wave 1 has tx 2 (300k) and tx 3 (200k).
        assert_eq!(wave0, vec![1, 0]);
        assert_eq!(wave1, vec![2, 3]);

        // Two otherwise independent transactions connected ONLY by coinbase balance changes
        // (e.g., direct ETH transfer to coinbase followed by a coinbase-originated spend) MUST
        // form 2 unseeded dependency waves and 1 seeded wave.
        let mut cb_only_bal = BlockAccessList::default();
        cb_only_bal.add_account_changes(AccountChanges {
            address: coinbase,
            balance_changes: vec![
                BalanceChange {
                    block_access_index: 1,
                    post_balance: U256::from(500u64),
                },
                BalanceChange {
                    block_access_index: 2,
                    post_balance: U256::from(300u64),
                },
            ],
            ..Default::default()
        });
        let cb_only_unseeded =
            BlockExecutionPlan::plan_from_bal(&cb_only_bal, &[100_000, 100_000], coinbase, false);
        assert_eq!(cb_only_unseeded.waves.len(), 2);
        assert_eq!(cb_only_unseeded.waves[0][0].tx_indices, vec![0]);
        assert_eq!(cb_only_unseeded.waves[1][0].tx_indices, vec![1]);
        let cb_only_seeded =
            BlockExecutionPlan::plan_from_bal(&cb_only_bal, &[100_000, 100_000], coinbase, true);
        assert_eq!(cb_only_seeded.waves.len(), 1);
    }
}
