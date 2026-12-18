//! Rebuilding the tries from the snap/2 flat state.
//!
//! From devp2p `caps/snap.md`, "Synchronization algorithm":
//!
//! > Once the flat state is consistent with the latest pivot, reconstruct all
//! > tries locally and verify the resulting root against the last header.
//!
//! This is the only place a snap/2 sync checks its work. snap/1 gets the check
//! for free because healing walks down from the pivot's root and cannot finish
//! unless the trie reaches it; snap/2 removes healing, so the root comparison
//! here is what stands between a corrupt download and a corrupt chain.
//!
//! Each account is written with the root its storage trie actually hashes to,
//! not the one served with it. The served roots come from whichever pivot
//! answered that account's range and disagree with the slots on disk as soon as
//! the pivot moves.

use ethrex_common::{
    H256, U256,
    constants::EMPTY_TRIE_HASH,
    types::{AccountState, BlockHeader},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    Store,
    api::{BulkAccountIter, BulkSlotIter, FlatStateSlotOpener},
    error::StoreError,
    store::StorageUpdates,
};
use ethrex_trie::trie_sorted::trie_from_sorted_accounts_wrap;
use std::cell::Cell;
use std::sync::atomic::Ordering;
use tracing::{debug, info};

use crate::{
    metrics::METRICS,
    sync::{SyncError, snap2::FlatState},
};

/// Count one account written into the rebuilt state trie, for the progress
/// report.
fn count_account_inserted() {
    METRICS
        .account_tries_inserted
        .fetch_add(1, Ordering::Relaxed);
}

/// Count one slot written into a rebuilt storage trie, for the progress report.
fn count_slot_inserted() {
    METRICS.storage_leaves_inserted.inc();
}

/// Hands EthrexDB's bulk loader the slots of one contract at a time, counting
/// each slot into the progress report once.
///
/// The loader opens a contract too large to cache up to three times, for its
/// storage root, its anchors and its writes, and opens contracts in ascending
/// order on every pass. A contract at or below the last one counted is being read
/// again, so its slots are not counted twice. Remembering one hash keeps this
/// free of a set that would grow with every contract on the chain.
struct FlatStateOpener<'a> {
    flat: &'a FlatState,
    last_counted: Cell<Option<H256>>,
    count_slot: fn(),
}

impl<'a> FlatStateOpener<'a> {
    fn new(flat: &'a FlatState) -> Self {
        Self {
            flat,
            last_counted: Cell::new(None),
            count_slot: count_slot_inserted,
        }
    }

    /// Whether this is the first time the slots of `account_hash` are read.
    fn first_read(&self, account_hash: H256) -> bool {
        if self
            .last_counted
            .get()
            .is_some_and(|last| account_hash <= last)
        {
            return false;
        }
        self.last_counted.set(Some(account_hash));
        true
    }
}

impl FlatStateSlotOpener for FlatStateOpener<'_> {
    fn open_slots<'a>(&'a self, account_hash: H256) -> Result<BulkSlotIter<'a>, StoreError> {
        let count_slot = self.first_read(account_hash).then_some(self.count_slot);
        let iter = self.flat.iter_slots(account_hash).map(move |entry| {
            let (slot_hash, raw) = entry.map_err(|e| StoreError::Custom(e.to_string()))?;
            let val = U256::decode(&raw).map_err(StoreError::RLPDecode)?;
            if let Some(count_slot) = count_slot {
                count_slot();
            }
            Ok((slot_hash, val))
        });
        Ok(Box::new(iter))
    }
}

/// Rebuild every trie from `flat` and check the resulting state root against
/// `pivot`.
///
/// A mismatch means the flat state does not describe the pivot: a peer served
/// bad data, an access list was applied out of order or against the wrong fork,
/// or a diff was applied to a key the download had not reached. None of those
/// are attributable here, so the caller has to discard and resync.
pub async fn reconstruct_and_verify(
    store: &Store,
    flat: &FlatState,
    pivot: &BlockHeader,
) -> Result<(), SyncError> {
    reconstruct_and_verify_with_mode(store, flat, pivot, false, None, None).await
}

/// Off-line stage and verify `flat` into an EthrexDB Format v6 staged pivot handle WITHOUT
/// mutating live `ethrexdb.dat`, holding the snap-cycle barrier for `datadir` across blocking
/// reconstruction. Activate under `Store::lock_fcu` via `store.activate_staged_inline_merkle_v2_pivot`.
pub(crate) async fn reconstruct_and_stage_ethrexdb_pivot(
    store: &Store,
    flat: &FlatState,
    pivot: &BlockHeader,
    datadir: &std::path::Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Box<dyn ethrex_storage::api::StagedInlineMerkleV2Pivot>, SyncError> {
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    let cycle_guard = super::super::snap_cycle_barrier(datadir).read_owned().await;
    if cancel.is_cancelled() {
        return Err(SyncError::TargetSuperseded);
    }
    let store = store.clone();
    let flat = flat.clone();
    let pivot = pivot.clone();
    let cancel_clone = cancel.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = cycle_guard;
        if cancel_clone.is_cancelled() {
            return Err(SyncError::TargetSuperseded);
        }
        let accounts: BulkAccountIter<'_> = Box::new(flat.iter_accounts().map(|entry| {
            let (account_hash, encoded) = entry.map_err(|e| StoreError::Custom(e.to_string()))?;
            let account = AccountState::decode(&encoded).map_err(StoreError::RLPDecode)?;
            count_account_inserted();
            Ok((account_hash, account))
        }));
        let opener = FlatStateOpener::new(&flat);

        let staged = match store.stage_inline_merkle_v2_pivot(
            pivot.number,
            pivot.hash(),
            Some(pivot.state_root),
            true,
            accounts,
            &opener,
        ) {
            Ok(handle) => handle,
            Err(StoreError::StateRootMismatch(roots)) => {
                return Err(SyncError::StateRootMismatch(roots.0, roots.1));
            }
            Err(err) => return Err(SyncError::Store(err)),
        };
        let state_root = staged.computed_root();
        if state_root != pivot.state_root {
            return Err(SyncError::StateRootMismatch(pivot.state_root, state_root));
        }
        info!(
            block = pivot.number,
            root = %state_root,
            "snap/2 EthrexDB v6 staged reconstruction matches the pivot state root"
        );
        Ok(staged)
    })
    .await?
}

/// Like [`reconstruct_and_verify`], but on inline-Merkle v2 retains the durable
/// pivot-installation manifest and previous database backup until the caller
/// finishes RocksDB canonical activation and calls `complete_pivot_installation`,
/// and holds the snap-cycle barrier for `datadir` across blocking reconstruction
/// so cancellation can never race subsequent scratch cleanup.
pub(crate) async fn reconstruct_and_verify_staged_pivot(
    store: &Store,
    flat: &FlatState,
    pivot: &BlockHeader,
    datadir: &std::path::Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), SyncError> {
    reconstruct_and_verify_with_mode(store, flat, pivot, true, Some(datadir), Some(cancel)).await
}

async fn reconstruct_and_verify_with_mode(
    store: &Store,
    flat: &FlatState,
    pivot: &BlockHeader,
    staged_pivot: bool,
    datadir: Option<&std::path::Path>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Result<(), SyncError> {
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err(SyncError::TargetSuperseded);
    }
    if store.is_inline_merkle_v2() {
        let _cycle_guard = match datadir {
            Some(dir) => Some(super::super::snap_cycle_barrier(dir).read_owned().await),
            None => None,
        };
        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(SyncError::TargetSuperseded);
        }
        let store = store.clone();
        let flat = flat.clone();
        let pivot = pivot.clone();
        let cancel_clone = cancel.cloned();
        return tokio::task::spawn_blocking(move || {
            let _guard = _cycle_guard;
            if cancel_clone
                .as_ref()
                .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            {
                return Err(SyncError::TargetSuperseded);
            }
            reconstruct_and_verify_inline_merkle_v2(&store, &flat, &pivot, staged_pivot)
        })
        .await?;
    }

    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err(SyncError::TargetSuperseded);
    }
    let storage_roots = build_storage_tries(store, flat).await?;
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return Err(SyncError::TargetSuperseded);
    }
    let state_root = build_state_trie(store, flat, &storage_roots)?;

    if state_root != pivot.state_root {
        return Err(SyncError::StateRootMismatch(pivot.state_root, state_root));
    }
    info!(
        block = pivot.number,
        root = %state_root,
        "snap/2 reconstruction matches the pivot state root"
    );
    Ok(())
}

/// Stream `flat` directly into an inline-Merkle v2 backend (`ethrexdb` Format v6)
/// with strictly bounded memory, staging verification, and atomic activation.
fn reconstruct_and_verify_inline_merkle_v2(
    store: &Store,
    flat: &FlatState,
    pivot: &BlockHeader,
    staged_pivot: bool,
) -> Result<(), SyncError> {
    let accounts: BulkAccountIter<'_> = Box::new(flat.iter_accounts().map(|entry| {
        let (account_hash, encoded) = entry.map_err(|e| StoreError::Custom(e.to_string()))?;
        let account = AccountState::decode(&encoded).map_err(StoreError::RLPDecode)?;
        count_account_inserted();
        Ok((account_hash, account))
    }));
    let opener = FlatStateOpener::new(flat);

    let load_res = if staged_pivot {
        store.bulk_load_inline_merkle_v2_staged_pivot(
            pivot.number,
            pivot.hash(),
            Some(pivot.state_root),
            true,
            accounts,
            &opener,
        )
    } else {
        store.bulk_load_inline_merkle_v2(
            pivot.number,
            pivot.hash(),
            Some(pivot.state_root),
            true,
            accounts,
            &opener,
        )
    };
    let state_root = match load_res {
        Ok(root) => root,
        Err(StoreError::StateRootMismatch(roots)) => {
            return Err(SyncError::StateRootMismatch(roots.0, roots.1));
        }
        Err(err) => return Err(SyncError::Store(err)),
    };

    if state_root != pivot.state_root {
        return Err(SyncError::StateRootMismatch(pivot.state_root, state_root));
    }
    info!(
        block = pivot.number,
        root = %state_root,
        "snap/2 inline-Merkle v2 reconstruction matches the pivot state root"
    );
    Ok(())
}

/// A contract with at least this many slots is built with the bulk sorted-trie
/// builder rather than slot by slot.
///
/// The builder constructs bottom-up from sorted leaves instead of descending
/// from the root once per slot, but it spawns its own writer pool per call. For
/// a contract with a handful of slots that pool costs more than the descents it
/// saves, and most contracts have a handful of slots.
const BULK_STORAGE_TRIE_SLOTS: usize = 1024;

/// Storage trie nodes buffered before a write transaction is opened.
///
/// Writing each contract as it is built opens one transaction per contract,
/// which on a full state is the dominant cost of this pass.
const STORAGE_WRITE_BATCH_NODES: usize = 20_000;

/// Build one storage trie per account holding slots, returning what each hashes
/// to, plus the empty root for every account served with storage that has no
/// slots left.
///
/// Single-threaded across accounts, unlike the snap/1 storage insert which fans
/// out across a thread pool.
#[allow(clippy::arithmetic_side_effects)]
async fn build_storage_tries(
    store: &Store,
    flat: &FlatState,
) -> Result<std::collections::BTreeMap<H256, H256>, SyncError> {
    let mut storage_roots = std::collections::BTreeMap::new();
    let mut pending: StorageUpdates = Vec::new();
    let mut pending_nodes = 0usize;
    let mut contracts = 0u64;

    // The account stream names every account; only those with slots get a trie.
    for entry in flat.iter_accounts() {
        let (account_hash, encoded) = entry?;
        let mut slots = flat.iter_slots(account_hash);

        // Take enough slots to tell the two builders apart without materializing
        // a large contract, which is exactly the case the bulk path exists for.
        let mut head: Vec<(H256, Vec<u8>)> = Vec::new();
        for entry in slots.by_ref().take(BULK_STORAGE_TRIE_SLOTS) {
            head.push(entry?);
        }
        if head.is_empty() {
            // No slots means an empty storage trie, whatever root the account
            // was served with. A non-empty served root is either storage the
            // access lists cleared since, which would otherwise miss the pivot
            // root on every attempt, or storage the download never received,
            // which would otherwise verify with no trie behind it. Recording
            // only these keeps the map from holding every account in the state.
            if AccountState::decode(&encoded)?.storage_root != *EMPTY_TRIE_HASH {
                storage_roots.insert(account_hash, *EMPTY_TRIE_HASH);
            }
            continue;
        }

        let trie = store.open_direct_storage_trie(account_hash, *EMPTY_TRIE_HASH)?;
        let storage_root = if head.len() < BULK_STORAGE_TRIE_SLOTS {
            let mut trie = trie;
            for (slot_hash, value) in head {
                trie.insert(slot_hash.0.to_vec(), value)?;
                count_slot_inserted();
            }
            // These tries have fewer than BULK_STORAGE_TRIE_SLOTS leaves.
            // Dispatching a parallel root commit for every small contract can
            // cost more than hashing its children on this thread.
            let (storage_root, changes) =
                trie.collect_changes_since_last_hash_sequential(&NativeCrypto);
            pending_nodes += changes.len();
            pending.push((account_hash, changes));
            if pending_nodes >= STORAGE_WRITE_BATCH_NODES {
                store
                    .write_storage_trie_nodes_batch(std::mem::take(&mut pending))
                    .await?;
                pending_nodes = 0;
            }
            storage_root
        } else {
            // The bulk builder writes through the trie's own db, so these nodes
            // never join the batch above. Surface any underlying iterator error
            // after consuming the stream.
            let mut slot_failure: Option<SyncError> = None;
            let mut sorted = head
                .into_iter()
                .chain(slots.filter_map(|entry| match entry {
                    Ok(pair) => Some(pair),
                    Err(err) => {
                        slot_failure.get_or_insert(err);
                        None
                    }
                }))
                .inspect(|_| count_slot_inserted());
            let root = trie_from_sorted_accounts_wrap(trie.db(), &mut sorted)
                .map_err(SyncError::TrieGenerationError)?;
            drop(sorted);
            if let Some(err) = slot_failure {
                return Err(err);
            }
            root
        };

        storage_roots.insert(account_hash, storage_root);
        contracts += 1;
    }

    if !pending.is_empty() {
        store.write_storage_trie_nodes_batch(pending).await?;
    }

    debug!("snap/2 reconstruction built {contracts} storage tries");
    Ok(storage_roots)
}

/// Build the account trie, writing each contract's reconstructed storage root
/// in place of the served one.
fn build_state_trie(
    store: &Store,
    flat: &FlatState,
    storage_roots: &std::collections::BTreeMap<H256, H256>,
) -> Result<H256, SyncError> {
    let trie = store.open_direct_state_trie(*EMPTY_TRIE_HASH)?;
    let mut failure: Option<SyncError> = None;

    // `trie_from_sorted_accounts_wrap` consumes an infallible stream, so a
    // decode or iteration error is parked here and surfaced afterwards. The
    // account it failed on is skipped, which changes the root, so the error
    // must be checked before the root is trusted.
    let mut accounts = flat.iter_accounts().filter_map(|entry| {
        let (account_hash, encoded) = match entry {
            Ok(entry) => entry,
            Err(err) => {
                failure.get_or_insert(err);
                return None;
            }
        };
        count_account_inserted();
        let Some(root) = storage_roots.get(&account_hash) else {
            return Some((account_hash, encoded));
        };
        match AccountState::decode(&encoded) {
            Ok(mut account) => {
                account.storage_root = *root;
                Some((account_hash, account.encode_to_vec()))
            }
            Err(err) => {
                failure.get_or_insert(SyncError::Rlp(err));
                None
            }
        }
    });

    let state_root = trie_from_sorted_accounts_wrap(trie.db(), &mut accounts)
        .map_err(SyncError::TrieGenerationError)?;
    drop(accounts);

    match failure {
        Some(err) => Err(err),
        None => Ok(state_root),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static COUNTED: AtomicU64 = AtomicU64::new(0);

    fn count() {
        COUNTED.fetch_add(1, Ordering::Relaxed);
    }

    /// The bulk loader reads a large contract's slots up to three times, and
    /// each slot SHALL be counted once, on the first read.
    #[test]
    fn slots_read_again_are_counted_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let flat = FlatState::open(dir.path()).expect("flat state");
        let (small, large) = (H256::repeat_byte(0x10), H256::repeat_byte(0x20));
        for n in 1..=2u64 {
            flat.put_slot(small, H256::from_low_u64_be(n), U256::from(n))
                .expect("put slot");
        }
        for n in 1..=5u64 {
            flat.put_slot(large, H256::from_low_u64_be(n), U256::from(n))
                .expect("put slot");
        }
        let opener = FlatStateOpener {
            flat: &flat,
            last_counted: Cell::new(None),
            count_slot: count,
        };
        let read = |account| {
            let mut slots = 0;
            for slot in opener.open_slots(account).expect("open") {
                slot.expect("slot");
                slots += 1;
            }
            slots
        };

        // The first pass reads both contracts, the next ones the large one again.
        assert_eq!(read(small), 2);
        assert_eq!(read(large), 5);
        assert_eq!(read(large), 5);
        assert_eq!(read(large), 5);
        assert_eq!(read(small), 2);

        assert_eq!(COUNTED.load(Ordering::Relaxed), 7);
    }
}
