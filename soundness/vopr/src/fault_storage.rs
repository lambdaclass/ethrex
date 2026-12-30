#![forbid(unsafe_code)]

//! Deterministic volatile-page-cache fault-injecting `StorageBackend`.
//!
//! Wraps ethrex's real [`InMemoryBackend`] to preserve exact production semantics
//! (including `TRANSACTION_LOCATIONS` merge operators and snapshot isolation) while
//! tracking committed write batches across two distinct persistence tiers:
//!
//! - `durable_batches`: write batches already synced via [`StorageBackend::flush`]
//!   (modeling `fsync`ed disk state).
//! - `volatile_batches`: write batches committed to memory/OS page cache but NOT yet
//!   `fsync`ed (modeling RocksDB `sync = false` durability windows).
//!
//! On simulated power loss ([`FaultInjectingStorage::simulate_power_cut`]), unsynced
//! volatile batches are dropped either entirely or after a deterministic WAL prefix,
//! producing a brand-new backend instance for reopening a real `ethrex_storage::Store`.
//!
//! Also supports deterministic read bit-flip probes and transient write I/O errors so
//! the VOPR can verify fail-closed corruption detection and write-atomicity retry.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ethrex_common::H256;
use ethrex_common::types::BlockHeader;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::api::tables::{CANONICAL_BLOCK_HASHES, CHAIN_DATA, HEADERS};
use ethrex_storage::api::{
    PrefixResult, StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch,
};
use ethrex_storage::backend::in_memory::InMemoryBackend;
use ethrex_storage::error::StoreError;
use ethrex_storage::utils::ChainDataIndex;

/// One atomic operation inside a committed write batch.
#[derive(Debug, Clone)]
pub enum RecordedOp {
    ClearTable(&'static str),
    PutBatch(&'static str, Vec<(Vec<u8>, Vec<u8>)>),
    Delete(&'static str, Vec<u8>),
    DeleteRange(&'static str, Vec<u8>, Vec<u8>),
    Merge(&'static str, Vec<u8>, Vec<u8>),
}

/// Strategy used when cutting power to a node's storage backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerCutMode {
    /// Drop every unsynced write batch in the volatile page cache (worst-case power cut).
    DropAllUnsynced,
    /// Preserve the first `keep_prefix` unsynced batches (WAL-ordered partial flush) and
    /// lose the remaining suffix.
    KeepVolatilePrefix(usize),
    /// Planted-bug mode: removes the exact verified durable canonical header key
    /// `target_header_key` from the replayed durable batches, simulating a broken fsync
    /// that loses an already-acknowledged durable canonical header on power loss.
    PlantedDropDurableHeader { target_header_key: Vec<u8> },
}

/// Summary of what happened during a simulated power cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerCutReport {
    pub durable_batches_kept: usize,
    pub volatile_batches_kept: usize,
    pub volatile_batches_dropped: usize,
    pub targeted_durable_removed: bool,
}

/// Optional deterministic read bit-flip probe targeting a specific `(table, key)`.
#[derive(Debug, Clone)]
pub struct ReadBitflipRule {
    pub table: &'static str,
    pub key: Vec<u8>,
    pub byte_offset: usize,
    pub bit_mask: u8,
}

#[derive(Debug)]
struct FaultState {
    durable_batches: Vec<Vec<RecordedOp>>,
    volatile_batches: Vec<Vec<RecordedOp>>,
    fail_next_write: bool,
    read_bitflip: Option<ReadBitflipRule>,
    total_writes_committed: u64,
    total_flushes: u64,
    total_write_errors_injected: u64,
    total_bitflips_applied: u64,
}

impl FaultState {
    fn new() -> Self {
        Self {
            durable_batches: Vec::new(),
            volatile_batches: Vec::new(),
            fail_next_write: false,
            read_bitflip: None,
            total_writes_committed: 0,
            total_flushes: 0,
            total_write_errors_injected: 0,
            total_bitflips_applied: 0,
        }
    }
}

/// Independent raw-backend snapshot of persisted canonical chain state read directly
/// from `CHAIN_DATA`, `CANONICAL_BLOCK_HASHES`, and `HEADERS` (completely bypassing
/// `Store`'s in-memory caches!).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedCanonicalSnapshot {
    pub latest_block_number: Option<u64>,
    pub canonical_hashes: BTreeMap<u64, H256>,
    /// Any canonical height in `0..=latest` whose header bytes in `HEADERS` are missing,
    /// fail RLP decoding, or do not hash back to the stored canonical hash.
    pub missing_or_corrupt_headers: Vec<(u64, H256, String)>,
}

/// Fault-injecting `StorageBackend` modeling durable vs. volatile page-cache state.
#[derive(Debug)]
pub struct FaultInjectingStorage {
    live: Arc<InMemoryBackend>,
    state: Arc<Mutex<FaultState>>,
}

impl FaultInjectingStorage {
    /// Opens an empty fault-injecting storage backend.
    pub fn open() -> Result<Self, StoreError> {
        let live = InMemoryBackend::open()?;
        Ok(Self {
            live: Arc::new(live),
            state: Arc::new(Mutex::new(FaultState::new())),
        })
    }

    /// Returns the number of currently unsynced write batches in the volatile buffer.
    pub fn volatile_batch_count(&self) -> usize {
        self.state
            .lock()
            .map_or(0, |guard| guard.volatile_batches.len())
    }

    /// Returns the number of fsynced durable write batches.
    pub fn durable_batch_count(&self) -> usize {
        self.state
            .lock()
            .map_or(0, |guard| guard.durable_batches.len())
    }

    /// Coalesces all volatile write batches committed since index `base_len` into a single
    /// deterministic logical WAL frame (eliminating async persistence worker batch-splitting
    /// nondeterminism across deep reorgs and multi-block writes).
    ///
    /// Returns `true` if a new logical WAL frame was produced (`volatile_batches.len() == base_len + 1`).
    pub fn coalesce_volatile_since(&self, base_len: usize) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if guard.volatile_batches.len() <= base_len {
            return false;
        }
        let tail: Vec<Vec<RecordedOp>> = guard.volatile_batches.drain(base_len..).collect();
        let mut combined = Vec::new();
        for batch in tail {
            for mut op in batch {
                if let RecordedOp::PutBatch(_, ref mut pairs) = op {
                    pairs.sort_by(|a, b| a.0.cmp(&b.0));
                }
                combined.push(op);
            }
        }
        if combined.is_empty() {
            return false;
        }
        guard.volatile_batches.push(combined);
        true
    }

    /// Reads the complete persisted canonical chain directly from the underlying
    /// `InMemoryBackend` KV tables (`CHAIN_DATA`, `CANONICAL_BLOCK_HASHES`, `HEADERS`),
    /// completely bypassing `Store`'s in-memory caches and enumerating EVERY entry in
    /// `CANONICAL_BLOCK_HASHES` with no upper height bound!
    pub fn read_persisted_canonical_chain(&self) -> Result<PersistedCanonicalSnapshot, StoreError> {
        let view = self.live.begin_read()?;
        let latest_key = (ChainDataIndex::LatestBlockNumber as u8).encode_to_vec();
        let latest_block_number = match view.get(CHAIN_DATA, &latest_key)? {
            Some(bytes) => {
                let arr: [u8; 8] = bytes.try_into().map_err(|_| {
                    StoreError::Custom("CHAIN_DATA LatestBlockNumber is not 8 bytes".to_string())
                })?;
                Some(u64::from_le_bytes(arr))
            }
            None => None,
        };

        let mut canonical_hashes = BTreeMap::new();
        for entry in view.prefix_iterator(CANONICAL_BLOCK_HASHES, &[])? {
            let (raw_key, raw_hash) = entry?;
            let key_arr: [u8; 8] = raw_key.as_ref().try_into().map_err(|_| {
                StoreError::Custom(format!(
                    "CANONICAL_BLOCK_HASHES key is not 8 bytes (len={})",
                    raw_key.len()
                ))
            })?;
            let height = u64::from_le_bytes(key_arr);
            let hash = H256::decode(&raw_hash)?;
            canonical_hashes.insert(height, hash);
        }

        let mut missing_or_corrupt_headers = Vec::new();
        if let Some(latest) = latest_block_number {
            for h in 0..=latest {
                match canonical_hashes.get(&h) {
                    Some(&hash) => {
                        let key = hash.encode_to_vec();
                        match view.get(HEADERS, &key)? {
                            None => missing_or_corrupt_headers.push((
                                h,
                                hash,
                                "missing header bytes in HEADERS table".to_string(),
                            )),
                            Some(raw_hdr) => {
                                let actual = ethrex_common::utils::keccak(&raw_hdr);
                                if actual != hash {
                                    missing_or_corrupt_headers.push((
                                        h,
                                        hash,
                                        format!("header bytes hash to {actual:#x}"),
                                    ));
                                } else if let Err(e) = BlockHeader::decode(&raw_hdr) {
                                    missing_or_corrupt_headers.push((
                                        h,
                                        hash,
                                        format!("header RLP decode failed: {e}"),
                                    ));
                                }
                            }
                        }
                    }
                    None => missing_or_corrupt_headers.push((
                        h,
                        H256::zero(),
                        "missing CANONICAL_BLOCK_HASHES entry".to_string(),
                    )),
                }
            }
        }

        Ok(PersistedCanonicalSnapshot {
            latest_block_number,
            canonical_hashes,
            missing_or_corrupt_headers,
        })
    }

    /// Arms a one-shot transient write I/O error on the next `StorageWriteBatch::commit`.
    pub fn arm_next_write_error(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.fail_next_write = true;
        }
    }

    /// Arms a deterministic read bit-flip probe on `(table, key)`.
    pub fn set_read_bitflip(&self, rule: Option<ReadBitflipRule>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.read_bitflip = rule;
        }
    }

    /// Returns cumulative `(writes_committed, flushes, write_errors_injected, bitflips_applied)`.
    pub fn counters(&self) -> (u64, u64, u64, u64) {
        self.state.lock().map_or((0, 0, 0, 0), |g| {
            (
                g.total_writes_committed,
                g.total_flushes,
                g.total_write_errors_injected,
                g.total_bitflips_applied,
            )
        })
    }

    /// Cuts power according to `mode`, replaying surviving batches into a brand-new
    /// backend ready to be mounted in a freshly reopened `ethrex_storage::Store`.
    pub fn simulate_power_cut(
        &self,
        mode: &PowerCutMode,
    ) -> Result<(Self, PowerCutReport), StoreError> {
        let (durable_snapshot, volatile_snapshot) = {
            let guard = self
                .state
                .lock()
                .map_err(|_| StoreError::Custom("fault storage lock poisoned".to_string()))?;
            (
                guard.durable_batches.clone(),
                guard.volatile_batches.clone(),
            )
        };

        let mut surviving_durable = durable_snapshot;
        let mut targeted_durable_removed = false;
        let (volatile_kept_slice, volatile_dropped) = match mode {
            PowerCutMode::DropAllUnsynced => (&volatile_snapshot[..0], volatile_snapshot.len()),
            PowerCutMode::KeepVolatilePrefix(keep) => {
                let k = (*keep).min(volatile_snapshot.len());
                (&volatile_snapshot[..k], volatile_snapshot.len() - k)
            }
            PowerCutMode::PlantedDropDurableHeader { target_header_key } => {
                for batch in &mut surviving_durable {
                    for op in batch {
                        if let RecordedOp::PutBatch(table, pairs) = op
                            && *table == HEADERS
                        {
                            let before = pairs.len();
                            pairs.retain(|(k, _)| k != target_header_key);
                            if pairs.len() < before {
                                targeted_durable_removed = true;
                            }
                        }
                    }
                }
                (&volatile_snapshot[..0], volatile_snapshot.len())
            }
        };

        let fresh_live = InMemoryBackend::open()?;
        for batch in &surviving_durable {
            replay_batch(&fresh_live, batch)?;
        }
        for batch in volatile_kept_slice {
            replay_batch(&fresh_live, batch)?;
        }

        let mut new_durable = surviving_durable;
        new_durable.extend_from_slice(volatile_kept_slice);

        let report = PowerCutReport {
            durable_batches_kept: new_durable.len() - volatile_kept_slice.len(),
            volatile_batches_kept: volatile_kept_slice.len(),
            volatile_batches_dropped: volatile_dropped,
            targeted_durable_removed,
        };

        let mut new_state = FaultState::new();
        new_state.durable_batches = new_durable;

        Ok((
            Self {
                live: Arc::new(fresh_live),
                state: Arc::new(Mutex::new(new_state)),
            },
            report,
        ))
    }
}

fn replay_batch(backend: &InMemoryBackend, ops: &[RecordedOp]) -> Result<(), StoreError> {
    let mut pending_batch: Option<Box<dyn StorageWriteBatch + 'static>> = None;
    for op in ops {
        match op {
            RecordedOp::ClearTable(table) => {
                if let Some(mut tx) = pending_batch.take() {
                    tx.commit()?;
                }
                backend.clear_table(table)?;
            }
            RecordedOp::PutBatch(table, pairs) => {
                let tx = match pending_batch.as_mut() {
                    Some(tx) => tx,
                    None => pending_batch.insert(backend.begin_write()?),
                };
                tx.put_batch(table, pairs.clone())?;
            }
            RecordedOp::Delete(table, key) => {
                let tx = match pending_batch.as_mut() {
                    Some(tx) => tx,
                    None => pending_batch.insert(backend.begin_write()?),
                };
                tx.delete(table, key)?;
            }
            RecordedOp::DeleteRange(table, start, end) => {
                let tx = match pending_batch.as_mut() {
                    Some(tx) => tx,
                    None => pending_batch.insert(backend.begin_write()?),
                };
                tx.delete_range(table, start, end)?;
            }
            RecordedOp::Merge(table, key, operand) => {
                let tx = match pending_batch.as_mut() {
                    Some(tx) => tx,
                    None => pending_batch.insert(backend.begin_write()?),
                };
                tx.merge(table, key, operand)?;
            }
        }
    }
    if let Some(mut tx) = pending_batch {
        tx.commit()?;
    }
    Ok(())
}

impl StorageBackend for FaultInjectingStorage {
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| StoreError::Custom("fault storage lock poisoned".to_string()))?;
        self.live.clear_table(table)?;
        guard
            .volatile_batches
            .push(vec![RecordedOp::ClearTable(table)]);
        Ok(())
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let inner = self.live.begin_read()?;
        Ok(Arc::new(FaultReadView {
            inner,
            state: Arc::clone(&self.state),
        }))
    }

    fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        let inner = self.live.begin_snapshot_read()?;
        Ok(Arc::new(FaultReadView {
            inner,
            state: Arc::clone(&self.state),
        }))
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        Ok(Box::new(FaultWriteBatch {
            live: Arc::clone(&self.live),
            state: Arc::clone(&self.state),
            ops: Vec::new(),
        }))
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView + 'static>, StoreError> {
        let inner = self.live.begin_locked(table_name)?;
        Ok(Box::new(FaultLockedView {
            inner,
            table_name,
            state: Arc::clone(&self.state),
        }))
    }

    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError> {
        self.live.create_checkpoint(path)
    }

    fn flush(&self) -> Result<(), StoreError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| StoreError::Custom("fault storage lock poisoned".to_string()))?;
        self.live.flush()?;
        let drained = std::mem::take(&mut guard.volatile_batches);
        guard.durable_batches.extend(drained);
        guard.total_flushes += 1;
        Ok(())
    }
}

struct FaultWriteBatch {
    live: Arc<InMemoryBackend>,
    state: Arc<Mutex<FaultState>>,
    ops: Vec<RecordedOp>,
}

impl StorageWriteBatch for FaultWriteBatch {
    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError> {
        self.ops.push(RecordedOp::PutBatch(table, batch));
        Ok(())
    }

    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
        self.ops.push(RecordedOp::Delete(table, key.to_vec()));
        Ok(())
    }

    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), StoreError> {
        self.ops
            .push(RecordedOp::DeleteRange(table, start.to_vec(), end.to_vec()));
        Ok(())
    }

    fn merge(&mut self, table: &'static str, key: &[u8], operand: &[u8]) -> Result<(), StoreError> {
        self.ops
            .push(RecordedOp::Merge(table, key.to_vec(), operand.to_vec()));
        Ok(())
    }

    fn commit(&mut self) -> Result<(), StoreError> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| StoreError::Custom("fault storage lock poisoned".to_string()))?;
        if guard.fail_next_write {
            guard.fail_next_write = false;
            guard.total_write_errors_injected += 1;
            return Err(StoreError::Custom(
                "vopr injected transient write I/O error".to_string(),
            ));
        }

        // Apply against `self.live` BEFORE taking `self.ops`, so if replay fails the
        // pending batch remains intact and unpublished.
        replay_batch(&self.live, &self.ops)?;
        let ops = std::mem::take(&mut self.ops);
        guard.volatile_batches.push(ops);
        guard.total_writes_committed += 1;
        Ok(())
    }
}

fn maybe_apply_bitflip(
    state: &Arc<Mutex<FaultState>>,
    table: &'static str,
    key: &[u8],
    value: &mut [u8],
) {
    if let Ok(mut guard) = state.lock() {
        let matched = guard
            .read_bitflip
            .as_ref()
            .is_some_and(|rule| rule.table == table && rule.key.as_slice() == key);
        if matched
            && let Some(rule) = guard.read_bitflip.as_ref()
            && !value.is_empty()
        {
            let idx = rule.byte_offset % value.len();
            value[idx] ^= rule.bit_mask;
            guard.total_bitflips_applied += 1;
        }
    }
}

struct FaultReadView {
    inner: Arc<dyn StorageReadView>,
    state: Arc<Mutex<FaultState>>,
}

impl StorageReadView for FaultReadView {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let mut val = self.inner.get(table, key)?;
        if let Some(bytes) = val.as_mut() {
            maybe_apply_bitflip(&self.state, table, key, bytes);
        }
        Ok(val)
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        let inner_iter = self.inner.prefix_iterator(table, prefix)?;
        let state = Arc::clone(&self.state);
        Ok(Box::new(inner_iter.map(move |item| {
            item.map(|(k, mut v)| {
                maybe_apply_bitflip(&state, table, &k, &mut v);
                (k, v)
            })
        })))
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.first_key(table)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.last_key(table)
    }
}

struct FaultLockedView {
    inner: Box<dyn StorageLockedView + 'static>,
    table_name: &'static str,
    state: Arc<Mutex<FaultState>>,
}

impl StorageLockedView for FaultLockedView {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let mut val = self.inner.get(key)?;
        if let Some(bytes) = val.as_mut() {
            maybe_apply_bitflip(&self.state, self.table_name, key, bytes);
        }
        Ok(val)
    }
}
