use crate::seeded_hash::SeededHashMap;
use crate::{
    Address, H256, U256,
    types::{AccountInfo, Code},
};
use core::ops::Range;
use serde::{Deserialize, Serialize};

/// Compacts `slots` in place so each key appears once with its last-written value.
///
/// Uses a stable sort by key so duplicate entries remain in encounter order and the
/// final write for every key wins deterministically without allocating a hash map.
pub fn dedup_slots_last_wins(slots: &mut [(H256, U256)]) -> usize {
    if slots.len() <= 1 {
        return slots.len();
    }
    slots.sort_by_key(|&(key, _)| key);
    let mut write = 0usize;
    for read in 0..slots.len() {
        if read + 1 == slots.len() || slots[read].0 != slots[read + 1].0 {
            if write != read {
                slots[write] = slots[read];
            }
            write += 1;
        }
    }
    write
}

#[derive(Default, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountUpdate {
    pub address: Address,
    pub removed: bool,
    pub info: Option<AccountInfo>,
    pub code: Option<Code>,
    /// Seeded: contracts choose these slot keys.
    pub added_storage: SeededHashMap<H256, U256>,
    /// If account was destroyed and then modified we need this for removing its storage but not the entire account.
    pub removed_storage: bool,
    // Matches TODO in code
    // removed_storage_keys: Vec<H256>,
}

impl AccountUpdate {
    /// Creates new empty update for the given account
    pub fn new(address: Address) -> AccountUpdate {
        AccountUpdate {
            address,
            ..Default::default()
        }
    }

    /// Creates new update representing an account removal
    pub fn removed(address: Address) -> AccountUpdate {
        AccountUpdate {
            address,
            removed: true,
            ..Default::default()
        }
    }

    pub fn merge(&mut self, other: AccountUpdate) {
        self.removed = other.removed;
        self.removed_storage |= other.removed_storage;
        if let Some(info) = other.info {
            self.info = Some(info);
        }
        if let Some(code) = other.code {
            self.code = Some(code);
        }
        for (key, value) in other.added_storage {
            self.added_storage.insert(key, value);
        }
    }

    /// Merges a [`CompactAccountUpdate`] and its storage slice into `self`, matching
    /// [`Self::merge`] bit-for-bit without allocating an intermediate `SeededHashMap`.
    pub fn merge_compact(&mut self, other: &CompactAccountUpdate, slots: &[(H256, U256)]) {
        self.removed = other.removed;
        self.removed_storage |= other.removed_storage;
        if let Some(info) = &other.info {
            self.info = Some(info.clone());
        }
        if let Some(code) = &other.code {
            self.code = Some(code.clone());
        }
        if !slots.is_empty() {
            self.added_storage.reserve(slots.len());
            for &(key, value) in slots {
                self.added_storage.insert(key, value);
            }
        }
    }
}

/// Compact representation of a single account transition whose storage updates live in a
/// parent batch's contiguous `(H256, U256)` arena at `storage_start..storage_start + storage_len`.
///
/// Avoids per-account `SeededHashMap` allocations, per-key hashing, and sparse bucket scans
/// on the execution -> merkleizer -> flat-state-cache hot path.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct CompactAccountUpdate {
    pub address: Address,
    pub removed: bool,
    pub info: Option<AccountInfo>,
    pub code: Option<Code>,
    pub storage_start: usize,
    pub storage_len: usize,
    /// If account was destroyed and then modified we need this for removing its storage
    /// without removing the entire account.
    pub removed_storage: bool,
}

impl CompactAccountUpdate {
    #[inline]
    pub fn has_storage(&self) -> bool {
        self.storage_len > 0
    }

    /// Materializes an [`AccountUpdate`] from `self` and its storage slice.
    pub fn to_account_update(&self, slots: &[(H256, U256)]) -> AccountUpdate {
        let mut added_storage = if slots.is_empty() {
            SeededHashMap::default()
        } else {
            SeededHashMap::with_capacity_and_hasher(slots.len(), Default::default())
        };
        for &(key, value) in slots {
            added_storage.insert(key, value);
        }
        AccountUpdate {
            address: self.address,
            removed: self.removed,
            info: self.info.clone(),
            code: self.code.clone(),
            added_storage,
            removed_storage: self.removed_storage,
        }
    }
}

/// Contiguous batch of account transitions sharing a single flat `(H256, U256)` storage-slot
/// arena.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct CompactAccountUpdateBatch {
    pub accounts: Vec<CompactAccountUpdate>,
    pub storage_slots: Vec<(H256, U256)>,
}

impl CompactAccountUpdateBatch {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    #[inline]
    pub fn storage_range(&self, update: &CompactAccountUpdate) -> Range<usize> {
        let end = update
            .storage_start
            .saturating_add(update.storage_len)
            .min(self.storage_slots.len());
        let start = update.storage_start.min(end);
        debug_assert_eq!(
            update.storage_start.checked_add(update.storage_len),
            Some(end),
            "CompactAccountUpdate storage range out of bounds"
        );
        start..end
    }

    #[inline]
    pub fn storage_slice(&self, update: &CompactAccountUpdate) -> &[(H256, U256)] {
        &self.storage_slots[self.storage_range(update)]
    }

    /// Freezes this batch for zero-copy sharing across merkleizer shard workers and
    /// `FlatStateCache`, trimming only genuinely sparse spare `Vec` capacity so normal
    /// per-tx batches avoid unnecessary `realloc` + `memcpy` traffic during execution overlap.
    pub fn into_frozen(mut self) -> FrozenAccountUpdateBatch {
        if self.accounts.capacity() > self.accounts.len().saturating_mul(2).max(8) {
            self.accounts.shrink_to_fit();
        }
        if self.storage_slots.capacity() > self.storage_slots.len().saturating_mul(2).max(8) {
            self.storage_slots.shrink_to_fit();
        }
        FrozenAccountUpdateBatch {
            accounts: self.accounts,
            storage_slots: self.storage_slots,
        }
    }

    /// Materializes `Vec<AccountUpdate>` by borrowing `self` (used by opt-in `record_block_writes`).
    pub fn to_account_updates(&self) -> Vec<AccountUpdate> {
        self.accounts
            .iter()
            .map(|update| update.to_account_update(self.storage_slice(update)))
            .collect()
    }

    /// Converts this compact batch into `Vec<AccountUpdate>`, moving `info` and `code` without cloning.
    pub fn into_account_updates(self) -> Vec<AccountUpdate> {
        let Self {
            accounts,
            storage_slots,
        } = self;
        let mut out = Vec::with_capacity(accounts.len());
        for update in accounts {
            let end = update
                .storage_start
                .saturating_add(update.storage_len)
                .min(storage_slots.len());
            let start = update.storage_start.min(end);
            debug_assert_eq!(
                update.storage_start.checked_add(update.storage_len),
                Some(end),
                "CompactAccountUpdate storage range out of bounds"
            );
            let slots = &storage_slots[start..end];
            let mut added_storage = if slots.is_empty() {
                SeededHashMap::default()
            } else {
                SeededHashMap::with_capacity_and_hasher(slots.len(), Default::default())
            };
            for &(key, value) in slots {
                added_storage.insert(key, value);
            }
            out.push(AccountUpdate {
                address: update.address,
                removed: update.removed,
                info: update.info,
                code: update.code,
                added_storage,
                removed_storage: update.removed_storage,
            });
        }
        out
    }

    /// Packs a `Vec<AccountUpdate>` into a contiguous [`CompactAccountUpdateBatch`].
    pub fn from_account_updates(updates: Vec<AccountUpdate>) -> Self {
        let total_slots: usize = updates.iter().map(|u| u.added_storage.len()).sum();
        let mut accounts = Vec::with_capacity(updates.len());
        let mut storage_slots = Vec::with_capacity(total_slots);
        for update in updates {
            let storage_start = storage_slots.len();
            storage_slots.extend(update.added_storage);
            let storage_len = storage_slots.len() - storage_start;
            accounts.push(CompactAccountUpdate {
                address: update.address,
                removed: update.removed,
                info: update.info,
                code: update.code,
                storage_start,
                storage_len,
                removed_storage: update.removed_storage,
            });
        }
        Self {
            accounts,
            storage_slots,
        }
    }
}

impl From<Vec<AccountUpdate>> for CompactAccountUpdateBatch {
    fn from(updates: Vec<AccountUpdate>) -> Self {
        Self::from_account_updates(updates)
    }
}

/// Immutable flat-arena batch shared via `Arc` between streaming merkleizer workers
/// and `FlatStateCache`.
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct FrozenAccountUpdateBatch {
    pub accounts: Vec<CompactAccountUpdate>,
    pub storage_slots: Vec<(H256, U256)>,
}

impl FrozenAccountUpdateBatch {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    #[inline]
    pub fn storage_range(&self, update: &CompactAccountUpdate) -> Range<usize> {
        let end = update
            .storage_start
            .saturating_add(update.storage_len)
            .min(self.storage_slots.len());
        let start = update.storage_start.min(end);
        debug_assert_eq!(
            update.storage_start.checked_add(update.storage_len),
            Some(end),
            "CompactAccountUpdate storage range out of bounds"
        );
        start..end
    }

    #[inline]
    pub fn storage_slice(&self, update: &CompactAccountUpdate) -> &[(H256, U256)] {
        &self.storage_slots[self.storage_range(update)]
    }

    /// Estimated heap bytes retained by this frozen batch, counting allocated vector
    /// capacities plus estimated bytecode bytes (used for cache queue budgeting).
    pub fn estimated_bytes(&self) -> usize {
        let accounts_bytes = self
            .accounts
            .capacity()
            .saturating_mul(core::mem::size_of::<CompactAccountUpdate>());
        let slots_bytes = self
            .storage_slots
            .capacity()
            .saturating_mul(core::mem::size_of::<(H256, U256)>());
        let code_bytes = self.accounts.iter().fold(0usize, |total, update| {
            total.saturating_add(update.code.as_ref().map_or(0, |code| code.size()))
        });
        accounts_bytes
            .saturating_add(slots_bytes)
            .saturating_add(code_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    fn addr(n: u64) -> Address {
        Address::from_low_u64_be(n)
    }

    #[test]
    fn dedup_slots_last_wins_handles_duplicates_clears_and_order() {
        let mut slots = vec![
            (slot(3), U256::from(10)),
            (slot(1), U256::from(20)),
            (slot(3), U256::zero()),
            (slot(2), U256::from(30)),
            (slot(1), U256::from(21)),
            (slot(2), U256::zero()),
            (slot(2), U256::from(31)),
        ];
        let len = dedup_slots_last_wins(&mut slots);
        slots.truncate(len);
        assert_eq!(
            slots,
            vec![
                (slot(1), U256::from(21)),
                (slot(2), U256::from(31)),
                (slot(3), U256::zero()),
            ]
        );

        let mut empty: Vec<(H256, U256)> = Vec::new();
        assert_eq!(dedup_slots_last_wins(&mut empty), 0);

        let mut single = vec![(slot(9), U256::from(99))];
        assert_eq!(dedup_slots_last_wins(&mut single), 1);
        assert_eq!(single, vec![(slot(9), U256::from(99))]);
    }

    #[test]
    fn compact_batch_round_trip_and_merge_match_account_update() {
        let mut u1 = AccountUpdate::new(addr(1));
        u1.info = Some(AccountInfo {
            balance: U256::from(500),
            nonce: 2,
            ..Default::default()
        });
        u1.added_storage.insert(slot(1), U256::from(11));
        u1.added_storage.insert(slot(2), U256::zero());

        let mut u2 = AccountUpdate::new(addr(1));
        u2.removed_storage = true;
        u2.info = Some(AccountInfo {
            balance: U256::from(700),
            nonce: 3,
            ..Default::default()
        });
        u2.added_storage.insert(slot(1), U256::from(12));
        u2.added_storage.insert(slot(3), U256::from(33));

        let mut expected = u1.clone();
        expected.merge(u2.clone());

        let batch = CompactAccountUpdateBatch::from_account_updates(vec![u1.clone(), u2.clone()]);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch.storage_slots.len(), 4);
        assert_eq!(batch.to_account_updates(), vec![u1.clone(), u2.clone()]);

        let mut merged =
            batch.accounts[0].to_account_update(batch.storage_slice(&batch.accounts[0]));
        merged.merge_compact(&batch.accounts[1], batch.storage_slice(&batch.accounts[1]));
        assert_eq!(merged, expected);

        let frozen = batch.clone().into_frozen();
        assert_eq!(frozen.accounts.len(), 2);
        assert_eq!(frozen.storage_slots.len(), 4);
        assert_eq!(batch.into_account_updates(), vec![u1, u2]);
    }
}
