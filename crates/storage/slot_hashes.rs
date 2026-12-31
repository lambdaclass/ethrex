//! Bounded reuse of the pure mapping raw storage key -> Keccak-256.
//! No state, account, root or read result is stored. Slot hashes are independent
//! of the account, block, fork and database generation.

use ethrex_common::{H256, seeded_hash::SeededState};
use std::{hash::BuildHasher, sync::Mutex};

use crate::store::hash_key_fixed;

const ENTRIES: usize = 16_384;
type Entry = Mutex<Option<(H256, [u8; 32])>>;

/// One table per EthrexDB backend, shared by reads, prefetch and trie ingestion.
/// A chosen key cannot cause a chain of probes, an allocation or a blocking wait.
pub struct SlotHashes {
    seed: SeededState,
    entries: Box<[Entry]>,
}

impl Default for SlotHashes {
    fn default() -> Self {
        Self {
            seed: SeededState::default(),
            entries: (0..ENTRIES).map(|_| Mutex::new(None)).collect(),
        }
    }
}

impl SlotHashes {
    #[inline]
    fn entry(&self, key: &H256) -> &Entry {
        let index = self.seed.hash_one(key) & (ENTRIES as u64 - 1);
        &self.entries[index as usize]
    }

    #[inline]
    pub fn digest(&self, key: &H256) -> [u8; 32] {
        let Ok(mut entry) = self.entry(key).try_lock() else {
            // Contention or poisoning only costs a recomputation.
            return hash_key_fixed(key);
        };
        if let Some((raw, digest)) = &*entry
            && raw == key
        {
            return *digest;
        }
        let digest = hash_key_fixed(key);
        *entry = Some((*key, digest));
        digest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_keys_survive_replacement_and_contention() {
        let table = SlotHashes::default();
        let mut seen = vec![None; ENTRIES];
        for i in 0..=ENTRIES {
            let key = H256::from_low_u64_be(i as u64);
            let index = (table.seed.hash_one(key) & (ENTRIES as u64 - 1)) as usize;
            if let Some(other) = seen[index].replace(key) {
                for k in [key, other, other, key] {
                    assert_eq!(table.digest(&k), hash_key_fixed(&k));
                }
                let _held = table.entry(&key).lock().unwrap();
                assert_eq!(table.digest(&other), hash_key_fixed(&other));
                return;
            }
        }
        panic!("more keys than buckets must collide");
    }

    #[cfg(feature = "ethrexdb")]
    #[test]
    fn concurrent_digests_match_native_storage_keys() {
        let table = SlotHashes::default();
        std::thread::scope(|s| {
            for offset in 0..4 {
                let table = &table;
                s.spawn(move || {
                    for i in 0..2048 {
                        let mut k = H256::from_low_u64_be((i + offset) % 1024);
                        if i >= 1024 {
                            k.0[0] = 0xff;
                        }
                        assert_eq!(table.digest(&k), ethrexdb::hash_slot(&k.0).0.0);
                    }
                });
            }
        });
    }
}
