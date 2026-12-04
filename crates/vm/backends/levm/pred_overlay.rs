//! Live predicted-write visibility across Wave-1, head workers, and Wave-2.
//!
//! When a warmer worker finishes transaction `p`, it publishes `p`'s predicted storage, account,
//! and bytecode writes into [`PredictedOverlay`] keyed by transaction position `p`. Later
//! transactions `pos > p` in Wave-1, head workers, and Wave-2 can immediately execute against
//! those predicted writes via [`PredictedOverlayDb`] (`[committed_txs .. pos)`) before Core 0
//! commits `p`.
//!
//! Security & resource bounds: all maps use collision-resistant [`SeededHashMap`], shard
//! selection mixes every key byte with a per-process randomized seed, and atomic per-block
//! version/bytecode budgets plus committed-prefix reclamation bound memory.
//!
//! Soundness: [`PredictedOverlayDb`] sets `read_predicted` whenever any read is satisfied from
//! uncommitted [`PredictedOverlay`]; `WarmedTx::capture` then records `base_is_parent_store = false`
//! so Core 0's `holds()` verifies every read against canonical `db` and `db.store` before reuse.

use super::*;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::{OnceLock, RwLock};

const PRED_SHARDS: usize = 32;
/// Per-block cap on retained speculative account versions across all shards.
const MAX_PRED_ACCOUNT_VERSIONS: usize = 16_384;
/// Per-block cap on retained speculative storage-slot versions across all shards.
const MAX_PRED_SLOT_VERSIONS: usize = 65_536;
/// Per-block cap (8 MiB) on retained speculative deployed bytecodes.
const MAX_PRED_CODE_BYTES: usize = 8 * 1024 * 1024;

#[inline]
fn shard_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(0x9e37_79b9_7f4a_7c15);
        h.finish()
    })
}

#[inline(always)]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline(always)]
fn shard_addr(addr: &Address) -> usize {
    let w0 = u64::from_le_bytes([
        addr.0[0], addr.0[1], addr.0[2], addr.0[3], addr.0[4], addr.0[5], addr.0[6], addr.0[7],
    ]);
    let w1 = u64::from_le_bytes([
        addr.0[8], addr.0[9], addr.0[10], addr.0[11], addr.0[12], addr.0[13], addr.0[14],
        addr.0[15],
    ]);
    let w2 = u32::from_le_bytes([addr.0[16], addr.0[17], addr.0[18], addr.0[19]]) as u64;
    let s = shard_seed();
    (mix64(w0 ^ s) ^ mix64(w1.wrapping_add(s)) ^ mix64(w2.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ s))
        as usize
        & (PRED_SHARDS - 1)
}

#[inline(always)]
fn shard_slot(addr: &Address, key: &H256) -> usize {
    let a0 = u64::from_le_bytes([
        addr.0[0], addr.0[1], addr.0[2], addr.0[3], addr.0[4], addr.0[5], addr.0[6], addr.0[7],
    ]);
    let a1 = u64::from_le_bytes([
        addr.0[8], addr.0[9], addr.0[10], addr.0[11], addr.0[12], addr.0[13], addr.0[14],
        addr.0[15],
    ]);
    let a2 = u32::from_le_bytes([addr.0[16], addr.0[17], addr.0[18], addr.0[19]]) as u64;
    let k0 = u64::from_le_bytes([
        key.0[0], key.0[1], key.0[2], key.0[3], key.0[4], key.0[5], key.0[6], key.0[7],
    ]);
    let k1 = u64::from_le_bytes([
        key.0[8], key.0[9], key.0[10], key.0[11], key.0[12], key.0[13], key.0[14], key.0[15],
    ]);
    let k2 = u64::from_le_bytes([
        key.0[16], key.0[17], key.0[18], key.0[19], key.0[20], key.0[21], key.0[22], key.0[23],
    ]);
    let k3 = u64::from_le_bytes([
        key.0[24], key.0[25], key.0[26], key.0[27], key.0[28], key.0[29], key.0[30], key.0[31],
    ]);
    let s = shard_seed();
    (mix64(a0 ^ k0 ^ s)
        ^ mix64(a1 ^ k1.wrapping_add(s))
        ^ mix64(a2 ^ k2 ^ s.rotate_left(17))
        ^ mix64(k3.wrapping_add(s.rotate_left(31)))) as usize
        & (PRED_SHARDS - 1)
}

#[inline]
fn try_reserve_budget(counter: &AtomicUsize, add: usize, budget: usize) -> bool {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let Some(next) = cur.checked_add(add) else {
            return false;
        };
        if next > budget {
            return false;
        }
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
}

/// Prunes entries `< min_ver`, then inserts or updates `(ver, val)` subject to atomic `budget`.
/// Returns `true` iff `(ver, val)` is stored in `vec`.
fn upsert_ver<T>(
    vec: &mut Vec<(u32, T)>,
    ver: u32,
    val: T,
    min_ver: u32,
    counter: &AtomicUsize,
    budget: usize,
) -> bool {
    if min_ver > 0 && !vec.is_empty() {
        let drop_n = vec.partition_point(|&(v, _)| v < min_ver);
        if drop_n > 0 {
            vec.drain(..drop_n);
            counter.fetch_sub(drop_n, Ordering::AcqRel);
        }
    }
    if vec.last().is_none_or(|(v, _)| *v < ver) {
        if !try_reserve_budget(counter, 1, budget) {
            return false;
        }
        vec.push((ver, val));
        return true;
    }
    match vec.binary_search_by_key(&ver, |(v, _)| *v) {
        Ok(pos) => {
            vec[pos].1 = val;
            true
        }
        Err(pos) => {
            if !try_reserve_budget(counter, 1, budget) {
                return false;
            }
            vec.insert(pos, (ver, val));
            true
        }
    }
}

/// Removes `ver` (and any committed prefix `< min_ver`) from `vec`, updating `counter`.
fn remove_ver<T>(vec: &mut Vec<(u32, T)>, ver: u32, min_ver: u32, counter: &AtomicUsize) {
    if min_ver > 0 && !vec.is_empty() {
        let drop_n = vec.partition_point(|&(v, _)| v < min_ver);
        if drop_n > 0 {
            vec.drain(..drop_n);
            counter.fetch_sub(drop_n, Ordering::AcqRel);
        }
    }
    if let Ok(pos) = vec.binary_search_by_key(&ver, |(v, _)| *v) {
        vec.remove(pos);
        counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Linear O(N + M) scan invoking `on_removed` for every key present in sorted `old_keys`
/// that is absent from sorted `new_entries` (ordered by `new_key`).
fn for_each_removed_sorted<K: Ord + Copy, E>(
    old_keys: &[K],
    new_entries: &[E],
    new_key: impl Fn(&E) -> K,
    mut on_removed: impl FnMut(K),
) {
    let mut j = 0usize;
    for &old in old_keys {
        while j < new_entries.len() && new_key(&new_entries[j]) < old {
            j += 1;
        }
        if j < new_entries.len() && new_key(&new_entries[j]) == old {
            j += 1;
        } else {
            on_removed(old);
        }
    }
}

#[inline]
fn lookup_range<T: Copy>(vec: &[(u32, T)], min_ver: u32, max_ver_excl: u32) -> Option<T> {
    if let Some(&(v, val)) = vec.last()
        && v < max_ver_excl
    {
        return (v >= min_ver).then_some(val);
    }
    let idx = vec.partition_point(|&(v, _)| v < max_ver_excl);
    let &(v, val) = vec.get(idx.checked_sub(1)?)?;
    (v >= min_ver).then_some(val)
}

/// Compact, key-sorted snapshot of a warmed transaction's predicted writes extracted off the slot
/// mutex so [`PredictedOverlay::publish_writes`] never extends Core 0's wait on `entry.slot`.
pub(super) struct PredictedWrites {
    accounts: Vec<(Address, OverlayAccount)>,
    slots: Vec<((Address, H256), U256)>,
    codes: Vec<Code>,
}

impl PredictedWrites {
    pub(super) fn from_warmed(warmed: &WarmedTx) -> Option<Self> {
        if warmed.accounts.is_empty() && warmed.slots.is_empty() && warmed.codes.is_empty() {
            return None;
        }
        let mut accounts: Vec<(Address, OverlayAccount)> = warmed
            .accounts
            .iter()
            .map(|w| {
                (
                    w.address,
                    OverlayAccount {
                        nonce: w.after.info.nonce,
                        balance: w.after.info.balance,
                        code_hash: w.after.info.code_hash,
                        has_storage: w.after.has_storage,
                        exists: w.after.exists,
                        destroyed: false,
                    },
                )
            })
            .collect();
        accounts.sort_unstable_by_key(|(addr, _)| *addr);
        // `warmed.slots` is already sorted by `(address, key)` in `WarmedTx::capture`; keep a
        // defensive sort only if out of order (e.g. manually constructed test fixtures).
        let mut slots: Vec<((Address, H256), U256)> = warmed
            .slots
            .iter()
            .map(|s| ((s.address, s.key), s.after))
            .collect();
        if !slots.is_sorted_by_key(|(k, _)| *k) {
            slots.sort_unstable_by_key(|(k, _)| *k);
        }
        let codes = warmed.codes.clone();
        Some(Self {
            accounts,
            slots,
            codes,
        })
    }
}

#[derive(Default)]
struct PublishedKeys {
    reclaimed: bool,
    has_seen_gen: bool,
    generation: u32,
    accounts: Vec<Address>,
    slots: Vec<(Address, H256)>,
}

type AccountShard = RwLock<SeededHashMap<Address, Vec<(u32, OverlayAccount)>>>;
type SlotShard = RwLock<SeededHashMap<(Address, H256), Vec<(u32, U256)>>>;

/// Sharded, position-versioned speculative write overlay shared across all warmer threads of a
/// single block. Every shard lock inside [`PredictedOverlay`] is a leaf lock (never nests any
/// other lock); `pos_keys[pos]` is only acquired after `entry.slot` is released, and `overlay.log`
/// is never held while acquiring any [`PredictedOverlay`] lock.
pub(super) struct PredictedOverlay {
    pub(super) epoch: AtomicU64,
    accounts: [AccountShard; PRED_SHARDS],
    slots: [SlotShard; PRED_SHARDS],
    codes: RwLock<SeededHashMap<H256, Code>>,
    has_codes: AtomicBool,
    account_versions: AtomicUsize,
    slot_versions: AtomicUsize,
    code_bytes: AtomicUsize,
    account_budget: usize,
    slot_budget: usize,
    reclaimed_upto: AtomicUsize,
    pos_keys: Box<[Mutex<PublishedKeys>]>,
    pos_has_writes: Box<[AtomicBool]>,
}

impl PredictedOverlay {
    pub(super) fn new(transactions: usize) -> Self {
        Self::with_budgets(
            transactions,
            MAX_PRED_ACCOUNT_VERSIONS,
            MAX_PRED_SLOT_VERSIONS,
        )
    }

    pub(super) fn with_budgets(
        transactions: usize,
        account_budget: usize,
        slot_budget: usize,
    ) -> Self {
        Self {
            epoch: AtomicU64::new(0),
            accounts: std::array::from_fn(|_| RwLock::new(SeededHashMap::default())),
            slots: std::array::from_fn(|_| RwLock::new(SeededHashMap::default())),
            codes: RwLock::new(SeededHashMap::default()),
            has_codes: AtomicBool::new(false),
            account_versions: AtomicUsize::new(0),
            slot_versions: AtomicUsize::new(0),
            code_bytes: AtomicUsize::new(0),
            account_budget,
            slot_budget,
            reclaimed_upto: AtomicUsize::new(0),
            pos_keys: (0..transactions)
                .map(|_| Mutex::new(PublishedKeys::default()))
                .collect(),
            pos_has_writes: (0..transactions).map(|_| AtomicBool::new(false)).collect(),
        }
    }

    #[inline]
    pub(super) fn has_published(&self, pos: usize) -> bool {
        self.pos_has_writes
            .get(pos)
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn remove_account_ver(&self, addr: Address, ver: u32, min_ver: u32) {
        let shard = shard_addr(&addr);
        let mut map = self.accounts[shard]
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(vec) = map.get_mut(&addr) {
            remove_ver(vec, ver, min_ver, &self.account_versions);
            if vec.is_empty() {
                map.remove(&addr);
            }
        }
    }

    fn remove_slot_ver(&self, addr: Address, key: H256, ver: u32, min_ver: u32) {
        let shard = shard_slot(&addr, &key);
        let mut map = self.slots[shard]
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(vec) = map.get_mut(&(addr, key)) {
            remove_ver(vec, ver, min_ver, &self.slot_versions);
            if vec.is_empty() {
                map.remove(&(addr, key));
            }
        }
    }

    /// Reclaims predicted entries from committed positions `< committed_txs` so untouched keys
    /// from earlier transactions cannot permanently occupy version budgets. Marks every swept
    /// position `reclaimed = true` under `pos_keys[pos]` so a delayed publisher holding an older
    /// `committed_txs` snapshot cannot repopulate it afterward.
    fn reclaim_committed(&self, committed_txs: usize) {
        let target = committed_txs.min(self.pos_keys.len());
        let start = self.reclaimed_upto.fetch_max(target, Ordering::AcqRel);
        if target <= start {
            return;
        }
        let min_ver = u32::try_from(target).unwrap_or(u32::MAX);
        for pos in start..target {
            let ver = u32::try_from(pos).unwrap_or(u32::MAX);
            let mut prev = self.pos_keys[pos]
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            prev.reclaimed = true;
            if !prev.accounts.is_empty() || !prev.slots.is_empty() {
                for addr in prev.accounts.drain(..) {
                    self.remove_account_ver(addr, ver, min_ver);
                }
                for (addr, key) in prev.slots.drain(..) {
                    self.remove_slot_ver(addr, key, ver, min_ver);
                }
                prev.accounts = Vec::new();
                prev.slots = Vec::new();
            }
            self.pos_has_writes[pos].store(false, Ordering::Release);
        }
    }

    /// Replaces position `pos`'s predicted write set for `generation`, removing any obsolete
    /// keys left over from an earlier execution of `pos` in linear O(N + M) time and pruning
    /// committed versions below `committed_txs`. Returns `(should_wake_wave2, new_epoch)`.
    pub(super) fn publish_writes(
        &self,
        pos: usize,
        generation: u32,
        writes: PredictedWrites,
        committed_txs: usize,
    ) -> (bool, u64) {
        let Some(pos_lock) = self.pos_keys.get(pos) else {
            return (false, 0);
        };
        if pos < committed_txs {
            return (false, 0);
        }
        // Reclaim committed positions before touching shards if either budget is near capacity
        // (and before acquiring `pos_lock` so we never hold two `pos_keys` locks at once).
        if committed_txs > self.reclaimed_upto.load(Ordering::Acquire)
            && (self
                .account_versions
                .load(Ordering::Relaxed)
                .saturating_add(writes.accounts.len())
                > self.account_budget
                || self
                    .slot_versions
                    .load(Ordering::Relaxed)
                    .saturating_add(writes.slots.len())
                    > self.slot_budget)
        {
            self.reclaim_committed(committed_txs);
        }

        let ver = u32::try_from(pos).unwrap_or(u32::MAX);
        let min_ver = u32::try_from(committed_txs).unwrap_or(u32::MAX);
        let mut prev = pos_lock.lock().unwrap_or_else(PoisonError::into_inner);
        if prev.reclaimed || (prev.has_seen_gen && generation < prev.generation) {
            return (false, 0);
        }

        let mut removed_any_slot = false;
        let mut removed_any = false;
        for_each_removed_sorted(
            &prev.accounts,
            &writes.accounts,
            |(addr, _)| *addr,
            |old_addr| {
                self.remove_account_ver(old_addr, ver, min_ver);
                removed_any = true;
            },
        );
        for_each_removed_sorted(
            &prev.slots,
            &writes.slots,
            |(k, _)| *k,
            |(old_addr, old_key)| {
                self.remove_slot_ver(old_addr, old_key, ver, min_ver);
                removed_any = true;
                removed_any_slot = true;
            },
        );

        let mut new_accounts = Vec::new();
        let mut stored_any = false;
        for (addr, acct) in writes.accounts {
            let shard = shard_addr(&addr);
            let mut map = self.accounts[shard]
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let stored = upsert_ver(
                map.entry(addr).or_default(),
                ver,
                acct,
                min_ver,
                &self.account_versions,
                self.account_budget,
            );
            if stored {
                new_accounts.push(addr);
                stored_any = true;
            } else if map.get(&addr).is_some_and(Vec::is_empty) {
                map.remove(&addr);
            }
        }

        let mut new_slots = Vec::new();
        let mut stored_any_slot = false;
        for ((addr, key), val) in writes.slots {
            let shard = shard_slot(&addr, &key);
            let mut map = self.slots[shard]
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let stored = upsert_ver(
                map.entry((addr, key)).or_default(),
                ver,
                val,
                min_ver,
                &self.slot_versions,
                self.slot_budget,
            );
            if stored {
                new_slots.push((addr, key));
                stored_any = true;
                stored_any_slot = true;
            } else if map.get(&(addr, key)).is_some_and(Vec::is_empty) {
                map.remove(&(addr, key));
            }
        }

        let mut stored_any_code = false;
        if !writes.codes.is_empty() {
            let mut codes = self.codes.write().unwrap_or_else(PoisonError::into_inner);
            for code in writes.codes {
                if let std::collections::hash_map::Entry::Vacant(e) = codes.entry(code.hash)
                    && try_reserve_budget(&self.code_bytes, code.size(), MAX_PRED_CODE_BYTES)
                {
                    e.insert(code);
                    stored_any = true;
                    stored_any_code = true;
                }
            }
            if stored_any_code {
                self.has_codes.store(true, Ordering::Release);
            }
        }

        prev.has_seen_gen = true;
        prev.generation = generation;
        prev.accounts = new_accounts;
        prev.slots = new_slots;
        let has_now = !prev.accounts.is_empty() || !prev.slots.is_empty();
        self.pos_has_writes[pos].store(has_now, Ordering::Release);
        drop(prev);

        if !stored_any && !removed_any {
            return (false, 0);
        }
        let new_epoch = self.epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        (
            stored_any_slot || stored_any_code || removed_any_slot,
            new_epoch,
        )
    }

    /// Invalidates any predicted writes previously published for `pos` when a re-warm fails,
    /// reverts into an uncapturable state, or aborts, and always records `generation` so a
    /// delayed older publisher cannot install stale writes afterward. Returns
    /// `(should_wake_wave2, new_epoch)`.
    pub(super) fn clear_position(
        &self,
        pos: usize,
        generation: u32,
        committed_txs: usize,
    ) -> (bool, u64) {
        let Some(pos_lock) = self.pos_keys.get(pos) else {
            return (false, 0);
        };
        let mut prev = pos_lock.lock().unwrap_or_else(PoisonError::into_inner);
        if prev.reclaimed || (prev.has_seen_gen && generation < prev.generation) {
            return (false, 0);
        }
        prev.has_seen_gen = true;
        prev.generation = generation;
        if prev.accounts.is_empty() && prev.slots.is_empty() {
            prev.accounts = Vec::new();
            prev.slots = Vec::new();
            self.pos_has_writes[pos].store(false, Ordering::Release);
            return (false, 0);
        }
        let ver = u32::try_from(pos).unwrap_or(u32::MAX);
        let min_ver = u32::try_from(committed_txs).unwrap_or(u32::MAX);
        let had_slots = !prev.slots.is_empty();
        for old_addr in prev.accounts.drain(..) {
            self.remove_account_ver(old_addr, ver, min_ver);
        }
        for (old_addr, old_key) in prev.slots.drain(..) {
            self.remove_slot_ver(old_addr, old_key, ver, min_ver);
        }
        prev.accounts = Vec::new();
        prev.slots = Vec::new();
        self.pos_has_writes[pos].store(false, Ordering::Release);
        drop(prev);

        let new_epoch = self.epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        (had_slots, new_epoch)
    }

    #[inline]
    pub(super) fn latest_account(
        &self,
        addr: Address,
        min_pos: usize,
        max_pos_excl: usize,
    ) -> Option<OverlayAccount> {
        if max_pos_excl <= min_pos || self.epoch.load(Ordering::Acquire) == 0 {
            return None;
        }
        let shard = shard_addr(&addr);
        let map = self.accounts[shard]
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let vec = map.get(&addr)?;
        lookup_range(
            vec,
            u32::try_from(min_pos).unwrap_or(u32::MAX),
            u32::try_from(max_pos_excl).unwrap_or(u32::MAX),
        )
    }

    #[inline]
    pub(super) fn latest_slot(
        &self,
        addr: Address,
        key: H256,
        min_pos: usize,
        max_pos_excl: usize,
    ) -> Option<U256> {
        if max_pos_excl <= min_pos || self.epoch.load(Ordering::Acquire) == 0 {
            return None;
        }
        let shard = shard_slot(&addr, &key);
        let map = self.slots[shard]
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let vec = map.get(&(addr, key))?;
        lookup_range(
            vec,
            u32::try_from(min_pos).unwrap_or(u32::MAX),
            u32::try_from(max_pos_excl).unwrap_or(u32::MAX),
        )
    }

    /// Non-blocking account lookup returning `None` if the shard read lock is write-contended.
    #[inline]
    pub(super) fn try_latest_account(
        &self,
        addr: Address,
        min_pos: usize,
        max_pos_excl: usize,
    ) -> Option<Option<OverlayAccount>> {
        if max_pos_excl <= min_pos || self.epoch.load(Ordering::Acquire) == 0 {
            return Some(None);
        }
        let shard = shard_addr(&addr);
        let map = match self.accounts[shard].try_read() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        };
        let Some(vec) = map.get(&addr) else {
            return Some(None);
        };
        Some(lookup_range(
            vec,
            u32::try_from(min_pos).unwrap_or(u32::MAX),
            u32::try_from(max_pos_excl).unwrap_or(u32::MAX),
        ))
    }

    /// Non-blocking slot lookup returning `None` if the shard read lock is write-contended.
    #[inline]
    pub(super) fn try_latest_slot(
        &self,
        addr: Address,
        key: H256,
        min_pos: usize,
        max_pos_excl: usize,
    ) -> Option<Option<U256>> {
        if max_pos_excl <= min_pos || self.epoch.load(Ordering::Acquire) == 0 {
            return Some(None);
        }
        let shard = shard_slot(&addr, &key);
        let map = match self.slots[shard].try_read() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        };
        let Some(vec) = map.get(&(addr, key)) else {
            return Some(None);
        };
        Some(lookup_range(
            vec,
            u32::try_from(min_pos).unwrap_or(u32::MAX),
            u32::try_from(max_pos_excl).unwrap_or(u32::MAX),
        ))
    }

    /// Checks whether `warmed` (at `pos`) is stale against the layered view
    /// (`PredictedOverlay([committed_txs .. pos))` -> `CommittedOverlay(<= cid)` -> non-blocking
    /// parent cache when `!warmed.base_is_parent_store`).
    ///
    /// Uses strictly non-blocking `try_read()` across prediction shards, `overlay.log`, and the
    /// parent store cache (never holding multiple locks simultaneously) so a Wave-2 probe holding
    /// `entry.slot` never stalls Core 0 while still detecting withdrawn predictions. Returns
    /// `None` on contention so the caller defers without advancing `checked_state`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn is_warmed_stale_layered(
        &self,
        warmed: &WarmedTx,
        overlay: &CommittedOverlay,
        cid: usize,
        committed_txs: usize,
        pos: usize,
        store: &dyn Database,
        coinbase: Address,
    ) -> Option<bool> {
        let check_parent_cache = !warmed.base_is_parent_store;
        for (addr, slots) in &warmed.slot_reads {
            for &(key, before) in slots {
                let effective =
                    if let Some(val) = self.try_latest_slot(*addr, key, committed_txs, pos)? {
                        Some(val)
                    } else if cid > 0 {
                        let log = match overlay.log.try_read() {
                            Ok(guard) => guard,
                            Err(std::sync::TryLockError::WouldBlock) => return None,
                            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                        };
                        let cleared = if overlay.has_clears.load(Ordering::Acquire) {
                            log.latest_clear(*addr, cid)
                        } else {
                            None
                        };
                        if let Some((slot_cid, val)) = log.latest_slot(*addr, key, cid) {
                            Some(if cleared.is_none_or(|c| slot_cid >= c) {
                                val
                            } else {
                                U256::zero()
                            })
                        } else if cleared.is_some() {
                            Some(U256::zero())
                        } else {
                            drop(log);
                            if check_parent_cache {
                                store.try_cached_storage_value(*addr, key)?
                            } else {
                                None
                            }
                        }
                    } else if check_parent_cache {
                        store.try_cached_storage_value(*addr, key)?
                    } else {
                        None
                    };
                if let Some(val) = effective
                    && val != before
                {
                    return Some(true);
                }
            }
        }
        for read in &warmed.account_reads {
            let effective =
                if let Some(acct) = self.try_latest_account(read.address, committed_txs, pos)? {
                    Some(acct)
                } else if cid > 0 {
                    let log = match overlay.log.try_read() {
                        Ok(guard) => guard,
                        Err(std::sync::TryLockError::WouldBlock) => return None,
                        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                    };
                    log.latest_account(read.address, cid)
                } else {
                    None
                };
            if let Some(acct) = effective {
                // Match the exact `AccountState` that `PredictedOverlayDb::get_account_state`
                // serves (`OverlayAccount::to_account_state` returns default for non-existent or
                // destroyed accounts) so Wave-2 never thrashes retries on an already-default read.
                let matches = if !acct.exists || acct.destroyed {
                    read.matches_fields(0, U256::zero(), *EMPTY_KECCAK_HASH, false, false, false)
                } else {
                    read.matches_fields(
                        acct.nonce,
                        acct.balance,
                        acct.code_hash,
                        acct.has_storage,
                        acct.exists,
                        false,
                    )
                };
                if !matches {
                    return Some(true);
                }
            } else if check_parent_cache
                && let Some(state) = store.try_cached_account_state(read.address)?
            {
                let is_default = state == ethrex_common::types::AccountState::default();
                if !read.matches_fields(
                    state.nonce,
                    state.balance,
                    state.code_hash,
                    state.storage_root != *EMPTY_TRIE_HASH,
                    !is_default,
                    false,
                ) {
                    return Some(true);
                }
            }
        }
        if let Some(check) = warmed.coinbase_touch {
            let effective =
                if let Some(cb) = self.try_latest_account(coinbase, committed_txs, pos)? {
                    Some(cb)
                } else if cid > 0 {
                    let log = match overlay.log.try_read() {
                        Ok(guard) => guard,
                        Err(std::sync::TryLockError::WouldBlock) => return None,
                        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                    };
                    log.latest_account(coinbase, cid)
                } else {
                    None
                };
            if let Some(cb) = effective {
                if cb.code_hash != *EMPTY_KECCAK_HASH
                    || !cb.exists
                    || cb.balance.is_zero()
                    || (cb.nonce == 0) != check.nonce_is_zero
                    || cb.has_storage != check.has_storage
                    || cb.destroyed
                {
                    return Some(true);
                }
            } else if check_parent_cache
                && let Some(cb) = store.try_cached_account_state(coinbase)?
            {
                let exists = cb != ethrex_common::types::AccountState::default();
                if cb.code_hash != *EMPTY_KECCAK_HASH
                    || !exists
                    || cb.balance.is_zero()
                    || (cb.nonce == 0) != check.nonce_is_zero
                    || (cb.storage_root != *EMPTY_TRIE_HASH) != check.has_storage
                {
                    return Some(true);
                }
            }
        }
        Some(false)
    }
}

/// Layered database view with live predicted-write visibility:
/// `PredictedOverlay([committed_txs .. max_pos))` -> `CommittedOverlay(<= snap_id)` -> `base`.
pub(super) struct PredictedOverlayDb {
    base: Arc<dyn Database>,
    committed: Arc<CommittedOverlay>,
    snap_id: usize,
    committed_txs: usize,
    predicted: Arc<PredictedOverlay>,
    max_pos: usize,
    read_predicted: AtomicBool,
}

impl PredictedOverlayDb {
    pub(super) fn new(
        base: Arc<dyn Database>,
        committed: Arc<CommittedOverlay>,
        snap_id: usize,
        committed_txs: usize,
        predicted: Arc<PredictedOverlay>,
        max_pos: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            base,
            committed,
            snap_id,
            committed_txs,
            predicted,
            max_pos,
            read_predicted: AtomicBool::new(false),
        })
    }

    #[inline]
    pub(super) fn read_predicted(&self) -> bool {
        self.read_predicted.load(Ordering::Relaxed)
    }
}

impl Database for PredictedOverlayDb {
    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError> {
        if let Some(acct) = self
            .predicted
            .latest_account(address, self.committed_txs, self.max_pos)
        {
            self.read_predicted.store(true, Ordering::Relaxed);
            return Ok(acct.to_account_state());
        }
        if self.snap_id > 0
            && let Ok(log) = self.committed.log.read()
            && let Some(acct) = log.latest_account(address, self.snap_id)
        {
            return Ok(acct.to_account_state());
        }
        self.base.get_account_state(address)
    }

    fn get_storage_value(
        &self,
        address: Address,
        key: H256,
    ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
        if let Some(val) =
            self.predicted
                .latest_slot(address, key, self.committed_txs, self.max_pos)
        {
            self.read_predicted.store(true, Ordering::Relaxed);
            return Ok(val);
        }
        if self.snap_id > 0
            && let Ok(log) = self.committed.log.read()
        {
            let cleared = if self.committed.has_clears.load(Ordering::Acquire) {
                log.latest_clear(address, self.snap_id)
            } else {
                None
            };
            if let Some((slot_cid, val)) = log.latest_slot(address, key, self.snap_id) {
                return Ok(if cleared.is_none_or(|c| slot_cid >= c) {
                    val
                } else {
                    U256::zero()
                });
            }
            if cleared.is_some() {
                return Ok(U256::zero());
            }
        }
        self.base.get_storage_value(address, key)
    }

    fn get_block_hash(
        &self,
        block_number: u64,
    ) -> Result<H256, ethrex_levm::errors::DatabaseError> {
        self.base.get_block_hash(block_number)
    }

    fn get_chain_config(
        &self,
    ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError> {
        self.base.get_chain_config()
    }

    fn get_account_code(
        &self,
        code_hash: H256,
    ) -> Result<Code, ethrex_levm::errors::DatabaseError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if self.predicted.has_codes.load(Ordering::Acquire)
            && let Ok(codes) = self.predicted.codes.read()
            && let Some(code) = codes.get(&code_hash)
        {
            self.read_predicted.store(true, Ordering::Relaxed);
            return Ok(code.clone());
        }
        if self.snap_id > 0
            && self.committed.has_codes.load(Ordering::Acquire)
            && let Ok(log) = self.committed.log.read()
            && let Some(code) = log.codes.get(&code_hash)
        {
            return Ok(code.clone());
        }
        self.base.get_account_code(code_hash)
    }

    fn get_code_metadata(
        &self,
        code_hash: H256,
    ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError> {
        if code_hash != *EMPTY_KECCAK_HASH {
            if self.predicted.has_codes.load(Ordering::Acquire)
                && let Ok(codes) = self.predicted.codes.read()
                && let Some(code) = codes.get(&code_hash)
            {
                self.read_predicted.store(true, Ordering::Relaxed);
                return Ok(ethrex_common::types::CodeMetadata {
                    length: u64::try_from(code.len()).unwrap_or(u64::MAX),
                });
            }
            if self.snap_id > 0
                && self.committed.has_codes.load(Ordering::Acquire)
                && let Ok(log) = self.committed.log.read()
                && let Some(code) = log.codes.get(&code_hash)
            {
                return Ok(ethrex_common::types::CodeMetadata {
                    length: u64::try_from(code.len()).unwrap_or(u64::MAX),
                });
            }
        }
        self.base.get_code_metadata(code_hash)
    }

    fn precompile_cache(&self) -> Option<&ethrex_levm::precompiles::PrecompileCache> {
        self.base.precompile_cache()
    }

    fn cached_account_state(&self, address: Address) -> Option<ethrex_common::types::AccountState> {
        if let Some(acct) = self
            .predicted
            .latest_account(address, self.committed_txs, self.max_pos)
        {
            self.read_predicted.store(true, Ordering::Relaxed);
            return Some(acct.to_account_state());
        }
        if self.snap_id > 0
            && let Ok(log) = self.committed.log.read()
            && let Some(acct) = log.latest_account(address, self.snap_id)
        {
            return Some(acct.to_account_state());
        }
        self.base.cached_account_state(address)
    }

    fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
        if let Some(val) =
            self.predicted
                .latest_slot(address, key, self.committed_txs, self.max_pos)
        {
            self.read_predicted.store(true, Ordering::Relaxed);
            return Some(val);
        }
        if self.snap_id > 0
            && let Ok(log) = self.committed.log.read()
        {
            let cleared = if self.committed.has_clears.load(Ordering::Acquire) {
                log.latest_clear(address, self.snap_id)
            } else {
                None
            };
            if let Some((slot_cid, val)) = log.latest_slot(address, key, self.snap_id) {
                return Some(if cleared.is_none_or(|c| slot_cid >= c) {
                    val
                } else {
                    U256::zero()
                });
            }
            if cleared.is_some() {
                return Some(U256::zero());
            }
        }
        self.base.cached_storage_value(address, key)
    }

    fn cached_account_code(&self, code_hash: H256) -> Option<Code> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Some(Code::default());
        }
        if self.predicted.has_codes.load(Ordering::Acquire)
            && let Ok(codes) = self.predicted.codes.read()
            && let Some(code) = codes.get(&code_hash)
        {
            self.read_predicted.store(true, Ordering::Relaxed);
            return Some(code.clone());
        }
        if self.snap_id > 0
            && self.committed.has_codes.load(Ordering::Acquire)
            && let Ok(log) = self.committed.log.read()
            && let Some(code) = log.codes.get(&code_hash)
        {
            return Some(code.clone());
        }
        self.base.cached_account_code(code_hash)
    }

    fn cached_code_metadata(&self, code_hash: H256) -> Option<ethrex_common::types::CodeMetadata> {
        if code_hash != *EMPTY_KECCAK_HASH {
            if self.predicted.has_codes.load(Ordering::Acquire)
                && let Ok(codes) = self.predicted.codes.read()
                && let Some(code) = codes.get(&code_hash)
            {
                self.read_predicted.store(true, Ordering::Relaxed);
                return Some(ethrex_common::types::CodeMetadata {
                    length: u64::try_from(code.len()).unwrap_or(u64::MAX),
                });
            }
            if self.snap_id > 0
                && self.committed.has_codes.load(Ordering::Acquire)
                && let Ok(log) = self.committed.log.read()
                && let Some(code) = log.codes.get(&code_hash)
            {
                return Some(ethrex_common::types::CodeMetadata {
                    length: u64::try_from(code.len()).unwrap_or(u64::MAX),
                });
            }
        }
        self.base.cached_code_metadata(code_hash)
    }
}
