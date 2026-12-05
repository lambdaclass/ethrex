use crate::seeded_hash::SeededHashMap;
use crate::{
    Address, H256, U256,
    types::{AccountInfo, Code},
};
use serde::{Deserialize, Serialize};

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

    /// Folds `other`, a later update of the same account, into this one.
    ///
    /// A later removal or storage wipe drops the slots written before it: they belonged to
    /// the storage the wipe cleared, and only the writes after it describe the new storage.
    /// An update after a removal re-creates the account, whose storage starts empty.
    pub fn merge(&mut self, other: AccountUpdate) {
        if other.removed || other.removed_storage {
            self.added_storage.clear();
        }
        if self.removed && !other.removed {
            self.removed_storage = true;
        }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Slots written before a wipe SHALL NOT survive merging the wipe in.
    #[test]
    fn merging_a_wipe_drops_the_slots_written_before_it() {
        let address = Address::from_low_u64_be(1);
        let (before, after) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        for removed in [false, true] {
            let mut merged = AccountUpdate::new(address);
            merged.added_storage.insert(before, U256::from(7));
            // A removal as execution reports it, or a destroy and re-create in one block.
            let wipe = if removed {
                AccountUpdate::removed(address)
            } else {
                let mut wipe = AccountUpdate::new(address);
                wipe.removed_storage = true;
                wipe.added_storage.insert(after, U256::from(9));
                wipe
            };
            merged.merge(wipe);
            assert_eq!(merged.removed, removed);
            assert!(
                !merged.added_storage.contains_key(&before),
                "removed: {removed}"
            );
            assert_eq!(merged.added_storage.contains_key(&after), !removed);

            // A re-creation keeps its own slots only, and after a removal it wipes.
            let mut recreation = AccountUpdate::new(address);
            recreation.added_storage.insert(after, U256::from(9));
            merged.merge(recreation);
            assert!(!merged.removed && merged.removed_storage);
            assert_eq!(merged.added_storage.get(&after), Some(&U256::from(9)));
            assert!(!merged.added_storage.contains_key(&before));
        }
    }
}
