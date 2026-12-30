use crate::api::tables::{
    ACCOUNT_FLATKEYVALUE, ACCOUNT_TRIE_NODES, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
};
use crate::api::{StorageBackend, StorageLockedView, StorageReadView};
use crate::error::StoreError;
use crate::layering::{account_leaf_key, apply_prefix, storage_trie_prefix, with_prefixed_key};
use crate::store::TrieCommits;
use ethrex_common::H256;
use ethrex_rlp::decode::RLPDecode;
use ethrex_trie::{Nibbles, Node, TrieDB, error::TrieError};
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
    /// Whether flat-KV leaf shortcuts are permitted on this trie view. Disabled by
    /// `new_for_storages_trie_only_with_view` so callers can verify membership strictly
    /// against the cryptographic storage trie rooted at `storage_root`.
    flatkeyvalue_enabled: bool,
    /// Optional commit tracker notified around direct `ACCOUNT_TRIE_NODES` writes (e.g. snap
    /// sync / state healing via `Store::open_direct_state_trie`) so cached `disk_state_root`
    /// never goes stale.
    trie_commits: Option<Arc<TrieCommits>>,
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
            flatkeyvalue_enabled: true,
            trie_commits: None,
        })
    }

    /// Attach a [`TrieCommits`] tracker so direct `ACCOUNT_TRIE_NODES` writes invalidate the
    /// cached `disk_state_root` and serialize against concurrent snapshot binds.
    pub(crate) fn with_trie_commits(mut self, trie_commits: Arc<TrieCommits>) -> Self {
        self.trie_commits = Some(trie_commits);
        self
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
            flatkeyvalue_enabled: true,
            trie_commits: None,
        })
    }

    /// Create a new BackendTrieDB for storage tries with flat-KV leaf shortcuts disabled.
    /// Every lookup walks the cryptographic Merkle-Patricia trie rooted at `storage_root`,
    /// ignoring any stale rows left in `STORAGE_FLATKEYVALUE` or older flat diff-layers.
    pub fn new_for_storages_trie_only_with_view(
        db: Arc<dyn StorageBackend>,
        read_view: Arc<dyn StorageReadView>,
    ) -> Self {
        Self {
            db,
            read_view,
            last_computed_flatkeyvalue: Nibbles::default(),
            nodes_table: STORAGE_TRIE_NODES,
            fkv_table: STORAGE_FLATKEYVALUE,
            address_prefix: None,
            flatkeyvalue_enabled: false,
            trie_commits: None,
        }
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
            flatkeyvalue_enabled: true,
            trie_commits: None,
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
        if !self.flatkeyvalue_enabled {
            return false;
        }
        let key = apply_prefix(self.address_prefix, key);
        self.last_computed_flatkeyvalue >= key
    }

    #[inline]
    fn supports_flatkeyvalue(&self) -> bool {
        self.flatkeyvalue_enabled
    }

    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        let prefixed_key = self.make_key(key);
        let table = self.table_for_key(&prefixed_key);
        ethrex_common::utils::backend_read_metrics::timed(|| {
            self.read_view.get(table, prefixed_key.as_ref())
        })
        .map_err(|e| TrieError::DbError(anyhow::anyhow!("Failed to get from database: {}", e)))
    }

    fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
        let decode_key = |prefixed_key: &[u8]| -> Result<Option<Node>, TrieError> {
            let table = self.table_for_key(prefixed_key);
            let mut decoded: Option<Result<Option<Node>, TrieError>> = None;
            let start = ethrex_common::utils::backend_read_metrics::is_active()
                .then(std::time::Instant::now);
            let mut calls = 0usize;
            let lookup = self
                .read_view
                .get_pinned_with(table, prefixed_key, &mut |rlp| {
                    if calls == 0 {
                        if let Some(t0) = start {
                            ethrex_common::utils::backend_read_metrics::record_duration(
                                t0.elapsed(),
                            );
                        }
                        if rlp.is_empty() {
                            decoded = Some(Ok(None));
                        } else {
                            decoded =
                                Some(Node::decode(rlp).map(Some).map_err(TrieError::RLPDecode));
                        }
                    }
                    calls = calls.saturating_add(1);
                });
            if let Some(t0) = start
                && calls == 0
            {
                ethrex_common::utils::backend_read_metrics::record_duration(t0.elapsed());
            }
            let found = lookup.map_err(|e| {
                TrieError::DbError(anyhow::anyhow!("Failed to get from database: {}", e))
            })?;
            if found {
                if calls != 1 {
                    return Err(TrieError::DbError(anyhow::anyhow!(
                        "Storage backend violated get_pinned_with contract on hit: \
                         expected 1 callback, got {calls}"
                    )));
                }
                decoded.unwrap_or_else(|| {
                    Err(TrieError::DbError(anyhow::anyhow!(
                        "Storage backend reported hit without delivering slice"
                    )))
                })
            } else {
                if calls != 0 {
                    return Err(TrieError::DbError(anyhow::anyhow!(
                        "Storage backend violated get_pinned_with contract on miss: \
                         expected 0 callbacks, got {calls}"
                    )));
                }
                Ok(None)
            }
        };

        match self.address_prefix {
            None => decode_key(key),
            Some(prefix) => {
                let head = account_leaf_key(&prefix);
                let total = 66usize.saturating_add(key.len());
                if total <= 131 {
                    let mut buf = [0u8; 131];
                    buf[..65].copy_from_slice(&head);
                    buf[65] = 17;
                    buf[66..total].copy_from_slice(key);
                    decode_key(&buf[..total])
                } else {
                    let mut buf = Vec::with_capacity(total);
                    buf.extend_from_slice(&head);
                    buf.push(17);
                    buf.extend_from_slice(key);
                    decode_key(&buf)
                }
            }
        }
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

    fn multi_get_decoded(&self, keys: &[Nibbles]) -> Vec<Result<Option<Node>, TrieError>> {
        if keys.is_empty() {
            return Vec::new();
        }
        if keys.len() <= 64 {
            let mut stack_slices: [&[u8]; 64] = [&[]; 64];
            for (dst, key) in stack_slices[..keys.len()].iter_mut().zip(keys) {
                *dst = key.as_ref();
            }
            self.multi_get_decoded_slices(&stack_slices[..keys.len()])
        } else {
            let slices: Vec<&[u8]> = keys.iter().map(Nibbles::as_ref).collect();
            self.multi_get_decoded_slices(&slices)
        }
    }

    fn multi_get_decoded_slices(&self, keys: &[&[u8]]) -> Vec<Result<Option<Node>, TrieError>> {
        if keys.is_empty() {
            return Vec::new();
        }

        #[inline]
        fn decode_slice(res: Result<Option<&[u8]>, StoreError>) -> Result<Option<Node>, TrieError> {
            match res {
                Ok(Some(rlp)) if !rlp.is_empty() => {
                    Node::decode(rlp).map(Some).map_err(TrieError::RLPDecode)
                }
                Ok(_) => Ok(None),
                Err(e) => Err(TrieError::DbError(anyhow::anyhow!(
                    "Failed to get from database: {}",
                    e
                ))),
            }
        }

        let len = keys.len();
        let mut results: Vec<Result<Option<Node>, TrieError>> =
            (0..len).map(|_| Ok(None)).collect();
        let words = len.div_ceil(64);
        let mut stack_seen = [0u64; 4];
        let mut heap_seen = Vec::new();
        let seen: &mut [u64] = if words <= stack_seen.len() {
            &mut stack_seen[..words]
        } else {
            heap_seen.resize(words, 0);
            &mut heap_seen
        };

        let mut collect_table = |table: &'static str, indices: Option<&[usize]>, refs: &[&[u8]]| {
            if refs.is_empty() {
                return;
            }
            let mut out_of_bounds_pos: Option<usize> = None;
            self.read_view
                .multi_get_pinned_with(table, refs, &mut |pos, res| {
                    let mapped = match indices {
                        Some(map) => map.get(pos).copied(),
                        None => (pos < refs.len()).then_some(pos),
                    };
                    let Some(idx) = mapped else {
                        out_of_bounds_pos.get_or_insert(pos);
                        return;
                    };
                    let word = idx >> 6;
                    let bit = 1u64 << (idx & 63);
                    if (seen[word] & bit) != 0 {
                        results[idx] = Err(TrieError::DbError(anyhow::anyhow!(
                            "Storage backend emitted duplicate multi_get_pinned_with result \
                                 for table {table} index {pos}"
                        )));
                    } else {
                        seen[word] |= bit;
                        results[idx] = decode_slice(res);
                    }
                });
            if let Some(bad_pos) = out_of_bounds_pos {
                let mark_err = || {
                    Err(TrieError::DbError(anyhow::anyhow!(
                        "Storage backend emitted out-of-range multi_get_pinned_with index \
                             {bad_pos} for table {table} (batch len {})",
                        refs.len()
                    )))
                };
                match indices {
                    Some(map) => {
                        for &idx in map {
                            seen[idx >> 6] |= 1u64 << (idx & 63);
                            results[idx] = mark_err();
                        }
                    }
                    None => {
                        for idx in 0..results.len() {
                            seen[idx >> 6] |= 1u64 << (idx & 63);
                            results[idx] = mark_err();
                        }
                    }
                }
            }
        };

        if let Some(prefix) = self.address_prefix {
            let head = account_leaf_key(&prefix);
            let total_bytes: usize = keys.iter().map(|k| 66 + k.len()).sum();
            let mut arena = Vec::with_capacity(total_bytes);
            let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(len);
            let mut any_leaf = false;
            let mut any_node = false;
            for &key in keys {
                let start = arena.len();
                arena.extend_from_slice(&head);
                arena.push(17);
                arena.extend_from_slice(key);
                let end = arena.len();
                ranges.push((start, end));
                let (is_leaf, _) = classify_trie_key(end - start);
                if is_leaf {
                    any_leaf = true;
                } else {
                    any_node = true;
                }
            }
            if !any_leaf {
                let refs: Vec<&[u8]> = ranges.iter().map(|&(s, e)| &arena[s..e]).collect();
                collect_table(self.nodes_table, None, &refs);
            } else if !any_node {
                let refs: Vec<&[u8]> = ranges.iter().map(|&(s, e)| &arena[s..e]).collect();
                collect_table(self.fkv_table, None, &refs);
            } else {
                let mut node_indices = Vec::new();
                let mut node_refs = Vec::new();
                let mut fkv_indices = Vec::new();
                let mut fkv_refs = Vec::new();
                for (idx, &(s, e)) in ranges.iter().enumerate() {
                    let slice = &arena[s..e];
                    if classify_trie_key(slice.len()).0 {
                        fkv_indices.push(idx);
                        fkv_refs.push(slice);
                    } else {
                        node_indices.push(idx);
                        node_refs.push(slice);
                    }
                }
                collect_table(self.nodes_table, Some(&node_indices), &node_refs);
                collect_table(self.fkv_table, Some(&fkv_indices), &fkv_refs);
            }
        } else {
            let mut any_leaf = false;
            let mut any_node = false;
            for &key in keys {
                if classify_trie_key(key.len()).0 {
                    any_leaf = true;
                } else {
                    any_node = true;
                }
            }
            if !any_leaf {
                collect_table(self.nodes_table, None, keys);
            } else if !any_node {
                collect_table(self.fkv_table, None, keys);
            } else {
                let mut node_indices = Vec::new();
                let mut node_refs = Vec::new();
                let mut fkv_indices = Vec::new();
                let mut fkv_refs = Vec::new();
                for (idx, &slice) in keys.iter().enumerate() {
                    if classify_trie_key(slice.len()).0 {
                        fkv_indices.push(idx);
                        fkv_refs.push(slice);
                    } else {
                        node_indices.push(idx);
                        node_refs.push(slice);
                    }
                }
                collect_table(self.nodes_table, Some(&node_indices), &node_refs);
                collect_table(self.fkv_table, Some(&fkv_indices), &fkv_refs);
            }
        }

        // Verify every index was delivered by the backend (exact contract check).
        for idx in 0..len {
            if (seen[idx >> 6] & (1u64 << (idx & 63))) == 0 {
                results[idx] = Err(TrieError::DbError(anyhow::anyhow!(
                    "Storage backend omitted multi_get_pinned_with result for index {idx}"
                )));
            }
        }

        results
    }

    // Sorted snap builders already hold all nodes in a bounded buffer.
    // Encode directly into the transaction with one scratch buffer per batch.
    fn put_batch_no_alloc(&self, nodes: &[(Nibbles, Node)]) -> Result<(), TrieError> {
        let prefix = self.address_prefix.map(storage_trie_prefix);
        let mut encoded = Vec::with_capacity(544);
        self.write_batch(|tx| {
            for (path, node) in nodes {
                encoded.clear();
                node.encode_into_vec(&mut encoded);
                with_prefixed_key(prefix.as_ref(), path.as_ref(), |key| {
                    tx.put(self.table_for_key(key), key, &encoded)
                })?;
            }
            Ok(())
        })
    }

    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        self.write_batch(|tx| {
            for (key, value) in key_values {
                let key = self.make_key(key);
                tx.put(self.table_for_key(&key), &key, &value)?;
            }
            Ok(())
        })
    }
}

impl BackendTrieDB {
    fn write_batch(
        &self,
        write: impl FnOnce(&mut dyn crate::api::StorageWriteBatch) -> Result<(), StoreError>,
    ) -> Result<(), TrieError> {
        let _committing = (self.nodes_table == ACCOUNT_TRIE_NODES)
            .then_some(self.trie_commits.as_deref())
            .flatten()
            .map(TrieCommits::begin_disk_write);
        let mut tx = self.db.begin_write().map_err(|e| {
            TrieError::DbError(anyhow::anyhow!("Failed to begin write transaction: {}", e))
        })?;
        write(tx.as_mut())
            .map_err(|e| TrieError::DbError(anyhow::anyhow!("Failed to write batch: {}", e)))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{PinnedSliceResult, PrefixResult};
    use crate::backend::in_memory::InMemoryBackend;
    use ethrex_rlp::encode::RLPEncode;
    use ethrex_trie::node::LeafNode;

    struct CustomBatchView {
        inner: Arc<dyn StorageReadView>,
        mode: BatchMode,
    }

    #[derive(Clone, Copy)]
    enum BatchMode {
        OmitLast,
        DuplicateFirst,
        OutOfRangeIndex,
        ErrorOnGet,
        HitWithoutCallback,
        HitDoubleCallback,
    }

    impl StorageReadView for CustomBatchView {
        fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            if matches!(self.mode, BatchMode::ErrorOnGet) {
                return Err(StoreError::Custom("injected get error".into()));
            }
            self.inner.get(table, key)
        }

        fn get_pinned_with(
            &self,
            table: &'static str,
            key: &[u8],
            f: &mut dyn FnMut(&[u8]),
        ) -> Result<bool, StoreError> {
            match self.mode {
                BatchMode::ErrorOnGet => {
                    Err(StoreError::Custom("injected pinned get error".into()))
                }
                BatchMode::HitWithoutCallback => Ok(true),
                BatchMode::HitDoubleCallback => {
                    let rlp = sample_leaf_rlp(0x55);
                    f(&rlp);
                    f(&rlp);
                    Ok(true)
                }
                _ => self.inner.get_pinned_with(table, key, f),
            }
        }

        fn multi_get_pinned_with(
            &self,
            table: &'static str,
            keys: &[&[u8]],
            f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
        ) {
            match self.mode {
                BatchMode::OmitLast => {
                    for (idx, key) in keys.iter().enumerate().take(keys.len().saturating_sub(1)) {
                        match self.inner.get(table, key) {
                            Ok(Some(v)) => f(idx, Ok(Some(v.as_slice()))),
                            Ok(None) => f(idx, Ok(None)),
                            Err(e) => f(idx, Err(e)),
                        }
                    }
                }
                BatchMode::DuplicateFirst => {
                    for (idx, key) in keys.iter().enumerate() {
                        match self.inner.get(table, key) {
                            Ok(Some(v)) => f(idx, Ok(Some(v.as_slice()))),
                            Ok(None) => f(idx, Ok(None)),
                            Err(e) => f(idx, Err(e)),
                        }
                    }
                    if !keys.is_empty() {
                        f(0, Ok(None));
                    }
                }
                BatchMode::OutOfRangeIndex => {
                    for (idx, key) in keys.iter().enumerate() {
                        match self.inner.get(table, key) {
                            Ok(Some(v)) => f(idx, Ok(Some(v.as_slice()))),
                            Ok(None) => f(idx, Ok(None)),
                            Err(e) => f(idx, Err(e)),
                        }
                    }
                    f(keys.len() + 5, Ok(None));
                }
                BatchMode::ErrorOnGet
                | BatchMode::HitWithoutCallback
                | BatchMode::HitDoubleCallback => {
                    for idx in 0..keys.len() {
                        f(idx, Err(StoreError::Custom("injected batch error".into())));
                    }
                }
            }
        }

        fn prefix_iterator(
            &self,
            table: &'static str,
            prefix: &[u8],
        ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
            self.inner.prefix_iterator(table, prefix)
        }

        fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
            self.inner.first_key(table)
        }

        fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
            self.inner.last_key(table)
        }
    }

    fn sample_leaf_rlp(val: u8) -> Vec<u8> {
        Node::Leaf(LeafNode::new(
            Nibbles::from_raw(&[0x12], true),
            vec![val; 4],
        ))
        .encode_to_vec()
    }

    #[test]
    fn multi_get_decoded_handles_mixed_cfs_and_duplicate_keys() {
        let backend = Arc::new(InMemoryBackend::open().expect("open in-memory backend"));
        let node_key = Nibbles::from_hex(vec![1, 2, 3]);
        let fkv_key = Nibbles::from_hex(vec![0x0a; 65]);
        let missing_node_key = Nibbles::from_hex(vec![4, 5]);
        let rlp_node = sample_leaf_rlp(0x11);
        let rlp_fkv = sample_leaf_rlp(0x22);

        let mut tx = backend.begin_write().expect("begin write");
        tx.put(ACCOUNT_TRIE_NODES, node_key.as_ref(), &rlp_node)
            .expect("put node");
        tx.put(ACCOUNT_FLATKEYVALUE, fkv_key.as_ref(), &rlp_fkv)
            .expect("put fkv");
        tx.commit().expect("commit");

        let db = BackendTrieDB::new_for_accounts(backend, vec![0xff; 64]).expect("open trie db");
        let results = db.multi_get_decoded(&[
            node_key.clone(),
            fkv_key.clone(),
            node_key,
            missing_node_key,
            fkv_key,
        ]);
        let expected_node = Node::decode(&rlp_node).expect("decode node");
        let expected_fkv = Node::decode(&rlp_fkv).expect("decode fkv");
        let decoded: Vec<Option<Node>> = results.into_iter().map(|r| r.expect("ok")).collect();
        assert_eq!(
            decoded,
            vec![
                Some(expected_node.clone()),
                Some(expected_fkv.clone()),
                Some(expected_node),
                None,
                Some(expected_fkv),
            ]
        );
    }

    #[test]
    fn multi_get_decoded_reports_incomplete_duplicate_and_oob_backend_as_db_error() {
        let backend = Arc::new(InMemoryBackend::open().expect("open in-memory backend"));
        let k1 = Nibbles::from_hex(vec![1, 2]);
        let k2 = Nibbles::from_hex(vec![3, 4]);
        let fkv = Nibbles::from_hex(vec![0x0b; 65]);
        let rlp = sample_leaf_rlp(0x33);

        let mut tx = backend.begin_write().expect("begin write");
        tx.put(ACCOUNT_TRIE_NODES, k1.as_ref(), &rlp).expect("put");
        tx.put(ACCOUNT_TRIE_NODES, k2.as_ref(), &rlp).expect("put");
        tx.put(ACCOUNT_FLATKEYVALUE, fkv.as_ref(), &rlp)
            .expect("put");
        tx.commit().expect("commit");

        for mode in [
            BatchMode::OmitLast,
            BatchMode::DuplicateFirst,
            BatchMode::OutOfRangeIndex,
        ] {
            let view = Arc::new(CustomBatchView {
                inner: backend.begin_read().expect("begin read"),
                mode,
            });
            let db =
                BackendTrieDB::new_for_accounts_with_view(backend.clone(), view, vec![0xff; 64])
                    .expect("db");

            // Single-CF batch must surface DbError (never silent Ok(None))
            let single_cf = db.multi_get_decoded(&[k1.clone(), k2.clone()]);
            assert!(
                single_cf
                    .iter()
                    .any(|r| matches!(r, Err(TrieError::DbError(_)))),
                "single-CF violation must return DbError"
            );

            // Mixed-CF batch must also surface DbError
            let mixed_cf = db.multi_get_decoded(&[k1.clone(), fkv.clone(), k2.clone()]);
            assert!(
                mixed_cf
                    .iter()
                    .any(|r| matches!(r, Err(TrieError::DbError(_)))),
                "mixed-CF violation must return DbError"
            );
        }
    }

    #[test]
    fn get_decoded_records_backend_read_metrics_on_hit_miss_and_error() {
        let backend = Arc::new(InMemoryBackend::open().expect("open in-memory backend"));
        let present = Nibbles::from_hex(vec![1, 2]);
        let rlp = sample_leaf_rlp(0x44);
        let mut tx = backend.begin_write().expect("begin write");
        tx.put(ACCOUNT_TRIE_NODES, present.as_ref(), &rlp)
            .expect("put");
        tx.commit().expect("commit");

        let db = BackendTrieDB::new_for_accounts(backend.clone(), vec![0xff; 64]).expect("db");
        let scope = ethrex_common::utils::backend_read_metrics::Scope::enter();
        assert!(db.get_decoded(present.as_ref()).expect("hit").is_some());
        assert_eq!(scope.take().1, 1, "hit must record exactly 1 backend read");

        assert!(db.get_decoded(&[9, 9]).expect("miss").is_none());
        assert_eq!(scope.take().1, 1, "miss must record exactly 1 backend read");

        let err_view = Arc::new(CustomBatchView {
            inner: backend.begin_read().expect("read"),
            mode: BatchMode::ErrorOnGet,
        });
        let err_db =
            BackendTrieDB::new_for_accounts_with_view(backend.clone(), err_view, vec![0xff; 64])
                .expect("db");
        assert!(err_db.get_decoded(present.as_ref()).is_err());
        assert_eq!(
            scope.take().1,
            1,
            "error path must record exactly 1 backend read"
        );

        // Contract violations on get_pinned_with must return DbError and count once.
        for bad_mode in [BatchMode::HitWithoutCallback, BatchMode::HitDoubleCallback] {
            let bad_view = Arc::new(CustomBatchView {
                inner: backend.begin_read().expect("read"),
                mode: bad_mode,
            });
            let bad_db = BackendTrieDB::new_for_accounts_with_view(
                backend.clone(),
                bad_view,
                vec![0xff; 64],
            )
            .expect("db");
            assert!(matches!(
                bad_db.get_decoded(present.as_ref()),
                Err(TrieError::DbError(_))
            ));
            assert_eq!(scope.take().1, 1);
        }
    }
}
