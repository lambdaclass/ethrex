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

    /// The slots this update writes, by slot key, a zero value clearing its slot. Clearing a
    /// slot before or after writing another under the same branch can read different trie
    /// nodes, and the map iterates in a seeded order, so a replay that records the nodes it
    /// reads takes the writes in this order to record the same nodes in every process.
    pub fn added_storage_by_slot(&self) -> Vec<(&H256, &U256)> {
        let mut writes: Vec<(&H256, &U256)> = self.added_storage.iter().collect();
        writes.sort_unstable_by_key(|(slot, _)| **slot);
        writes
    }

    /// Folds `other`, a later update of the same account, into this one, so that applying
    /// the result gives the state applying both in order gives.
    ///
    /// A removal voids everything before it. An update after a removal re-creates the
    /// account: it is no longer removed, since applying an update short-circuits on
    /// `removed` and would drop the new state, and its storage is wiped instead
    /// (`removed_storage`), so no slot from before the removal survives. Its info is the
    /// update's, or the default one when the update leaves it as the removal left it,
    /// so the state before the removal does not show through. A storage wipe, like a
    /// re-creation, voids the slots written before it.
    pub fn merge(&mut self, other: AccountUpdate) {
        if other.removed {
            self.removed = true;
            self.removed_storage = true;
            self.info = None;
            self.code = None;
            self.added_storage.clear();
            return;
        }
        let recreated = self.removed
            && (other.removed_storage
                || other.info.is_some()
                || other.code.is_some()
                || !other.added_storage.is_empty());
        if recreated {
            self.removed = false;
            self.removed_storage = true;
            self.info = None;
            self.code = None;
            self.added_storage.clear();
        } else if other.removed_storage {
            self.removed_storage = true;
            self.added_storage.clear();
        }
        if let Some(info) = other.info {
            if other.code.is_none()
                && self
                    .code
                    .as_ref()
                    .is_some_and(|code| code.hash != info.code_hash)
            {
                self.code = None;
            }
            self.info = Some(info);
        } else if recreated {
            self.info = Some(AccountInfo::default());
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
        if other.removed {
            self.removed = true;
            self.removed_storage = true;
            self.info = None;
            self.code = None;
            self.added_storage.clear();
            return;
        }

        let recreated = self.removed
            && (other.removed_storage
                || other.info.is_some()
                || other.code.is_some()
                || !slots.is_empty());
        if recreated {
            self.removed = false;
            self.removed_storage = true;
            self.info = None;
            self.code = None;
            self.added_storage.clear();
        } else if other.removed_storage {
            self.removed_storage = true;
            self.added_storage.clear();
        }

        if let Some(info) = &other.info {
            if other.code.is_none()
                && self
                    .code
                    .as_ref()
                    .is_some_and(|code| code.hash != info.code_hash)
            {
                self.code = None;
            }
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
        assert!(merged.removed_storage);
        assert!(!merged.added_storage.contains_key(&slot(2)));
        assert_eq!(merged.added_storage.get(&slot(1)), Some(&U256::from(12)));
        assert_eq!(merged.added_storage.get(&slot(3)), Some(&U256::from(33)));

        let frozen = batch.clone().into_frozen();
        assert_eq!(frozen.accounts.len(), 2);
        assert_eq!(frozen.storage_slots.len(), 4);
        assert_eq!(batch.into_account_updates(), vec![u1, u2]);
    }

    fn merge_both(updates: Vec<AccountUpdate>) -> (AccountUpdate, AccountUpdate) {
        let mut iter = updates.clone().into_iter();
        let mut merged = iter.next().expect("at least one update");
        for u in iter {
            merged.merge(u);
        }

        let batch = CompactAccountUpdateBatch::from_account_updates(updates);
        let mut merged_compact =
            batch.accounts[0].to_account_update(batch.storage_slice(&batch.accounts[0]));
        for account in &batch.accounts[1..] {
            merged_compact.merge_compact(account, batch.storage_slice(account));
        }

        assert_eq!(
            merged_compact, merged,
            "merge_compact must match merge bit-for-bit"
        );
        (merged, merged_compact)
    }

    #[test]
    fn merge_clears_state_and_storage_on_removed() {
        let code = Code::from_bytecode_unchecked(
            bytes::Bytes::from_static(&[0x60, 0x00, 0x00]),
            H256::from_low_u64_be(0xc0de1),
        );
        let mut u1 = AccountUpdate::new(addr(1));
        u1.info = Some(AccountInfo {
            balance: U256::from(500),
            nonce: 2,
            code_hash: code.hash,
        });
        u1.code = Some(code);
        u1.added_storage.insert(slot(1), U256::from(100));
        u1.added_storage.insert(slot(2), U256::from(200));

        // Even if the removal update carries empty AccountInfo (as emitted by LEVM),
        // removal must clear all prior info, code, and added_storage.
        let mut u2 = AccountUpdate::removed(addr(1));
        u2.info = Some(AccountInfo::default());

        let (merged, _) = merge_both(vec![u1, u2]);
        assert!(merged.removed);
        assert!(merged.removed_storage);
        assert!(merged.info.is_none());
        assert!(merged.code.is_none());
        assert!(merged.added_storage.is_empty());
    }

    #[test]
    fn merge_clears_prior_storage_and_stale_code_on_removed_storage() {
        let old_code = Code::from_bytecode_unchecked(
            bytes::Bytes::from_static(&[0x60, 0x01]),
            H256::from_low_u64_be(0xc0de2),
        );
        let mut u1 = AccountUpdate::new(addr(2));
        u1.info = Some(AccountInfo {
            balance: U256::from(1000),
            nonce: 1,
            code_hash: old_code.hash,
        });
        u1.code = Some(old_code);
        u1.added_storage.insert(slot(1), U256::from(100));
        u1.added_storage.insert(slot(2), U256::from(200));

        // DestroyedModified (e.g. Amsterdam EIP-8246 / Shanghai SELFDESTRUCT + value transfer):
        // storage is wiped, code becomes empty, and only post-wipe slot(3) is written.
        let mut u2 = AccountUpdate::new(addr(2));
        u2.removed_storage = true;
        u2.info = Some(AccountInfo {
            balance: U256::from(1),
            nonce: 0,
            code_hash: *crate::constants::EMPTY_KECCAK_HASH,
        });
        u2.added_storage.insert(slot(3), U256::from(300));

        let (merged, _) = merge_both(vec![u1, u2]);
        assert!(!merged.removed);
        assert!(merged.removed_storage);
        assert_eq!(merged.info.as_ref().map(|i| i.balance), Some(U256::from(1)));
        assert_eq!(
            merged.info.as_ref().map(|i| i.code_hash),
            Some(*crate::constants::EMPTY_KECCAK_HASH)
        );
        assert!(
            merged.code.is_none(),
            "stale bytecode from before code_hash change must be cleared"
        );
        assert_eq!(merged.added_storage.len(), 1);
        assert!(!merged.added_storage.contains_key(&slot(1)));
        assert!(!merged.added_storage.contains_key(&slot(2)));
        assert_eq!(merged.added_storage.get(&slot(3)), Some(&U256::from(300)));
    }

    #[test]
    fn merge_write_then_removed_then_recreate_preserves_storage_wipe() {
        let mut u1 = AccountUpdate::new(addr(3));
        u1.info = Some(AccountInfo {
            balance: U256::from(500),
            nonce: 1,
            ..Default::default()
        });
        u1.added_storage.insert(slot(1), U256::from(100));

        let u2 = AccountUpdate::removed(addr(3));

        // Later tx in the same block recreates/funds the account without setting removed_storage.
        let new_code = Code::from_bytecode_unchecked(
            bytes::Bytes::from_static(&[0x60, 0x2a, 0x00]),
            H256::from_low_u64_be(0xc0de3),
        );
        let mut u3 = AccountUpdate::new(addr(3));
        u3.info = Some(AccountInfo {
            balance: U256::from(77),
            nonce: 1,
            code_hash: new_code.hash,
        });
        u3.code = Some(new_code.clone());
        u3.added_storage.insert(slot(4), U256::from(400));

        let (merged, _) = merge_both(vec![u1, u2, u3]);
        assert!(!merged.removed);
        assert!(
            merged.removed_storage,
            "recreation after removal must retain removed_storage=true so pre-block storage is wiped"
        );
        assert_eq!(
            merged.info.as_ref().map(|i| i.balance),
            Some(U256::from(77))
        );
        assert_eq!(merged.code, Some(new_code));
        assert_eq!(merged.added_storage.len(), 1);
        assert!(!merged.added_storage.contains_key(&slot(1)));
        assert_eq!(merged.added_storage.get(&slot(4)), Some(&U256::from(400)));

        // Merging a no-op empty update onto a removed account must not resurrect it.
        let mut rem = AccountUpdate::removed(addr(4));
        rem.merge(AccountUpdate::new(addr(4)));
        assert!(rem.removed);
    }
}
