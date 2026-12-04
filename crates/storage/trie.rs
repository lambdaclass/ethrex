use crate::api::tables::{
    ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
};
use crate::api::{StorageBackend, StorageLockedView, StorageReadView};
use crate::error::StoreError;
use crate::layering::apply_prefix;
use ethrex_common::H256;
use ethrex_trie::{Nibbles, TrieDB, error::TrieError};
use std::sync::Arc;

/// TrieDB implementation that holds a pre-acquired read view for the entire
/// trie traversal, avoiding per-node-lookup allocation and lock acquisition.
pub struct BackendTrieDB {
    /// Reference to the storage backend (used only for writes)
    db: Arc<dyn StorageBackend>,
    /// Pre-acquired read view held for the lifetime of this struct.
    /// Using Arc allows sharing a single read view across multiple BackendTrieDB
    /// instances (e.g., state trie + storage trie in a single query).
    read_view: Arc<dyn StorageReadView>,
    /// Last flatkeyvalue path already generated
    last_computed_flatkeyvalue: Nibbles,
    nodes_table: &'static str,
    fkv_table: &'static str,
    /// Storage trie address prefix (for storage tries)
    /// None for state tries, Some(address) for storage tries
    address_prefix: Option<H256>,
}

impl BackendTrieDB {
    /// Create a new BackendTrieDB for the account trie
    pub fn new_for_accounts(
        db: Arc<dyn StorageBackend>,
        last_written: Vec<u8>,
    ) -> Result<Self, StoreError> {
        let read_view = db.begin_read()?;
        Self::new_for_accounts_with_view(db, read_view, last_written)
    }

    /// Create a new BackendTrieDB for the account trie with a shared read view
    pub fn new_for_accounts_with_view(
        db: Arc<dyn StorageBackend>,
        read_view: Arc<dyn StorageReadView>,
        last_written: Vec<u8>,
    ) -> Result<Self, StoreError> {
        let last_computed_flatkeyvalue = Nibbles::from_hex(last_written);
        Ok(Self {
            db,
            read_view,
            last_computed_flatkeyvalue,
            nodes_table: ACCOUNT_TRIE_NODES,
            fkv_table: ACCOUNT_FLATKEYVALUE,
            address_prefix: None,
        })
    }

    /// Create a new BackendTrieDB for the storage tries
    pub fn new_for_storages(
        db: Arc<dyn StorageBackend>,
        last_written: Vec<u8>,
    ) -> Result<Self, StoreError> {
        let read_view = db.begin_read()?;
        Self::new_for_storages_with_view(db, read_view, last_written)
    }

    /// Create a new BackendTrieDB for the storage tries with a shared read view
    pub fn new_for_storages_with_view(
        db: Arc<dyn StorageBackend>,
        read_view: Arc<dyn StorageReadView>,
        last_written: Vec<u8>,
    ) -> Result<Self, StoreError> {
        let last_computed_flatkeyvalue = Nibbles::from_hex(last_written);
        Ok(Self {
            db,
            read_view,
            last_computed_flatkeyvalue,
            nodes_table: STORAGE_TRIE_NODES,
            fkv_table: STORAGE_FLATKEYVALUE,
            address_prefix: None,
        })
    }

    /// Create a new BackendTrieDB for a specific storage trie
    pub fn new_for_account_storage(
        db: Arc<dyn StorageBackend>,
        address_prefix: H256,
        last_written: Vec<u8>,
    ) -> Result<Self, StoreError> {
        let read_view = db.begin_read()?;
        Self::new_for_account_storage_with_view(db, read_view, address_prefix, last_written)
    }

    /// Create a new BackendTrieDB for a specific storage trie with a shared read view
    pub fn new_for_account_storage_with_view(
        db: Arc<dyn StorageBackend>,
        read_view: Arc<dyn StorageReadView>,
        address_prefix: H256,
        last_written: Vec<u8>,
    ) -> Result<Self, StoreError> {
        let last_computed_flatkeyvalue = Nibbles::from_hex(last_written);
        Ok(Self {
            db,
            read_view,
            last_computed_flatkeyvalue,
            nodes_table: STORAGE_TRIE_NODES,
            fkv_table: STORAGE_FLATKEYVALUE,
            address_prefix: Some(address_prefix),
        })
    }

    fn make_key(&self, path: Nibbles) -> Vec<u8> {
        apply_prefix(self.address_prefix, path).into_vec()
    }

    /// Key might be for an account or storage slot
    fn table_for_key(&self, key: &[u8]) -> &'static str {
        let (is_leaf, _) = classify_trie_key(key.len());
        if is_leaf {
            self.fkv_table
        } else {
            self.nodes_table
        }
    }
}

/// Classifies an on-disk trie/flat-KV key by its length.
///
/// Returns `(is_leaf, is_account)`:
/// - `is_leaf = true` iff the key is a flat-KV leaf (account leaf at 65 bytes, storage leaf at 131 bytes).
/// - `is_account = true` iff the key targets account-space (length <= 65: account trie nodes and account leaves).
///
/// Used by every CF-dispatch site (write loop in `commit_to_disk`, read dispatch
/// in `BackendTrieDBLocked::tx_for_key`, table selection in
/// `BackendTrieDB::table_for_key`). Centralised here so a future change to the key
/// layout only needs to touch one place.
pub fn classify_trie_key(key_len: usize) -> (bool, bool) {
    let is_leaf = key_len == 65 || key_len == 131;
    let is_account = key_len <= 65;
    (is_leaf, is_account)
}

impl TrieDB for BackendTrieDB {
    fn flatkeyvalue_computed(&self, key: Nibbles) -> bool {
        let key = apply_prefix(self.address_prefix, key);
        self.last_computed_flatkeyvalue >= key
    }

    #[inline]
    fn supports_flatkeyvalue(&self) -> bool {
        true
    }

    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        let prefixed_key = self.make_key(key);
        let table = self.table_for_key(&prefixed_key);
        ethrex_common::utils::backend_read_metrics::timed(|| {
            self.read_view.get(table, prefixed_key.as_ref())
        })
        .map_err(|e| TrieError::DbError(anyhow::anyhow!("Failed to get from database: {}", e)))
    }

    fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        // Fast zero-alloc path when `address_prefix` is absent (true for all state & `TrieWrapper`
        // calls): borrow each `Nibbles`'s internal slice directly instead of cloning into Vec<u8>.
        let prefixed_keys: Vec<Vec<u8>> = if self.address_prefix.is_some() {
            keys.iter().map(|k| self.make_key(k.clone())).collect()
        } else {
            Vec::new()
        };

        let mut node_indices = Vec::new();
        let mut node_refs: Vec<&[u8]> = Vec::new();
        let mut fkv_indices = Vec::new();
        let mut fkv_refs: Vec<&[u8]> = Vec::new();
        if self.address_prefix.is_some() {
            for (idx, key) in prefixed_keys.iter().enumerate() {
                let (is_leaf, _) = classify_trie_key(key.len());
                if is_leaf {
                    fkv_indices.push(idx);
                    fkv_refs.push(key.as_slice());
                } else {
                    node_indices.push(idx);
                    node_refs.push(key.as_slice());
                }
            }
        } else {
            for (idx, key) in keys.iter().enumerate() {
                let slice = key.as_ref();
                let (is_leaf, _) = classify_trie_key(slice.len());
                if is_leaf {
                    fkv_indices.push(idx);
                    fkv_refs.push(slice);
                } else {
                    node_indices.push(idx);
                    node_refs.push(slice);
                }
            }
        }

        // Fast path when all keys target the same table (almost always true for `prefetch_sorted`).
        if fkv_refs.is_empty() {
            return self
                .read_view
                .multi_get(self.nodes_table, &node_refs)
                .into_iter()
                .map(|res| {
                    res.map_err(|e| {
                        TrieError::DbError(anyhow::anyhow!("Failed to get from database: {}", e))
                    })
                })
                .collect();
        }
        if node_refs.is_empty() {
            return self
                .read_view
                .multi_get(self.fkv_table, &fkv_refs)
                .into_iter()
                .map(|res| {
                    res.map_err(|e| {
                        TrieError::DbError(anyhow::anyhow!("Failed to get from database: {}", e))
                    })
                })
                .collect();
        }

        let mut results: Vec<Option<Result<Option<Vec<u8>>, TrieError>>> =
            (0..keys.len()).map(|_| None).collect();
        for (table, indices, refs) in [
            (self.nodes_table, node_indices, node_refs),
            (self.fkv_table, fkv_indices, fkv_refs),
        ] {
            let table_results = self.read_view.multi_get(table, &refs);
            for (idx, res) in indices.into_iter().zip(table_results) {
                results[idx] = Some(res.map_err(|e| {
                    TrieError::DbError(anyhow::anyhow!("Failed to get from database: {}", e))
                }));
            }
        }

        results
            .into_iter()
            .map(|r| r.expect("every key is assigned to exactly one table"))
            .collect()
    }

    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        let mut tx = self.db.begin_write().map_err(|e| {
            TrieError::DbError(anyhow::anyhow!("Failed to begin write transaction: {}", e))
        })?;
        for (key, value) in key_values {
            let prefixed_key = self.make_key(key);
            let table = self.table_for_key(&prefixed_key);
            tx.put_batch(table, vec![(prefixed_key, value)])
                .map_err(|e| TrieError::DbError(anyhow::anyhow!("Failed to write batch: {}", e)))?;
        }
        tx.commit()
            .map_err(|e| TrieError::DbError(anyhow::anyhow!("Failed to write batch: {}", e)))
    }
}

/// Read-only version with persistent locked transaction/snapshot for batch reads
pub struct BackendTrieDBLocked {
    account_trie_tx: Box<dyn StorageLockedView>,
    storage_trie_tx: Box<dyn StorageLockedView>,
    account_fkv_tx: Box<dyn StorageLockedView>,
    storage_fkv_tx: Box<dyn StorageLockedView>,
    /// Last flatkeyvalue path already generated
    last_computed_flatkeyvalue: Nibbles,
}

impl BackendTrieDBLocked {
    pub fn new(engine: &dyn StorageBackend, last_written: Vec<u8>) -> Result<Self, StoreError> {
        let last_computed_flatkeyvalue = Nibbles::from_hex(last_written);
        let account_trie_tx = engine.begin_locked(ACCOUNT_TRIE_NODES)?;
        let storage_trie_tx = engine.begin_locked(STORAGE_TRIE_NODES)?;
        let account_fkv_tx = engine.begin_locked(ACCOUNT_FLATKEYVALUE)?;
        let storage_fkv_tx = engine.begin_locked(STORAGE_FLATKEYVALUE)?;
        Ok(Self {
            account_trie_tx,
            storage_trie_tx,
            account_fkv_tx,
            storage_fkv_tx,
            last_computed_flatkeyvalue,
        })
    }

    /// Key is already prefixed
    fn tx_for_key(&self, key: &Nibbles) -> &dyn StorageLockedView {
        let (is_leaf, is_account) = classify_trie_key(key.len());
        if is_leaf {
            if is_account {
                &*self.account_fkv_tx
            } else {
                &*self.storage_fkv_tx
            }
        } else if is_account {
            &*self.account_trie_tx
        } else {
            &*self.storage_trie_tx
        }
    }
}

impl TrieDB for BackendTrieDBLocked {
    fn flatkeyvalue_computed(&self, key: Nibbles) -> bool {
        self.last_computed_flatkeyvalue >= key
    }

    #[inline]
    fn supports_flatkeyvalue(&self) -> bool {
        true
    }

    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        let tx = self.tx_for_key(&key);
        ethrex_common::utils::backend_read_metrics::timed(|| tx.get(key.as_ref()))
            .map_err(|e| TrieError::DbError(anyhow::anyhow!("Failed to get from database: {}", e)))
    }

    fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        // Read-only locked storage, should not be used for puts
        Err(TrieError::DbError(anyhow::anyhow!("trie is read-only")))
    }
}
