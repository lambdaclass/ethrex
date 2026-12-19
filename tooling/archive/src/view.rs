//! Readers over one archived block's state: flat account and storage values
//! ([`ArchiveStateView`]) and trie nodes ([`ArchiveTrieDB`], or the rebuilt tries of
//! [`crate::sparse`]).

use std::sync::Arc;

use ethrex_common::{Address, H256, U256, types::AccountState, utils::keccak};
use ethrex_rlp::decode::RLPDecode;
use ethrex_storage::{
    UNCOMPUTED_STORAGE_ROOT, apply_prefix, archive::HistoricalStateView, error::StoreError,
    trie::classify_trie_key,
};
use ethrex_trie::{EMPTY_TRIE_HASH, Nibbles, TrieDB, TrieError};
use rayon::prelude::*;

use crate::{
    index::HistoryCf,
    lookup::{HistoryCursors, HistoryReader},
    native_merkle::{NativeAccountTrieDB, NativeSparseTries, NativeStorageTrieDB},
    sparse::{SparseAccountTrieDB, SparseStorageTrieDB, SparseTries, io_fan_out_pool},
};

/// Trie keys one task of a batched trie read looks up, through one iterator of the archive.
/// From two tasks' worth on, the tasks run at once (see [`ArchiveTrieDB::multi_get`]).
const NODES_PER_READ_TASK: usize = 256;

/// Flat-key-value key of the account whose hashed address is `hashed_address`: the hashed
/// address as nibbles, plus the leaf flag.
pub(crate) fn account_leaf_key(hashed_address: H256) -> Vec<u8> {
    Nibbles::from_bytes(hashed_address.as_bytes()).into_vec()
}

/// Flat-key-value key of storage slot `storage_key` of the account whose hashed address is
/// `hashed_address`: the account prefix, then the hashed slot as nibbles plus the leaf flag.
fn storage_leaf_key(hashed_address: H256, storage_key: H256) -> Vec<u8> {
    hashed_storage_leaf_key(hashed_address, keccak(storage_key.to_fixed_bytes()))
}

/// [`storage_leaf_key`] of a slot whose hashed key is `hashed_slot`.
pub(crate) fn hashed_storage_leaf_key(hashed_address: H256, hashed_slot: H256) -> Vec<u8> {
    apply_prefix(
        Some(hashed_address),
        Nibbles::from_bytes(hashed_slot.as_bytes()),
    )
    .into_vec()
}

/// How a view opens its block's tries.
pub(crate) enum Tries {
    /// The archive keeps no trie nodes.
    None,
    /// Trie history holds the block's tries as they were.
    Direct,
    /// A legacy sparse archive's block that is not a checkpoint: its tries are rebuilt from one.
    Sparse(Arc<SparseTries>),
    /// A native inline-Merkle (`EthrexDB` v6) sparse archive: tries are lazily reconstructed from
    /// native depth-3 checkpoint commitments and historical flat prefix scans.
    NativeSparse(Arc<NativeSparseTries>),
}

/// Reads of one archived block, from a pinned version of the archive.
pub struct ArchiveStateView {
    reader: HistoryReader,
    tries: Tries,
}

impl ArchiveStateView {
    pub(crate) fn new(reader: HistoryReader, tries: Tries) -> Self {
        Self { reader, tries }
    }

    fn account_by_hash(&self, hashed_address: H256) -> Result<Option<AccountState>, StoreError> {
        self.reader
            .lookup(HistoryCf::AccountFlat, &account_leaf_key(hashed_address))?
            .map(|encoded| AccountState::decode(&encoded).map_err(StoreError::from))
            .transpose()
    }
}

impl HistoricalStateView for ArchiveStateView {
    /// The account as of the block. Inside a window of blocks merkleized together, flat
    /// history may hold no storage root for it ([`UNCOMPUTED_STORAGE_ROOT`]); a sparse
    /// archive's view gives the one its rebuilt tries compute instead. A plain archive keeps
    /// no trie to compute it from, and gives the placeholder, which still reads as storage
    /// that is not empty.
    fn account_state(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        let hashed_address = keccak(address.to_fixed_bytes());
        let account = self.account_by_hash(hashed_address)?;
        if let (Some(state), Tries::Sparse(tries)) = (&account, &self.tries)
            && state.storage_root == UNCOMPUTED_STORAGE_ROOT
        {
            return tries.exact_account_state(hashed_address);
        }
        Ok(account)
    }

    /// The account as of the block, straight from flat history: inside a window merkleized
    /// once, its storage root may be [`UNCOMPUTED_STORAGE_ROOT`], which a sparse archive's
    /// [`Self::account_state`] would rebuild its tries to compute.
    fn account_info(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        self.account_by_hash(keccak(address.to_fixed_bytes()))
    }

    fn storage_at(&self, address: Address, storage_key: H256) -> Result<Option<U256>, StoreError> {
        // A slot belongs to the account as it was at this block: no account, or one with an
        // empty storage trie, has no slots.
        let hashed_address = keccak(address.to_fixed_bytes());
        let Some(account) = self.account_by_hash(hashed_address)? else {
            return Ok(None);
        };
        if account.storage_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        self.reader
            .lookup(
                HistoryCf::StorageFlat,
                &storage_leaf_key(hashed_address, storage_key),
            )?
            .map(|encoded| U256::decode(&encoded).map_err(StoreError::from))
            .transpose()
    }

    fn storage_at_hashed_batch(
        &self,
        slots: &[(H256, H256, H256)],
    ) -> Result<Vec<Option<U256>>, StoreError> {
        let mut results = vec![None; slots.len()];
        let mut positions: Vec<usize> = Vec::with_capacity(slots.len());
        let mut keys: Vec<Vec<u8>> = Vec::with_capacity(slots.len());
        for (i, &(hashed_address, storage_root, storage_key)) in slots.iter().enumerate() {
            if storage_root == EMPTY_TRIE_HASH {
                continue;
            }
            positions.push(i);
            keys.push(storage_leaf_key(hashed_address, storage_key));
        }
        if keys.is_empty() {
            return Ok(results);
        }
        let raw_values =
            self.reader
                .lookup_many(HistoryCf::StorageFlat, &keys, |k: &Vec<u8>| k.clone())?;
        for (pos, raw) in positions.into_iter().zip(raw_values) {
            if let Some(encoded) = raw {
                results[pos] = Some(U256::decode(&encoded).map_err(StoreError::from)?);
            }
        }
        Ok(results)
    }

    fn account_trie_db(&self) -> Option<Box<dyn TrieDB>> {
        match &self.tries {
            Tries::None => None,
            Tries::Direct => Some(Box::new(ArchiveTrieDB::new(self.reader.clone(), None))),
            Tries::Sparse(tries) => Some(Box::new(SparseAccountTrieDB::new(tries.clone()))),
            Tries::NativeSparse(tries) => Some(Box::new(NativeAccountTrieDB::new(tries.clone()))),
        }
    }

    fn storage_trie_db(&self, hashed_address: H256) -> Option<Box<dyn TrieDB>> {
        match &self.tries {
            Tries::None => None,
            Tries::Direct => Some(Box::new(ArchiveTrieDB::new(
                self.reader.clone(),
                Some(hashed_address),
            ))),
            Tries::Sparse(tries) => Some(Box::new(SparseStorageTrieDB::new(
                tries.clone(),
                hashed_address,
            ))),
            Tries::NativeSparse(tries) => Some(Box::new(NativeStorageTrieDB::new(
                tries.clone(),
                hashed_address,
            ))),
        }
    }
}

/// A read-only [`TrieDB`] over the account trie, or one storage trie, as of one archived
/// block. Trie nodes come from trie history and leaves from flat key-value history.
///
/// The account trie looks values up by path through the flat key-values. A storage trie
/// walks its nodes from the storage root instead: an account whose storage was wiped and
/// rewritten must answer exactly what its trie (and so its proofs) proves, whatever flat
/// leaves an earlier incarnation left behind.
///
/// Its reads go through iterators it keeps, one per column family it reads, rather than one
/// per node.
pub struct ArchiveTrieDB {
    reader: HistoryReader,
    /// Hashed address of the account whose storage trie this is; `None` for the account
    /// trie.
    account_prefix: Option<H256>,
    cursors: HistoryCursors,
}

impl ArchiveTrieDB {
    pub(crate) fn new(reader: HistoryReader, account_prefix: Option<H256>) -> Self {
        Self {
            reader,
            account_prefix,
            cursors: HistoryCursors::default(),
        }
    }

    /// The column family and on-disk key that trie key `key` reads.
    fn on_disk(&self, key: Nibbles) -> (HistoryCf, Vec<u8>) {
        let key = apply_prefix(self.account_prefix, key).into_vec();
        let cf = match classify_trie_key(key.len()) {
            (true, true) => HistoryCf::AccountFlat,
            (true, false) => HistoryCf::StorageFlat,
            (false, true) => HistoryCf::AccountTrie,
            (false, false) => HistoryCf::StorageTrie,
        };
        (cf, key)
    }
}

/// The values `keys` (on-disk keys of `cf`) held as of `reader`'s block, in order (see
/// [`HistoryReader::lookup_many`]): in tasks of [`NODES_PER_READ_TASK`] keys run at once on the
/// sparse rebuilds' reading pool when [`io_fan_out_pool`] allows, else in one batch on this
/// thread.
fn read_trie_keys(
    reader: &HistoryReader,
    cf: HistoryCf,
    keys: &[Vec<u8>],
) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
    let read = |chunk: &[Vec<u8>]| reader.lookup_many(cf, chunk, |key: &Vec<u8>| key.clone());
    let Some(pool) = io_fan_out_pool(keys.len(), NODES_PER_READ_TASK.saturating_mul(2)) else {
        return read(keys);
    };
    let chunks = pool.install(|| {
        keys.par_chunks(NODES_PER_READ_TASK)
            .map(read)
            .collect::<Result<Vec<_>, StoreError>>()
    })?;
    Ok(chunks.into_iter().flatten().collect())
}

impl TrieDB for ArchiveTrieDB {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        let (cf, key) = self.on_disk(key);
        self.reader
            .lookup_cached(cf, &key, &self.cursors)
            .map_err(|error| TrieError::DbError(error.into()))
    }

    /// [`Self::get`] of every key of `keys`, in order: per column family, the archive read
    /// through one iterator per task and the snapshot in one batch per task, for the keys the
    /// archive holds no change of (see [`HistoryReader::lookup_many`]), many keys in tasks run
    /// at once. A trie reads ahead this way, a level of nodes per batch (see
    /// [`ethrex_trie::Trie::prefetch_sorted`]).
    fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
        let mut values: Vec<Result<Option<Vec<u8>>, TrieError>> = Vec::with_capacity(keys.len());
        values.resize_with(keys.len(), || Ok(None));
        // Per column family, the positions of its keys in `keys` and their on-disk keys.
        let mut groups: Vec<(HistoryCf, Vec<usize>, Vec<Vec<u8>>)> = Vec::new();
        for (position, key) in keys.iter().enumerate() {
            let (cf, on_disk_key) = self.on_disk(key.clone());
            match groups.iter_mut().find(|(group_cf, _, _)| *group_cf == cf) {
                Some((_, positions, on_disk_keys)) => {
                    positions.push(position);
                    on_disk_keys.push(on_disk_key);
                }
                None => groups.push((cf, vec![position], vec![on_disk_key])),
            }
        }
        for (cf, positions, on_disk_keys) in groups {
            match read_trie_keys(&self.reader, cf, &on_disk_keys) {
                Ok(read) => {
                    for (position, value) in positions.into_iter().zip(read) {
                        if let Some(slot) = values.get_mut(position) {
                            *slot = Ok(value);
                        }
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    for position in positions {
                        if let Some(slot) = values.get_mut(position) {
                            *slot = Err(TrieError::DbError(
                                StoreError::Custom(message.clone()).into(),
                            ));
                        }
                    }
                }
            }
        }
        values
    }

    fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        Err(TrieError::DbError(
            StoreError::Custom("archived tries are read-only".to_string()).into(),
        ))
    }

    /// The account trie's leaves all have flat values: archive mode commits no state before
    /// flat key-value generation completes. Storage tries walk their nodes (see the type).
    fn flatkeyvalue_computed(&self, _key: Nibbles) -> bool {
        self.account_prefix.is_none()
    }

    fn supports_flatkeyvalue(&self) -> bool {
        self.account_prefix.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        keys::HistorySchema,
        lookup::tests::{KeyHistory, archive_reader_of},
    };

    /// One key of a trie, in an archive of blocks 1 to 8.
    struct Case {
        /// Its path, relative to its trie: a node's, or a leaf's 64 nibbles and leaf flag.
        path: Vec<u8>,
        changes: KeyHistory,
        /// Its value in the main database.
        live: Option<Vec<u8>>,
        /// Its value as of block 3, read with the disk edge at block 6.
        at_block_3: Option<Vec<u8>>,
    }

    /// Nodes and leaves in turn, so reads alternate between the trie's two column families.
    fn cases() -> Vec<Case> {
        let leaf = |byte| Nibbles::from_bytes(H256::repeat_byte(byte).as_bytes()).into_vec();
        let case = |path, changes, live, at_block_3| Case {
            path,
            changes,
            live,
            at_block_3,
        };
        vec![
            // Changed after block 3: the value its first change there replaced.
            case(
                vec![1, 2],
                vec![(2, Some(vec![0xa2])), (5, Some(vec![0xa5]))],
                Some(vec![0xaf]),
                Some(vec![0xa5]),
            ),
            // Created after block 3: absent, whatever the main database holds.
            case(leaf(0x11), vec![(4, None)], Some(vec![0xbf]), None),
            // Not changed after block 3: the main database's value.
            case(
                vec![3],
                vec![(2, Some(vec![0xc2]))],
                Some(vec![0xcf]),
                Some(vec![0xcf]),
            ),
            // Changed only above the disk edge: the main database's value.
            case(
                leaf(0x22),
                vec![(8, Some(vec![0xd8]))],
                Some(vec![0xdf]),
                Some(vec![0xdf]),
            ),
            // In neither.
            case(vec![4, 5, 6], Vec::new(), None, None),
            // Changed after block 3.
            case(
                leaf(0x33),
                vec![(6, Some(vec![0xe6]))],
                Some(vec![0xef]),
                Some(vec![0xe6]),
            ),
            // Created after block 3.
            case(vec![7], vec![(5, None)], Some(vec![0x7f]), None),
            // Empty in the main database: absent.
            case(leaf(0x44), Vec::new(), Some(Vec::new()), None),
        ]
    }

    /// The column family and on-disk key of the trie key at `path`, in the account trie
    /// (`prefix` `None`) or the storage trie of the account `prefix` names.
    fn on_disk(prefix: Option<H256>, path: &[u8]) -> (HistoryCf, Vec<u8>) {
        let is_leaf = path.last() == Some(&16);
        let cf = match (is_leaf, prefix.is_none()) {
            (true, true) => HistoryCf::AccountFlat,
            (true, false) => HistoryCf::StorageFlat,
            (false, true) => HistoryCf::AccountTrie,
            (false, false) => HistoryCf::StorageTrie,
        };
        (
            cf,
            apply_prefix(prefix, Nibbles::from_hex(path.to_vec())).into_vec(),
        )
    }

    /// A trie read through kept iterators SHALL give, key by key, exactly what a read of each
    /// key gives: in both layouts, for the account trie and a storage trie (two column
    /// families each), in rounds that read the keys forward, backward and forward again, and
    /// as of every block with the disk edge at or below the highest one. It SHALL keep one
    /// iterator per column family it reads, none when no change can be found in the archive,
    /// and SHALL keep reading the same values once every other handle on the archive, the
    /// store's included, has been dropped.
    #[test]
    fn trie_reads_through_kept_iterators_match_reads_of_each_key() {
        let cases = cases();
        let expected: Vec<Option<Vec<u8>>> =
            cases.iter().map(|case| case.at_block_3.clone()).collect();
        // Three rounds of trie reads, each in the order of `cases`.
        let trie_reads = |db: &ArchiveTrieDB| {
            [false, true, false]
                .into_iter()
                .map(|backward| {
                    let mut values: Vec<Option<Vec<u8>>> = vec![None; cases.len()];
                    let mut order: Vec<usize> = (0..cases.len()).collect();
                    if backward {
                        order.reverse();
                    }
                    for index in order {
                        values[index] = db
                            .get(Nibbles::from_hex(cases[index].path.clone()))
                            .expect("trie read");
                    }
                    values
                })
                .collect::<Vec<_>>()
        };
        for schema in [HistorySchema::V1, HistorySchema::V2] {
            for prefix in [None, Some(H256::repeat_byte(0x5a))] {
                let context = format!("{schema:?} {prefix:?}");
                let keys: Vec<(HistoryCf, Vec<u8>)> = cases
                    .iter()
                    .map(|case| on_disk(prefix, &case.path))
                    .collect();
                let history: Vec<(HistoryCf, Vec<u8>, KeyHistory)> = cases
                    .iter()
                    .zip(&keys)
                    .map(|(case, (cf, key))| (*cf, key.clone(), case.changes.clone()))
                    .collect();
                let live: Vec<(HistoryCf, Vec<u8>, Vec<u8>)> = cases
                    .iter()
                    .zip(&keys)
                    .filter_map(|(case, (cf, key))| Some((*cf, key.clone(), case.live.clone()?)))
                    .collect();
                let dir = tempfile::tempdir().expect("temp dir");
                let (store, reader) = archive_reader_of(&dir, schema, 8, &history, &live);
                let at = |target_block, disk_edge_block| HistoryReader {
                    target_block,
                    disk_edge_block,
                    ..reader.clone()
                };
                let read_each = |reader: &HistoryReader| {
                    keys.iter()
                        .map(|(cf, key)| reader.lookup(*cf, key).expect("read"))
                        .collect::<Vec<_>>()
                };

                let at_block_3 = at(3, 6);
                assert_eq!(read_each(&at_block_3), expected, "{context}");
                let db = ArchiveTrieDB::new(at_block_3.clone(), prefix);
                assert_eq!(trie_reads(&db), vec![expected.clone(); 3], "{context}");
                assert_eq!(db.cursors.kept(), 2, "{context}");
                for disk_edge_block in [6, 8] {
                    for target_block in 0..=8 {
                        let reader = at(target_block, disk_edge_block);
                        let each = read_each(&reader);
                        let trie = ArchiveTrieDB::new(reader, prefix);
                        let context =
                            format!("{context} block {target_block} disk edge {disk_edge_block}");
                        assert_eq!(trie_reads(&trie), vec![each; 3], "{context}");
                        let kept = if target_block < disk_edge_block { 2 } else { 0 };
                        assert_eq!(trie.cursors.kept(), kept, "{context}");
                    }
                }

                drop(at_block_3);
                drop(reader);
                drop(store);
                assert_eq!(
                    trie_reads(&db),
                    vec![expected.clone(); 3],
                    "{context}: the trie alone"
                );
                drop(db);
            }
        }
    }
}
