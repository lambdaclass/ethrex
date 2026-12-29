//! Checkpoints of the whole state at one block: the starting point of an era of the chain
//! run on its own, from that block on, without running the blocks before it.
//!
//! [`export_checkpoint`] writes one from a store holding the block's state, live or archived:
//! in one pass over the flat key-values when they hold it, the main database's at the block on
//! disk and an archive's flat history below it, or else by walking the block's tries.
//! [`bootstrap_era_from_checkpoint`] installs one on an empty store only once every trie,
//! rebuilt from its values, hashes to what the block's header says (see
//! [`Store::install_verified_checkpoint`]): the header is all a bootstrapped era trusts.
//!
//! A checkpoint is a directory holding:
//! - its accounts: hashed address (32 bytes) → account state RLP;
//! - its storage slots: hashed address and hashed slot (64 bytes) → value RLP, no zero slot;
//! - its codes: code hash (32 bytes) → bytecode;
//! - `checkpoint.rlp`: its [`CheckpointManifest`].
//!
//! Each of the first three is one file, `accounts.sst`, `storages.sst` and `codes.sst`, as a
//! checkpoint written whole has them, or 16, one per first nibble of the keys it holds, from
//! `accounts_0.sst` to `accounts_f.sst` and so on, as an export from the flat key-values writes
//! them side by side. The state files are Zstd SST files in key order, absent when they would
//! be empty. They are read back by ingesting them, in either layout, into a scratch database
//! inside the checkpoint's directory, which leaves the files themselves as they were.
//!
//! An era runs the blocks after its start, from genesis or from a checkpoint of its start
//! block with the ancestors its first blocks read ([`bootstrap_era`]), either given
//! ([`run_era_blocks`]) or read from a [`BlockSource`] ([`import_era_from_source`]): era1
//! files ([`import_era_from_era1_dir`]), files of exported blocks, another node's database, or
//! two of them across the Merge. It ends with every block's state on disk and in the attached
//! archive, and an [`EraDoneManifest`] in its data directory naming the state it started from
//! and the one it ended at. An era read from a source records where it started as soon as it
//! does (`era_start.rlp`), so one that stops midway runs again from where it stopped.

use std::{
    cmp::Ordering,
    collections::BTreeSet,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    },
};

use ethrex_blockchain::Blockchain;
use ethrex_common::{
    Bytes, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountState, Block, BlockBody, BlockHeader, BlockNumber},
};
use ethrex_rlp::{
    decode::RLPDecode,
    encode::RLPEncode,
    error::RLPDecodeError,
    structs::{Decoder, Encoder},
};
use ethrex_storage::{
    ArchiveBackend, StateTries, Store, UNCOMPUTED_STORAGE_ROOT,
    api::{
        PrefixResult, StorageReadView,
        tables::{ACCOUNT_FLATKEYVALUE, STORAGE_FLATKEYVALUE},
    },
    error::StoreError,
};
use ethrex_trie::{EMPTY_TRIE_HASH, Node, Trie};
use rocksdb::{
    ColumnFamilyDescriptor, DB, DBCompressionType, DBRawIterator, IngestExternalFileOptions,
    IteratorMode, Options, ReadOptions, SstFileWriter,
};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::{
    ArchiveMode, RocksDbArchiveStore,
    block_source::{Ancestors, BlockSource, Era1BlockSource},
    era1::{Era1Error, Era1ImportOptions, Era1ImportSummary, Import, import_batch_size},
    index::HistoryCf,
    keys::{HistorySchema, decode_history_value_for},
    lookup::{HistoryReader, live_state_root},
    store::history_cf_name,
};

const ACCOUNTS_FILE: &str = "accounts.sst";
const STORAGES_FILE: &str = "storages.sst";
const CODES_FILE: &str = "codes.sst";
const MANIFEST_FILE: &str = "checkpoint.rlp";
/// The scratch database a [`CheckpointReader`] reads the files through.
const SCRATCH_DIR: &str = ".read";

const ACCOUNTS_CF: &str = "accounts";
const STORAGES_CF: &str = "storages";
const CODES_CF: &str = "codes";

/// Options of the state files: Zstd at the fast level -2, apart from the bottommost Zstd level
/// of the databases (see `ethrex_storage::rocksdb_bottommost_zstd_level`).
static SST_OPTIONS: LazyLock<Options> = LazyLock::new(|| {
    let mut options = Options::default();
    options.set_compression_type(DBCompressionType::Zstd);
    options.set_compression_options(-14, -2, 0, 0);
    options
});

/// What a checkpoint holds: the block it is the state of, and how many accounts, non-zero
/// storage slots and codes its files hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointManifest {
    pub block_number: u64,
    pub block_hash: H256,
    pub state_root: H256,
    pub header: BlockHeader,
    pub account_count: u64,
    pub storage_count: u64,
    pub code_count: u64,
}

impl CheckpointManifest {
    fn to_rlp(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        Encoder::new(&mut buf)
            .encode_field(&self.block_number)
            .encode_field(&self.block_hash)
            .encode_field(&self.state_root)
            .encode_field(&self.header)
            .encode_field(&self.account_count)
            .encode_field(&self.storage_count)
            .encode_field(&self.code_count)
            .finish();
        buf
    }

    fn from_rlp(bytes: &[u8]) -> Result<Self, RLPDecodeError> {
        let decoder = Decoder::new(bytes)?;
        let (block_number, decoder) = decoder.decode_field("block_number")?;
        let (block_hash, decoder) = decoder.decode_field("block_hash")?;
        let (state_root, decoder) = decoder.decode_field("state_root")?;
        let (header, decoder) = decoder.decode_field("header")?;
        let (account_count, decoder) = decoder.decode_field("account_count")?;
        let (storage_count, decoder) = decoder.decode_field("storage_count")?;
        let (code_count, decoder) = decoder.decode_field("code_count")?;
        decoder.finish()?;
        Ok(Self {
            block_number,
            block_hash,
            state_root,
            header,
            account_count,
            storage_count,
            code_count,
        })
    }

    /// Reads the manifest of the checkpoint in `dir`.
    pub fn read(dir: &Path) -> Result<Self, StoreError> {
        let path = dir.join(MANIFEST_FILE);
        let bytes = std::fs::read(&path).map_err(|error| io_error(&path, error))?;
        Ok(Self::from_rlp(&bytes)?)
    }
}

/// Writes the state of canonical block `block_number`, as `store` holds it, as a checkpoint in
/// `out_dir`, replacing one already there: from the flat key-values on disk when they hold
/// that block's state (see [`export_checkpoint_from_flat`]), otherwise through the store's
/// tries at that block (see [`export_checkpoint_from_tries`]).
pub fn export_checkpoint(
    store: &Store,
    block_number: u64,
    out_dir: &Path,
) -> Result<CheckpointManifest, StoreError> {
    export_checkpoint_with_archive(store, None, block_number, out_dir)
}

/// [`export_checkpoint`] with `archive`, the archive attached to `store`, whose flat history
/// gives the flat key-values of the blocks below the disk edge too.
pub fn export_checkpoint_with_archive(
    store: &Store,
    archive: Option<&RocksDbArchiveStore>,
    block_number: u64,
    out_dir: &Path,
) -> Result<CheckpointManifest, StoreError> {
    if let Some(manifest) = export_checkpoint_from_flat(store, archive, block_number, out_dir)? {
        return Ok(manifest);
    }
    export_checkpoint_from_tries(store, block_number, out_dir)
}

/// Writes the state of canonical block `block_number` as a checkpoint in `out_dir`, replacing
/// one already there, by walking the store's tries at that block: live state, or archived
/// state when an archive that keeps trie nodes is attached.
pub fn export_checkpoint_from_tries(
    store: &Store,
    block_number: u64,
    out_dir: &Path,
) -> Result<CheckpointManifest, StoreError> {
    let header = canonical_header(store, block_number)?;
    let tries = pin_tries(store, &header)?;
    let state_trie = tries
        .state_trie()?
        .ok_or_else(|| no_trie_nodes(block_number))?;

    let mut writer = CheckpointWriter::create(out_dir)?;
    let mut code_hashes = BTreeSet::new();
    for (path, node) in state_trie {
        let Node::Leaf(leaf) = node else {
            continue;
        };
        let hashed_address = H256::from_slice(&path.to_bytes());
        let state = AccountState::decode(&leaf.value)?;
        writer.put_account(hashed_address, &leaf.value)?;
        if state.code_hash != *EMPTY_KECCAK_HASH {
            code_hashes.insert(state.code_hash);
        }
        if state.storage_root != EMPTY_TRIE_HASH {
            put_slots_from_trie(
                &mut writer.state,
                &tries,
                hashed_address,
                state.storage_root,
                block_number,
            )?;
        }
    }
    put_codes(store, &mut writer.codes, &code_hashes, block_number)?;
    writer.finish(header)
}

/// Writes the checkpoint [`export_checkpoint`] writes in one pass, in key order, over the flat
/// key-values of accounts and storage, with no trie read but for the accounts whose storage
/// root a window of blocks merkleized once left uncomputed at the block: those come from the
/// block's tries, their slots included. The flat key-values are the main database's, the
/// state of the block on disk (the disk edge), and below it `archive`'s flat history, which
/// gives each key the value it held before the first block after `block_number` that changed
/// it, if one up to the edge did.
///
/// The pass runs in 16 shards side by side, one per first nibble of the hashed address, each
/// reading its own range of every table and history and writing its own files (see the
/// module documentation); the codes the accounts use are then read and written in 16 shards
/// by the first nibble of their hash.
///
/// `None`, with nothing written, when the flat key-values cannot give the block's state: they
/// are still being generated, the block is above the disk edge, or below it with no archive,
/// or one that does not hold it.
pub fn export_checkpoint_from_flat(
    store: &Store,
    archive: Option<&RocksDbArchiveStore>,
    block_number: u64,
    out_dir: &Path,
) -> Result<Option<CheckpointManifest>, StoreError> {
    let header = canonical_header(store, block_number)?;
    // Every read below goes through this one snapshot, the archive's included (see
    // `RocksDbArchiveStore::open_reader`): later commits change nothing it sees.
    let disk = store.disk_snapshot()?;
    if !disk.flat_state_complete {
        return flat_declined(
            block_number,
            "the flat key-values are still being generated",
        );
    }
    let Some(disk_edge) = disk.edge_block else {
        return flat_declined(block_number, "the database records no disk edge");
    };
    let reader = match block_number.cmp(&disk_edge) {
        Ordering::Greater => {
            return flat_declined(block_number, "the block's state is not on disk yet");
        }
        Ordering::Equal => {
            if disk.edge_hash.is_some_and(|hash| hash != header.hash())
                || live_state_root(disk.view.as_ref())? != header.state_root
            {
                return flat_declined(block_number, "the disk holds another block's state");
            }
            None
        }
        Ordering::Less => {
            let Some(archive) = archive else {
                return flat_declined(block_number, "the block is below the disk edge");
            };
            let Some(reader) = archive.open_reader(
                block_number,
                header.state_root,
                disk_edge,
                disk.edge_hash,
                disk.view.clone(),
            )?
            else {
                return flat_declined(block_number, "the archive does not hold the block");
            };
            Some(reader)
        }
    };
    info!(
        block_number,
        disk_edge, "exporting the checkpoint from the flat key-values"
    );

    let live = disk.view.as_ref();
    clear_checkpoint_dir(out_dir)?;
    let shards = run_export_shards("ckpt-export", |nibble, stop| {
        export_flat_shard(
            store,
            &header,
            live,
            reader.as_ref(),
            disk_edge,
            out_dir,
            nibble,
            stop,
        )
    })?;
    let mut account_count = 0u64;
    let mut storage_count = 0u64;
    // The codes by the first nibble of their hash, each used by any shard's accounts.
    let mut code_hashes: [BTreeSet<H256>; 16] = Default::default();
    for shard in shards {
        account_count += shard.accounts;
        storage_count += shard.storages;
        for code_hash in shard.code_hashes {
            if let Some(hashes) = code_hashes.get_mut(usize::from(code_hash.0[0] >> 4)) {
                hashes.insert(code_hash);
            }
        }
    }
    let code_counts = run_export_shards("ckpt-codes", |nibble, _| {
        let Some(hashes) = code_hashes.get(usize::from(nibble)) else {
            return Ok(0);
        };
        let mut codes = SstOutput::new(out_dir.join(shard_file_name(CODES_CF, nibble)));
        put_codes(store, &mut codes, hashes, block_number)?;
        codes.finish()
    })?;
    // Written once every shard ended without an error, so a failed one leaves no manifest.
    write_manifest(
        out_dir,
        header,
        account_count,
        storage_count,
        code_counts.iter().sum(),
    )
    .map(Some)
}

/// What one shard of an export from the flat key-values wrote (see [`export_flat_shard`]).
struct FlatShardExport {
    accounts: u64,
    storages: u64,
    /// The hashes of the codes its accounts use.
    code_hashes: BTreeSet<H256>,
}

fn encode_account_leaf_key_boxed(hash: H256) -> Box<[u8]> {
    let mut out = [0u8; ACCOUNT_LEAF_KEY_LEN];
    for (i, byte) in hash.0.iter().enumerate() {
        out[2 * i] = byte >> 4;
        out[2 * i + 1] = byte & 0x0f;
    }
    out[64] = LEAF_FLAG;
    Box::new(out)
}

fn encode_storage_leaf_key_boxed(account: H256, slot: H256) -> Box<[u8]> {
    let mut out = [0u8; STORAGE_LEAF_KEY_LEN];
    for (i, byte) in account.0.iter().enumerate() {
        out[2 * i] = byte >> 4;
        out[2 * i + 1] = byte & 0x0f;
    }
    out[64] = LEAF_FLAG;
    out[65] = PREFIX_SEPARATOR;
    for (i, byte) in slot.0.iter().enumerate() {
        out[66 + 2 * i] = byte >> 4;
        out[66 + 2 * i + 1] = byte & 0x0f;
    }
    out[130] = LEAF_FLAG;
    Box::new(out)
}

/// Streams a single first-nibble shard of native inline-Merkle (`EthrexDB` v6) flat accounts and
/// storage slots through bounded channels (`sync_channel`) across all 256 depth-3 sub-prefixes
/// (`[nibble, n1, n2]`) in strict lexicographic order so peak memory stays bounded per bucket
/// even on full Mainnet state.
fn with_native_flat_shard_iters<T>(
    live: &dyn StorageReadView,
    nibble: u8,
    stop: &AtomicBool,
    f: impl FnOnce(
        Box<dyn Iterator<Item = PrefixResult>>,
        Box<dyn Iterator<Item = PrefixResult>>,
    ) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    const CHANNEL_CAP: usize = 4096;
    let (acct_tx, acct_rx) = std::sync::mpsc::sync_channel::<PrefixResult>(CHANNEL_CAP);
    let (slot_tx, slot_rx) = std::sync::mpsc::sync_channel::<PrefixResult>(CHANNEL_CAP);
    std::thread::scope(|scope| {
        let acct_handle = scope.spawn(move || {
            let mut stopped = false;
            'outer: for n1 in 0..16u8 {
                for n2 in 0..16u8 {
                    let prefix = [nibble, n1, n2];
                    let res = live.visit_flat_accounts_prefix(&prefix, &mut |addr, state| {
                        if stop.load(AtomicOrdering::Relaxed) {
                            stopped = true;
                            return Err(StoreError::Custom(EXPORT_SHARD_STOPPED.to_string()));
                        }
                        let key = encode_account_leaf_key_boxed(addr);
                        let val = state.encode_to_vec().into_boxed_slice();
                        if acct_tx.send(Ok((key, val))).is_err() {
                            stopped = true;
                            return Err(StoreError::Custom(EXPORT_SHARD_STOPPED.to_string()));
                        }
                        Ok(())
                    });
                    match res {
                        Ok(true) => {}
                        Ok(false) => {
                            let _ = acct_tx.send(Err(StoreError::Custom(
                                "backend refused native flat account prefix scan".to_string(),
                            )));
                            break 'outer;
                        }
                        Err(err) if !stopped => {
                            let _ = acct_tx.send(Err(err));
                            break 'outer;
                        }
                        Err(_) => break 'outer,
                    }
                }
            }
        });
        let slot_handle = scope.spawn(move || {
            let mut stopped = false;
            'outer: for n1 in 0..16u8 {
                for n2 in 0..16u8 {
                    let prefix = [nibble, n1, n2];
                    let res = live.visit_flat_accounts_prefix(&prefix, &mut |addr, state| {
                        if stop.load(AtomicOrdering::Relaxed) {
                            stopped = true;
                            return Err(StoreError::Custom(EXPORT_SHARD_STOPPED.to_string()));
                        }
                        if state.storage_root == EMPTY_TRIE_HASH {
                            return Ok(());
                        }
                        for slot_nibble in 0..16u8 {
                            let handled = live.visit_flat_storage_prefix(
                                addr,
                                &[slot_nibble],
                                &mut |slot, val| {
                                    if stop.load(AtomicOrdering::Relaxed) {
                                        stopped = true;
                                        return Err(StoreError::Custom(
                                            EXPORT_SHARD_STOPPED.to_string(),
                                        ));
                                    }
                                    let key = encode_storage_leaf_key_boxed(addr, slot);
                                    let val_bytes = val.encode_to_vec().into_boxed_slice();
                                    if slot_tx.send(Ok((key, val_bytes))).is_err() {
                                        stopped = true;
                                        return Err(StoreError::Custom(
                                            EXPORT_SHARD_STOPPED.to_string(),
                                        ));
                                    }
                                    Ok(())
                                },
                            )?;
                            if !handled {
                                return Err(StoreError::Custom(
                                    "backend refused native flat storage prefix scan".to_string(),
                                ));
                            }
                        }
                        Ok(())
                    });
                    match res {
                        Ok(true) => {}
                        Ok(false) => {
                            let _ = slot_tx.send(Err(StoreError::Custom(
                                "backend refused native flat account prefix scan for storage"
                                    .to_string(),
                            )));
                            break 'outer;
                        }
                        Err(err) if !stopped => {
                            let _ = slot_tx.send(Err(err));
                            break 'outer;
                        }
                        Err(_) => break 'outer,
                    }
                }
            }
        });
        let outcome = f(Box::new(acct_rx.into_iter()), Box::new(slot_rx.into_iter()));
        let acct_join = acct_handle.join();
        let slot_join = slot_handle.join();
        let val = outcome?;
        if acct_join.is_err() {
            return Err(StoreError::Custom(format!(
                "native checkpoint export account producer panicked on shard {nibble:x}"
            )));
        }
        if slot_join.is_err() {
            return Err(StoreError::Custom(format!(
                "native checkpoint export storage producer panicked on shard {nibble:x}"
            )));
        }
        Ok(val)
    })
}

/// Writes one shard of [`export_checkpoint_from_flat`]: the accounts whose hashed address
/// starts with `nibble` and their slots, as of `header`'s block, into the shard's files in
/// `out_dir`, read from `live`, the main database at the disk edge, and below it from
/// `history`'s flat history. Stops once `stop` is set.
#[allow(clippy::too_many_arguments)]
fn export_flat_shard(
    store: &Store,
    header: &BlockHeader,
    live: &dyn StorageReadView,
    history: Option<&HistoryReader>,
    disk_edge: BlockNumber,
    out_dir: &Path,
    nibble: u8,
    stop: &AtomicBool,
) -> Result<FlatShardExport, StoreError> {
    let mut files = StateFiles::new(
        out_dir.join(shard_file_name(ACCOUNTS_CF, nibble)),
        out_dir.join(shard_file_name(STORAGES_CF, nibble)),
    );
    let run_with_iters = |acct_live: Box<dyn Iterator<Item = PrefixResult> + '_>,
                          slot_live: Box<dyn Iterator<Item = PrefixResult> + '_>,
                          files: &mut StateFiles|
     -> Result<BTreeSet<H256>, StoreError> {
        match history {
            None => write_flat_state(
                store,
                header,
                FlatAtBlock::with_live_iter(
                    acct_live,
                    ACCOUNT_FLATKEYVALUE,
                    ACCOUNT_LEAF_KEY_LEN,
                    None,
                    disk_edge,
                ),
                FlatAtBlock::with_live_iter(
                    slot_live,
                    STORAGE_FLATKEYVALUE,
                    STORAGE_LEAF_KEY_LEN,
                    None,
                    disk_edge,
                ),
                files,
                stop,
            ),
            Some(reader) => {
                let (start, end) = flat_history_shard(reader.schema, nibble);
                let history = |cf| {
                    Ok::<_, StoreError>(FlatHistory {
                        iterators: reader.archive.iterators_after(
                            header.number,
                            disk_edge,
                            history_cf_name(cf),
                            || history_scan_options(&start, end.as_deref()),
                        )?,
                        start: start.as_slice(),
                        cf,
                        schema: reader.schema,
                        target: header.number,
                    })
                };
                write_flat_state(
                    store,
                    header,
                    FlatAtBlock::with_live_iter(
                        acct_live,
                        ACCOUNT_FLATKEYVALUE,
                        ACCOUNT_LEAF_KEY_LEN,
                        Some(history(HistoryCf::AccountFlat)?),
                        disk_edge,
                    ),
                    FlatAtBlock::with_live_iter(
                        slot_live,
                        STORAGE_FLATKEYVALUE,
                        STORAGE_LEAF_KEY_LEN,
                        Some(history(HistoryCf::StorageFlat)?),
                        disk_edge,
                    ),
                    files,
                    stop,
                )
            }
        }
    };
    let code_hashes = if live.supports_typed_flat_reads() {
        with_native_flat_shard_iters(live, nibble, stop, |acct_live, slot_live| {
            run_with_iters(acct_live, slot_live, &mut files)
        })?
    } else {
        let (start, end) = flat_table_shard(nibble);
        let acct_live = live.range_scan_iterator(ACCOUNT_FLATKEYVALUE, &start, end.as_deref())?;
        let slot_live = live.range_scan_iterator(STORAGE_FLATKEYVALUE, &start, end.as_deref())?;
        run_with_iters(acct_live, slot_live, &mut files)?
    };
    let (accounts, storages) = files.finish()?;
    Ok(FlatShardExport {
        accounts,
        storages,
        code_hashes,
    })
}

/// The error a shard of a checkpoint export stops with once another shard failed.
const EXPORT_SHARD_STOPPED: &str = "another shard of the checkpoint export failed";

/// Runs `shard` once for each of the 16 nibbles, each on a thread of its own named after
/// `name`, side by side, and returns the results in nibble order. A shard that fails sets the
/// flag every shard is given, which the others check to stop early (see
/// [`EXPORT_SHARD_STOPPED`]); the error returned is that of a shard that failed rather than
/// that of one it stopped.
fn run_export_shards<T: Send>(
    name: &str,
    shard: impl Fn(u8, &AtomicBool) -> Result<T, StoreError> + Sync,
) -> Result<Vec<T>, StoreError> {
    let stop = AtomicBool::new(false);
    let results: Vec<Result<T, StoreError>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..16u8)
            .map(|nibble| {
                let shard = &shard;
                let stop = &stop;
                std::thread::Builder::new()
                    .name(format!("{name}-{nibble:x}"))
                    .spawn_scoped(scope, move || {
                        let outcome = shard(nibble, stop);
                        if outcome.is_err() {
                            stop.store(true, AtomicOrdering::Relaxed);
                        }
                        outcome
                    })
                    .map_err(|error| {
                        stop.store(true, AtomicOrdering::Relaxed);
                        StoreError::Custom(format!("starting a {name} thread: {error}"))
                    })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle?.join().unwrap_or_else(|_| {
                    stop.store(true, AtomicOrdering::Relaxed);
                    Err(StoreError::Custom(format!("a {name} thread panicked")))
                })
            })
            .collect()
    });
    let mut stopped = None;
    let mut outcomes = Vec::with_capacity(results.len());
    for result in results {
        match result {
            Ok(outcome) => outcomes.push(outcome),
            Err(StoreError::Custom(message)) if message == EXPORT_SHARD_STOPPED => {
                stopped = Some(StoreError::Custom(message));
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(error) = stopped {
        return Err(error);
    }
    Ok(outcomes)
}

/// The range of a flat key-value table, whose keys hold one nibble per byte, that holds the
/// accounts whose hashed address starts with `nibble` and their slots: from its first byte up
/// to, not including, the next nibble's, from the table's start for the first nibble and to
/// its end for the last, so every key of the table is in exactly one range.
fn flat_table_shard(nibble: u8) -> (Vec<u8>, Option<Vec<u8>>) {
    let start = if nibble == 0 {
        Vec::new()
    } else {
        vec![nibble]
    };
    (start, (nibble < 0x0f).then(|| vec![nibble + 1]))
}

/// The range of a flat history column family that holds the history of the keys
/// [`flat_table_shard`] gives for `nibble`: history keys start with the on-disk key in layout
/// 1, and with the packed hashed address in layout 2 (see `crate::keys`).
fn flat_history_shard(schema: HistorySchema, nibble: u8) -> (Vec<u8>, Option<Vec<u8>>) {
    match schema {
        HistorySchema::V1 => flat_table_shard(nibble),
        HistorySchema::V2 => {
            let start = if nibble == 0 {
                Vec::new()
            } else {
                vec![nibble << 4]
            };
            (start, (nibble < 0x0f).then(|| vec![(nibble + 1) << 4]))
        }
    }
}

/// Logs why [`export_checkpoint_from_flat`] cannot export block `block_number`, and says so.
fn flat_declined(
    block_number: u64,
    reason: &str,
) -> Result<Option<CheckpointManifest>, StoreError> {
    info!(
        block_number,
        reason, "the checkpoint cannot be exported from the flat key-values"
    );
    Ok(None)
}

/// Writes the accounts and slots `accounts` and `slots` give for `header`'s block, and returns
/// the hashes of the codes the accounts use.
///
/// Both streams are in key order, and a slot's key starts with its account's hashed address,
/// so the slots of each account are taken as the account goes by. Slots of an account that
/// does not exist at the block, or whose storage is empty there, belong to no storage trie and
/// are left out, as are zero values, which no trie leaf holds. An account whose storage root
/// was left uncomputed is read from the block's tries, opened when the first one comes, and so
/// are its slots: its flat slots may still hold those of storage the window wiped. Stops,
/// failing, once `stop` is set.
fn write_flat_state(
    store: &Store,
    header: &BlockHeader,
    mut accounts: FlatAtBlock<'_, '_>,
    mut slots: FlatAtBlock<'_, '_>,
    writer: &mut StateFiles,
    stop: &AtomicBool,
) -> Result<BTreeSet<H256>, StoreError> {
    let mut code_hashes = BTreeSet::new();
    let mut exact: Option<(StateTries, Trie)> = None;
    let mut next_slot = read_slot(&mut slots)?;
    while let Some((key, mut encoded)) = accounts.next_entry()? {
        if stop.load(AtomicOrdering::Relaxed) {
            return Err(StoreError::Custom(EXPORT_SHARD_STOPPED.to_string()));
        }
        let hashed_address = decode_account_leaf_key(&key)
            .ok_or_else(|| malformed_flat_key(ACCOUNT_FLATKEYVALUE, &key))?;
        let mut state = AccountState::decode(&encoded)?;
        let uncomputed = state.storage_root == UNCOMPUTED_STORAGE_ROOT;
        if uncomputed {
            if exact.is_none() {
                let tries = pin_tries(store, header)?;
                let state_trie = tries
                    .state_trie()?
                    .ok_or_else(|| no_trie_nodes(header.number))?;
                exact = Some((tries, state_trie));
            }
            let (_, state_trie) = exact.as_ref().ok_or_else(|| no_trie_nodes(header.number))?;
            encoded = state_trie.get(hashed_address.as_bytes())?.ok_or_else(|| {
                StoreError::Custom(format!(
                    "account {hashed_address:#x} of block {} is missing from its trie",
                    header.number
                ))
            })?;
            state = AccountState::decode(&encoded)?;
            // Tries that read the leaf from flat history without computing its root give the
            // placeholder back, which no checkpoint may hold.
            if state.storage_root == UNCOMPUTED_STORAGE_ROOT {
                return Err(StoreError::Custom(format!(
                    "the tries of block {} leave the storage root of account \
                     {hashed_address:#x} uncomputed",
                    header.number
                )));
            }
        }
        writer.put_account(hashed_address, &encoded)?;
        if state.code_hash != *EMPTY_KECCAK_HASH {
            code_hashes.insert(state.code_hash);
        }

        // Slots before this account's belong to no account at the block.
        while next_slot
            .as_ref()
            .is_some_and(|(address, _, _)| *address < hashed_address)
        {
            next_slot = read_slot(&mut slots)?;
        }
        let from_flat = state.storage_root != EMPTY_TRIE_HASH && !uncomputed;
        while let Some((_, hashed_slot, value)) =
            next_slot.take_if(|(address, _, _)| *address == hashed_address)
        {
            if from_flat && !U256::decode(&value)?.is_zero() {
                writer.put_slot(hashed_address, hashed_slot, &value)?;
            }
            next_slot = read_slot(&mut slots)?;
        }
        if uncomputed && state.storage_root != EMPTY_TRIE_HASH {
            let (tries, _) = exact.as_ref().ok_or_else(|| no_trie_nodes(header.number))?;
            put_slots_from_trie(
                writer,
                tries,
                hashed_address,
                state.storage_root,
                header.number,
            )?;
        }
    }
    Ok(code_hashes)
}

/// The next slot `slots` gives: hashed address, hashed slot and value.
fn read_slot(slots: &mut FlatAtBlock<'_, '_>) -> Result<Option<(H256, H256, Vec<u8>)>, StoreError> {
    let Some((key, value)) = slots.next_entry()? else {
        return Ok(None);
    };
    let (hashed_address, hashed_slot) = decode_storage_leaf_key(&key)
        .ok_or_else(|| malformed_flat_key(STORAGE_FLATKEYVALUE, &key))?;
    Ok(Some((hashed_address, hashed_slot, value)))
}

/// Length of an account's flat key: its hashed address as 64 nibbles, then the leaf flag.
const ACCOUNT_LEAF_KEY_LEN: usize = 65;
/// Length of a slot's flat key: its account's flat key, the prefix separator, then the hashed
/// slot as 64 nibbles and the leaf flag.
const STORAGE_LEAF_KEY_LEN: usize = 2 * ACCOUNT_LEAF_KEY_LEN + 1;
/// The nibble that ends a leaf's path.
const LEAF_FLAG: u8 = 16;
/// The nibble between an account's prefix and a storage path.
const PREFIX_SEPARATOR: u8 = 17;

/// The hashed address an account's flat key-value key encodes, if `key` is one.
fn decode_account_leaf_key(key: &[u8]) -> Option<H256> {
    let (flag, nibbles) = key.split_last()?;
    if *flag != LEAF_FLAG || nibbles.len() != 64 {
        return None;
    }
    let mut hash = [0u8; 32];
    for (byte, pair) in hash.iter_mut().zip(nibbles.as_chunks::<2>().0) {
        let [high, low] = *pair;
        if high > 0x0f || low > 0x0f {
            return None;
        }
        *byte = (high << 4) | low;
    }
    Some(H256(hash))
}

/// The hashed address and hashed slot a slot's flat key-value key encodes, if `key` is one.
fn decode_storage_leaf_key(key: &[u8]) -> Option<(H256, H256)> {
    if key.len() != STORAGE_LEAF_KEY_LEN {
        return None;
    }
    let (account, rest) = key.split_at(ACCOUNT_LEAF_KEY_LEN);
    let (separator, slot) = rest.split_first()?;
    if *separator != PREFIX_SEPARATOR {
        return None;
    }
    Some((
        decode_account_leaf_key(account)?,
        decode_account_leaf_key(slot)?,
    ))
}

fn malformed_flat_key(table: &str, key: &[u8]) -> StoreError {
    StoreError::Custom(format!(
        "{table} holds a key of {} bytes that is not a leaf's",
        key.len()
    ))
}

/// Readahead of a scan over a whole flat-history column family.
const HISTORY_READAHEAD: usize = 4 * 1024 * 1024;

/// Read options of a scan over a flat-history column family from `start` up to, not
/// including, `end` (to its end without one): in total order, which its prefix extractor would
/// not otherwise promise past one key's entries, with large readahead, and without filling the
/// block cache with blocks read once.
fn history_scan_options(start: &[u8], end: Option<&[u8]>) -> ReadOptions {
    let mut options = ReadOptions::default();
    options.set_total_order_seek(true);
    options.fill_cache(false);
    options.set_readahead_size(HISTORY_READAHEAD);
    if !start.is_empty() {
        options.set_iterate_lower_bound(start.to_vec());
    }
    if let Some(end) = end {
        options.set_iterate_upper_bound(end.to_vec());
    }
    options
}

/// Entries of one key a history scan steps over, after the one that decides what the key
/// held at the target block, before it seeks past the rest (see
/// [`FlatAtBlock::read_history_group`]): a seek costs more than a few steps.
const HISTORY_TAIL_STEPS: usize = 4;

/// Writes into `out` the shortest key above every key that starts with `prefix`, and says
/// whether there is one: none is when `prefix` is empty or every byte of it is `0xFF`.
fn next_prefix_into(prefix: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    out.extend_from_slice(prefix);
    while let Some(last) = out.pop() {
        if last < u8::MAX {
            out.push(last + 1);
            return true;
        }
    }
    false
}

/// One key's entries in a flat-history column family.
struct HistoryGroup {
    /// The part of its entries' keys naming the on-disk key (see
    /// [`HistorySchema::split_key`]).
    identity: Vec<u8>,
    /// The on-disk key.
    key: Vec<u8>,
    /// Whether an entry after the target block was seen: only the first one counts.
    decided: bool,
    /// What that entry, when it is up to the disk edge, says the key held at the target block:
    /// `Some(None)` when it did not exist then.
    at_target: Option<Option<Vec<u8>>>,
}

impl HistoryGroup {
    /// Takes the entry of this key in `cf`'s history that block `block` wrote, holding `value`.
    fn observe(
        &mut self,
        cf: HistoryCf,
        block: BlockNumber,
        value: &[u8],
        target: BlockNumber,
        disk_edge: BlockNumber,
    ) -> Result<(), StoreError> {
        if !self.decided && block > target {
            self.decided = true;
            if block <= disk_edge {
                self.at_target = Some(decode_history_value_for(cf, value)?);
            }
        }
        Ok(())
    }
}

/// A flat history column family read for a target block: its iterators, one for each database of
/// the archive that may hold a change after the block, the oldest first, all bounded to the range
/// read; the key that range starts at, which column family it is and how its keys are laid out.
struct FlatHistory<'range, 'db> {
    iterators: Vec<DBRawIterator<'db>>,
    start: &'range [u8],
    cf: HistoryCf,
    schema: HistorySchema,
    target: BlockNumber,
}

/// A flat key and its value, as the main database's iterators give them.
type LiveEntry = (Box<[u8]>, Box<[u8]>);
/// A flat key and the value it held at the target block.
type FlatEntry = (Vec<u8>, Vec<u8>);

/// The entries of one flat key-value table as of a target block, in key order: the main
/// database's, the state at the disk edge, each replaced, when a history is given, by what
/// the history says the key held at the target block (see [`HistoryGroup::at_target`]), as
/// [`crate::lookup::HistoryReader`] reads one key. Every key of the table and every on-disk
/// key of its history is `key_len` bytes long, and both layouts of history keys order their
/// on-disk keys as the table does (see `crate::keys`), so both sources come in one order.
struct FlatAtBlock<'live, 'db> {
    table: &'static str,
    key_len: usize,
    live: std::iter::Fuse<Box<dyn Iterator<Item = PrefixResult> + 'live>>,
    /// The databases of the history, the oldest first; none when no history is given.
    history: Vec<HistorySource<'db>>,
    target: BlockNumber,
    disk_edge: BlockNumber,
    next_live: Option<LiveEntry>,
    next_history: Option<HistoryGroup>,
    /// The last key taken from either source, to check each comes after it.
    last: Option<Vec<u8>>,
}

/// One database of a flat history, scanned in key order.
struct HistorySource<'db> {
    iterator: DBRawIterator<'db>,
    cf: HistoryCf,
    schema: HistorySchema,
    /// The entries of its next key, once read.
    next: Option<HistoryGroup>,
    /// The identity buffer of the last history group taken, reused by the next one.
    spare_identity: Vec<u8>,
    /// Where a history scan seeks to skip the rest of one key's entries.
    seek_key: Vec<u8>,
}

impl<'live, 'db> FlatAtBlock<'live, 'db> {
    fn with_live_iter(
        live: Box<dyn Iterator<Item = PrefixResult> + 'live>,
        table: &'static str,
        key_len: usize,
        history: Option<FlatHistory<'_, 'db>>,
        disk_edge: BlockNumber,
    ) -> Self {
        let (history, target) = match history {
            Some(FlatHistory {
                iterators,
                start,
                cf,
                schema,
                target,
            }) => {
                let source = |mut iterator: DBRawIterator<'db>| {
                    if start.is_empty() {
                        iterator.seek_to_first();
                    } else {
                        iterator.seek(start);
                    }
                    HistorySource {
                        iterator,
                        cf,
                        schema,
                        next: None,
                        spare_identity: Vec::new(),
                        seek_key: Vec::new(),
                    }
                };
                (iterators.into_iter().map(source).collect(), target)
            }
            None => (Vec::new(), disk_edge),
        };
        Self {
            table,
            key_len,
            live: live.fuse(),
            history,
            target,
            disk_edge,
            next_live: None,
            next_history: None,
            last: None,
        }
    }

    /// The entries of `table` in `live` of the accounts whose hashed address starts with
    /// `nibble` (see [`flat_table_shard`]), with `history`, scanned from the start of its range,
    /// read for its target block, if given.
    #[allow(dead_code)]
    fn new(
        live: &'live dyn StorageReadView,
        table: &'static str,
        key_len: usize,
        history: Option<FlatHistory<'_, 'db>>,
        disk_edge: BlockNumber,
        nibble: u8,
    ) -> Result<Self, StoreError> {
        let (start, end) = flat_table_shard(nibble);
        Ok(Self::with_live_iter(
            live.range_scan_iterator(table, &start, end.as_deref())?,
            table,
            key_len,
            history,
            disk_edge,
        ))
    }

    /// The next key holding a value at the target block, and that value.
    fn next_entry(&mut self) -> Result<Option<FlatEntry>, StoreError> {
        loop {
            if self.next_live.is_none() {
                self.next_live = self.live.next().transpose()?;
            }
            if self.next_history.is_none() {
                self.next_history = self.read_history_group()?;
            }
            let order = match (&self.next_live, &self.next_history) {
                (None, None) => return Ok(None),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some((live_key, _)), Some(group)) => live_key[..].cmp(&group.key[..]),
            };
            let (live, mut group) = match order {
                Ordering::Less => (self.next_live.take(), None),
                Ordering::Greater => (None, self.next_history.take()),
                Ordering::Equal => (self.next_live.take(), self.next_history.take()),
            };
            let key = match (&live, group.as_mut()) {
                (Some((key, _)), _) => key.to_vec(),
                (None, Some(group)) => std::mem::take(&mut group.key),
                (None, None) => return Ok(None),
            };
            if key.len() != self.key_len || self.last.as_ref().is_some_and(|last| key <= *last) {
                return Err(StoreError::Custom(format!(
                    "{} holds a key of {} bytes out of place",
                    self.table,
                    key.len()
                )));
            }
            match self.last.as_mut() {
                Some(last) => {
                    last.clear();
                    last.extend_from_slice(&key);
                }
                None => self.last = Some(key.clone()),
            }
            let at_target = match group {
                Some(group) => {
                    // Its identity's buffer holds the next group's.
                    if let Some(source) = self.history.first_mut() {
                        source.spare_identity = group.identity;
                    }
                    group.at_target
                }
                None => None,
            };
            // A change after the target block says what the key held then; without one, the
            // key has held its value since, which the main database holds.
            let value = match at_target {
                Some(recorded) => recorded,
                None => live.map(|(_, value)| value.into_vec()),
            };
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                return Ok(Some((key, value)));
            }
        }
    }

    /// The next key of the history, over all its databases, and what it held at the target block:
    /// the first change after the block says, which is in the oldest database that has one.
    fn read_history_group(&mut self) -> Result<Option<HistoryGroup>, StoreError> {
        // The usual archive, not made of segments.
        if let [source] = self.history.as_mut_slice() {
            return source.read_group(self.table, self.key_len, self.target, self.disk_edge);
        }
        let mut key: Option<Vec<u8>> = None;
        for source in &mut self.history {
            if source.next.is_none() {
                source.next =
                    source.read_group(self.table, self.key_len, self.target, self.disk_edge)?;
            }
            if let Some(next) = &source.next
                && key.as_ref().is_none_or(|key| next.key < *key)
            {
                key = Some(next.key.clone());
            }
        }
        let Some(key) = key else {
            return Ok(None);
        };
        let mut merged: Option<HistoryGroup> = None;
        for source in &mut self.history {
            let Some(group) = source.next.take_if(|next| next.key == key) else {
                continue;
            };
            if merged.as_ref().is_none_or(|merged| !merged.decided) {
                merged = Some(group);
            }
        }
        Ok(merged)
    }
}

impl HistorySource<'_> {
    /// The entries of the next key. Once one entry decides what the key held at the target
    /// block, the rest cannot change it: past [`HISTORY_TAIL_STEPS`] of them, the scan seeks over
    /// all the others, which a key written in every block has many of.
    fn read_group(
        &mut self,
        table: &str,
        key_len: usize,
        target: BlockNumber,
        disk_edge: BlockNumber,
    ) -> Result<Option<HistoryGroup>, StoreError> {
        let (cf, schema) = (self.cf, self.schema);
        let history = &mut self.iterator;
        let mut group: Option<HistoryGroup> = None;
        // Entries of the group stepped over since the one that decided it.
        let mut tail = 0usize;
        loop {
            if !history.valid() {
                history.status().map_err(rocksdb_error)?;
                break;
            }
            let (Some(key), Some(value)) = (history.key(), history.value()) else {
                return Err(StoreError::Custom(format!(
                    "the archive history of {table} has an entry it cannot read"
                )));
            };
            let malformed = || {
                StoreError::Custom(format!(
                    "the archive history of {table} holds a malformed key"
                ))
            };
            let Some((identity, block)) = schema.split_key(cf, key) else {
                return Err(malformed());
            };
            match group.as_mut() {
                Some(current) if current.identity.as_slice() != identity => break,
                Some(current) if current.decided => {
                    tail += 1;
                    if tail > HISTORY_TAIL_STEPS
                        && next_prefix_into(&current.identity, &mut self.seek_key)
                    {
                        // Every entry of this key sorts below the seek key, and every entry
                        // of a later one at or above it (see `crate::keys`).
                        history.seek(&self.seek_key);
                        continue;
                    }
                }
                Some(current) => current.observe(cf, block, value, target, disk_edge)?,
                None => {
                    // The on-disk key is rebuilt once per key, not per entry.
                    let Some((on_disk_key, _)) = schema.decode_key(cf, key) else {
                        return Err(malformed());
                    };
                    if on_disk_key.len() != key_len {
                        return Err(malformed_flat_key(table, &on_disk_key));
                    }
                    let mut identity_buffer = std::mem::take(&mut self.spare_identity);
                    identity_buffer.clear();
                    identity_buffer.extend_from_slice(identity);
                    let mut current = HistoryGroup {
                        identity: identity_buffer,
                        key: on_disk_key,
                        decided: false,
                        at_target: None,
                    };
                    current.observe(cf, block, value, target, disk_edge)?;
                    group = Some(current);
                }
            }
            history.next();
        }
        Ok(group)
    }
}

/// The header of canonical block `block_number`.
fn canonical_header(store: &Store, block_number: u64) -> Result<BlockHeader, StoreError> {
    store
        .get_block_header(block_number)?
        .ok_or_else(|| StoreError::Custom(format!("block {block_number} is not a canonical block")))
}

/// The tries of `header`'s block, live or archived.
fn pin_tries(store: &Store, header: &BlockHeader) -> Result<StateTries, StoreError> {
    store
        .tries_at(header.number, header.state_root)?
        .ok_or_else(|| {
            StoreError::Custom(format!("the state of block {} is not held", header.number))
        })
}

fn no_trie_nodes(block_number: u64) -> StoreError {
    StoreError::Custom(format!(
        "the state of block {block_number} is held without its trie nodes"
    ))
}

/// Writes the slots of the storage trie with root `storage_root` of the account whose hashed
/// address is `hashed_address`, as `tries` hold it.
fn put_slots_from_trie(
    writer: &mut StateFiles,
    tries: &StateTries,
    hashed_address: H256,
    storage_root: H256,
    block_number: u64,
) -> Result<(), StoreError> {
    let storage_trie = tries
        .storage_trie(hashed_address, storage_root)?
        .ok_or_else(|| no_trie_nodes(block_number))?;
    for (path, node) in storage_trie {
        if let Node::Leaf(leaf) = node {
            writer.put_slot(
                hashed_address,
                H256::from_slice(&path.to_bytes()),
                &leaf.value,
            )?;
        }
    }
    Ok(())
}

/// Writes into `codes` the codes whose hashes are `code_hashes`, in order.
fn put_codes(
    store: &Store,
    codes: &mut SstOutput,
    code_hashes: &BTreeSet<H256>,
    block_number: u64,
) -> Result<(), StoreError> {
    for code_hash in code_hashes {
        let code = store.get_account_code(*code_hash)?.ok_or_else(|| {
            StoreError::Custom(format!(
                "code {code_hash:#x} of block {block_number} is not held"
            ))
        })?;
        codes.put(code_hash.as_bytes(), code.code())?;
    }
    Ok(())
}

/// Writes a checkpoint of `header`'s state in `out_dir` from encoded values: accounts by
/// hashed address, slots by hashed address and hashed slot, and codes by hash, each in
/// ascending key order. Nothing is checked: [`bootstrap_era_from_checkpoint`] checks what it
/// reads.
pub fn write_checkpoint(
    out_dir: &Path,
    header: BlockHeader,
    accounts: impl IntoIterator<Item = (H256, Vec<u8>)>,
    storages: impl IntoIterator<Item = (H256, H256, Vec<u8>)>,
    codes: impl IntoIterator<Item = (H256, Vec<u8>)>,
) -> Result<CheckpointManifest, StoreError> {
    let mut writer = CheckpointWriter::create(out_dir)?;
    for (hashed_address, value) in accounts {
        writer.put_account(hashed_address, &value)?;
    }
    for (hashed_address, hashed_slot, value) in storages {
        writer.put_slot(hashed_address, hashed_slot, &value)?;
    }
    for (code_hash, bytecode) in codes {
        writer.put_code(code_hash, &bytecode)?;
    }
    writer.finish(header)
}

/// Installs the checkpoint in `checkpoint_dir` on `store`, which must hold no chain yet, as the
/// state of `expected_header`, the block the era starts after: once its manifest names that
/// block and every trie rebuilt from its values hashes to what the header says (see
/// [`Store::install_verified_checkpoint_sharded`], which builds it in 16 shards side by side).
/// The store's chain configuration is the caller's to set. A checkpoint that fails a check
/// leaves the store as it was.
pub async fn bootstrap_era_from_checkpoint(
    store: &Store,
    checkpoint_dir: &Path,
    expected_header: &BlockHeader,
) -> Result<CheckpointManifest, StoreError> {
    let reader = CheckpointReader::open(checkpoint_dir)?;
    let manifest = reader.manifest().clone();
    let block_hash = expected_header.hash();
    if manifest.block_number != expected_header.number
        || manifest.block_hash != block_hash
        || manifest.header.hash() != block_hash
        || manifest.state_root != expected_header.state_root
    {
        return Err(StoreError::Custom(format!(
            "the checkpoint is of block {} ({:#x}), not of block {} ({block_hash:#x})",
            manifest.block_number, manifest.block_hash, expected_header.number
        )));
    }
    // One shard per first nibble of the code hash, then one per first nibble of the hashed
    // address, each built side by side. Pass expected manifest counts and an O(log N) per-account
    // storage seek opener so revisiting large uncached contracts never rescans a nibble shard.
    let expected_counts = ethrex_storage::CheckpointCounts {
        accounts: manifest.account_count,
        storage_slots: manifest.storage_count,
        codes: manifest.code_count,
    };
    let counts = store
        .install_verified_checkpoint_sharded_with_seek(
            expected_header,
            Some(expected_counts),
            |nibble| reader.codes_in_nibble(nibble),
            |nibble| {
                Ok((
                    reader.accounts_in_nibble(nibble)?,
                    reader.storages_in_nibble(nibble)?,
                ))
            },
            |account_hash| reader.storages_for_account(account_hash),
        )
        .await?;
    if counts.accounts != manifest.account_count
        || counts.storage_slots != manifest.storage_count
        || counts.codes != manifest.code_count
    {
        return Err(StoreError::Custom(format!(
            "the checkpoint holds {counts:?}, its manifest says {} accounts, {} slots and {} codes",
            manifest.account_count, manifest.storage_count, manifest.code_count
        )));
    }
    Ok(manifest)
}

/// The file a finished era leaves in its data directory: its [`EraDoneManifest`].
pub const ERA_DONE_FILE: &str = "era_done.rlp";

/// Ancestor headers an era from a checkpoint stores below its start, the start included:
/// `BLOCKHASH` in its first block reads up to 256 blocks back.
const ERA_ANCESTOR_HEADERS: u64 = 256;

/// Ancestor bodies an era from a checkpoint stores, the start's included: a proof-of-work
/// block's ommers are checked against the ommers its last seven ancestors included.
const ERA_ANCESTOR_BODIES: u64 = 7;

/// What an era of the chain run on its own did: it ran the blocks after `start_block` up to
/// `end_block`, from the state at `start_block` to the state at `end_block`, with its archive
/// in `archive_mode` (see [`archive_mode_byte`]) and `trie_checkpoint_stride` (0 for an archive
/// without one). Eras where one ends at the block and state the next starts at, all with the
/// same archive settings, together run the stretch of the chain they cover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraDoneManifest {
    pub start_block: u64,
    pub end_block: u64,
    pub start_state_root: H256,
    pub end_state_root: H256,
    pub end_block_hash: H256,
    pub archive_mode: u8,
    pub trie_checkpoint_stride: u64,
}

impl EraDoneManifest {
    fn to_rlp(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        Encoder::new(&mut buf)
            .encode_field(&self.start_block)
            .encode_field(&self.end_block)
            .encode_field(&self.start_state_root)
            .encode_field(&self.end_state_root)
            .encode_field(&self.end_block_hash)
            .encode_field(&self.archive_mode)
            .encode_field(&self.trie_checkpoint_stride)
            .finish();
        buf
    }

    fn from_rlp(bytes: &[u8]) -> Result<Self, RLPDecodeError> {
        let decoder = Decoder::new(bytes)?;
        let (start_block, decoder) = decoder.decode_field("start_block")?;
        let (end_block, decoder) = decoder.decode_field("end_block")?;
        let (start_state_root, decoder) = decoder.decode_field("start_state_root")?;
        let (end_state_root, decoder) = decoder.decode_field("end_state_root")?;
        let (end_block_hash, decoder) = decoder.decode_field("end_block_hash")?;
        let (archive_mode, decoder) = decoder.decode_field("archive_mode")?;
        let (trie_checkpoint_stride, decoder) = decoder.decode_field("trie_checkpoint_stride")?;
        decoder.finish()?;
        Ok(Self {
            start_block,
            end_block,
            start_state_root,
            end_state_root,
            end_block_hash,
            archive_mode,
            trie_checkpoint_stride,
        })
    }

    /// Reads the manifest a finished era left in `dir`.
    pub fn read(dir: &Path) -> Result<Self, StoreError> {
        let path = dir.join(ERA_DONE_FILE);
        let bytes = std::fs::read(&path).map_err(|error| io_error(&path, error))?;
        Ok(Self::from_rlp(&bytes)?)
    }

    fn write(&self, dir: &Path) -> Result<(), StoreError> {
        write_durably(dir, ERA_DONE_FILE, &self.to_rlp())
    }
}

/// The file an era read from a source leaves in its data directory as soon as it starts: its
/// [`EraStartRecord`].
const ERA_START_FILE: &str = "era_start.rlp";

/// Where an era read from a source (see [`import_era_from_source`]) started: the block it
/// starts after, that block's hash and state root, and the last block it runs to. Written once
/// the start is known and before anything is stored, so an era that stops midway, cancelled or
/// crashed, is resumed from its database's head and still ends with the start it had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraStartRecord {
    pub start_block: u64,
    pub start_block_hash: H256,
    pub start_state_root: H256,
    pub target_end_block: u64,
}

impl EraStartRecord {
    fn to_rlp(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        Encoder::new(&mut buf)
            .encode_field(&self.start_block)
            .encode_field(&self.start_block_hash)
            .encode_field(&self.start_state_root)
            .encode_field(&self.target_end_block)
            .finish();
        buf
    }

    fn from_rlp(bytes: &[u8]) -> Result<Self, RLPDecodeError> {
        let decoder = Decoder::new(bytes)?;
        let (start_block, decoder) = decoder.decode_field("start_block")?;
        let (start_block_hash, decoder) = decoder.decode_field("start_block_hash")?;
        let (start_state_root, decoder) = decoder.decode_field("start_state_root")?;
        let (target_end_block, decoder) = decoder.decode_field("target_end_block")?;
        decoder.finish()?;
        Ok(Self {
            start_block,
            start_block_hash,
            start_state_root,
            target_end_block,
        })
    }

    /// Reads the record an era started in `dir` left, if any.
    pub fn read(dir: &Path) -> Result<Option<Self>, StoreError> {
        let path = dir.join(ERA_START_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(Self::from_rlp(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(&path, error)),
        }
    }

    fn write(&self, dir: &Path) -> Result<(), StoreError> {
        write_durably(dir, ERA_START_FILE, &self.to_rlp())
    }
}

/// Writes `bytes` as `dir/name` whole or not at all, and durably: into a temporary file,
/// synced, then renamed over the name, the directory synced after.
pub(crate) fn write_durably(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), StoreError> {
    std::fs::create_dir_all(dir).map_err(|error| io_error(dir, error))?;
    let path = dir.join(name);
    let temp = dir.join(format!("{name}.tmp"));
    let mut file = File::create(&temp).map_err(|error| io_error(&temp, error))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| io_error(&temp, error))?;
    drop(file);
    std::fs::rename(&temp, &path).map_err(|error| io_error(&path, error))?;
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|error| io_error(dir, error))
}

/// The byte an [`EraDoneManifest`] records for an archive in `mode`: 0 full, 1 plain, 2
/// sparse, and 0xff for an era run without one.
pub fn archive_mode_byte(mode: Option<ArchiveMode>) -> u8 {
    match mode {
        Some(ArchiveMode::Full) => 0,
        Some(ArchiveMode::Plain) => 1,
        Some(ArchiveMode::Sparse) => 2,
        None => 0xff,
    }
}

/// Starts an era after block `header` on `store`, which holds no chain yet and has its chain
/// configuration set: installs the checkpoint in `checkpoint_dir` as that block's state (see
/// [`bootstrap_era_from_checkpoint`]), then `ancestor_headers` and `ancestor_bodies`, what the
/// era's first blocks read of the blocks before it (see
/// [`Store::seed_checkpoint_ancestors`]).
pub async fn bootstrap_era(
    store: &Store,
    checkpoint_dir: &Path,
    header: &BlockHeader,
    ancestor_headers: &[BlockHeader],
    ancestor_bodies: &[(H256, BlockBody)],
) -> Result<CheckpointManifest, StoreError> {
    let manifest = bootstrap_era_from_checkpoint(store, checkpoint_dir, header).await?;
    store
        .seed_checkpoint_ancestors(ancestor_headers, ancestor_bodies)
        .await?;
    Ok(manifest)
}

/// Runs `blocks`, the blocks of an era after `store`'s head, through `blockchain`, each one
/// executed and checked as full sync checks it (state root, receipts, gas, header rules),
/// makes the last one the canonical head, and ends the era (see [`finish_era`]).
pub async fn run_era_blocks(
    store: &Store,
    blockchain: &Blockchain,
    blocks: Vec<Block>,
    archive: Option<&RocksDbArchiveStore>,
    out_dir: &Path,
) -> Result<EraDoneManifest, StoreError> {
    let start = era_start(store)?;
    let Some(first) = blocks.first() else {
        return Err(StoreError::Custom("an era with no blocks".to_string()));
    };
    if first.header.parent_hash != start.hash() {
        return Err(StoreError::Custom(format!(
            "block {} does not continue the store's head, block {}",
            first.header.number, start.number
        )));
    }
    // History far below any chain head: no reorg reaches it, so its commits keep no
    // `STATE_HISTORY` entries.
    let _skip_history = store.skip_state_history_upto(u64::MAX);
    let mut current_head_hash = start.hash();
    let mut pending: std::collections::VecDeque<Block> = blocks.into();
    let mut budget_cap: Option<usize> = None;
    let mut single_block_ckpt_retried = false;
    while !pending.is_empty() {
        let cap = crate::era1::execution_subchunk_capacity(store, current_head_hash)?;
        let effective_cap = budget_cap.map_or(cap, |b| b.min(cap)).max(1);
        let take = pending.len().min(effective_cap);
        let sub_blocks: Vec<Block> = pending.iter().take(take).cloned().collect();
        let Some(last) = sub_blocks.last() else {
            break;
        };
        let head = (last.header.number, last.hash());
        let canonical: Vec<(u64, H256)> = sub_blocks
            .iter()
            .take(sub_blocks.len().saturating_sub(1))
            .map(|block| (block.header.number, block.hash()))
            .collect();
        match blockchain
            .add_blocks_in_batch(sub_blocks, &[], CancellationToken::new())
            .await
        {
            Ok(()) => {
                store
                    .forkchoice_update(canonical, head.0, head.1, None, None)
                    .await?;
                current_head_hash = head.1;
                pending.drain(..take);
                single_block_ckpt_retried = false;
                if let Some(prev) = budget_cap {
                    let grown = prev.saturating_mul(2);
                    budget_cap = if grown >= cap { None } else { Some(grown) };
                }
            }
            Err((error, failure))
                if store.is_inline_merkle_v2()
                    && matches!(
                        &error,
                        ethrex_blockchain::error::ChainError::StoreError(err)
                            if err.is_unsealed_capacity_exhausted()
                    ) =>
            {
                if let Some(ref f) = failure
                    && let Some(pos) = pending
                        .iter()
                        .take(take)
                        .position(|b| b.hash() == f.last_valid_hash)
                    && store.get_block_header_by_hash(f.last_valid_hash)?.is_some()
                {
                    let advanced = pos + 1;
                    let prefix_canonical: Vec<(u64, H256)> = pending
                        .iter()
                        .take(pos)
                        .map(|b| (b.header.number, b.hash()))
                        .collect();
                    let last_valid_num = pending[pos].header.number;
                    store
                        .forkchoice_update(
                            prefix_canonical,
                            last_valid_num,
                            f.last_valid_hash,
                            None,
                            None,
                        )
                        .await?;
                    current_head_hash = f.last_valid_hash;
                    pending.drain(..advanced);
                    store.checkpoint_inline_merkle_v2_through(current_head_hash)?;
                    budget_cap = Some((take / 2).max(1));
                    single_block_ckpt_retried = false;
                    continue;
                }
                if take > 1 {
                    budget_cap = Some((take / 2).max(1));
                    single_block_ckpt_retried = false;
                    continue;
                }
                if !single_block_ckpt_retried && store.inline_merkle_v2_unsealed_depth() > 0 {
                    let depth_before = store.inline_merkle_v2_unsealed_depth();
                    store.checkpoint_inline_merkle_v2_through(current_head_hash)?;
                    if store.inline_merkle_v2_unsealed_depth() < depth_before {
                        single_block_ckpt_retried = true;
                        continue;
                    }
                }
                return Err(StoreError::Custom(format!(
                    "running the era's blocks: {error}"
                )));
            }
            Err((error, _)) => {
                return Err(StoreError::Custom(format!(
                    "running the era's blocks: {error}"
                )));
            }
        }
    }
    finish_era(
        store,
        start.number,
        start.state_root,
        None,
        archive,
        out_dir,
    )
    .await
}

/// Where an era read from era1 files starts and ends (see [`import_era_from_era1_dir`]).
#[derive(Debug, Clone, Default)]
pub struct Era1EraOptions {
    /// The block the era starts after: 0 for an era from genesis, which the store must hold
    /// already, or a block whose state `checkpoint` holds.
    pub from: u64,
    /// The era's last block.
    pub to: u64,
    /// The checkpoint of block `from`, for an era that does not start at genesis.
    pub checkpoint: Option<PathBuf>,
    /// The network the era1 file names carry (see [`Era1ImportOptions::network`]).
    pub network: Option<String>,
    /// Trusted accumulator roots by epoch (see [`Era1ImportOptions::expected_accumulators`]):
    /// they tie the files, the era's start block included, to a known history.
    pub expected_accumulators: Option<Vec<H256>>,
}

/// Where an era read from a [`BlockSource`] starts and ends (see [`import_era_from_source`]).
#[derive(Debug, Clone, Default)]
pub struct EraOptions {
    /// The block the era starts after: 0 for an era from genesis, which the store must hold
    /// already, or a block whose state `checkpoint` holds.
    pub from: u64,
    /// The era's last block.
    pub to: u64,
    /// The checkpoint of block `from`, for an era that does not start at genesis.
    pub checkpoint: Option<PathBuf>,
    /// The hash block `to` must have, from a source trusted for it (a finalized block's hash,
    /// say). The era checks that every block it runs is the child of the one before it, from
    /// the start block's hash on, so with the start block's state root, which the checkpoint
    /// is checked against, this ties every block of the era to that chain. The era ends
    /// without its manifest when its last block has another hash.
    pub expected_end_block_hash: Option<H256>,
}

/// Runs the era of `options` from the era1 files in `era1_dir` on `store`: the files are
/// checked as an import checks them (see [`Era1BlockSource`]) and the era run from them (see
/// [`import_era_from_source`]). With an archive in [`ArchiveMode::Sparse`], an era starts at
/// one of its trie checkpoints.
pub async fn import_era_from_era1_dir(
    store: &Store,
    blockchain: &Blockchain,
    era1_dir: &Path,
    options: &Era1EraOptions,
    archive: Option<&RocksDbArchiveStore>,
    out_dir: &Path,
    cancel: &CancellationToken,
) -> Result<EraDoneManifest, StoreError> {
    if options.to <= options.from {
        return Err(StoreError::Custom(format!(
            "an era ends after it starts: blocks {} to {}",
            options.from, options.to
        )));
    }
    let mut source = Era1BlockSource::new(
        era1_dir,
        Era1ImportOptions {
            network: options.network.clone(),
            max_block: Some(options.to),
            expected_accumulators: options.expected_accumulators.clone(),
        },
    )?;
    let era_options = EraOptions {
        from: options.from,
        to: options.to,
        checkpoint: options.checkpoint.clone(),
        expected_end_block_hash: None,
    };
    import_era_from_source(
        store,
        blockchain,
        &mut source,
        &era_options,
        archive,
        out_dir,
        cancel,
    )
    .await
}

/// Runs the era of `options` on `store` with the blocks of `source`, and ends it (see
/// [`finish_era`]).
///
/// An era that does not start at genesis starts on a store that holds no chain yet and has
/// its chain configuration set: its start block and the ancestors its first blocks read come
/// from `source`, and the checkpoint is installed as that block's state (see
/// [`bootstrap_era`]). Before that, the era records where it starts in `out_dir` (see
/// [`EraStartRecord`]). An era from genesis records it once it finds the genesis at the
/// store's head.
///
/// Every block `source` gives must continue the one before it: the next number, and the
/// previous block's hash as its parent hash, from the start block's hash on. With
/// `options.expected_end_block_hash`, the last block must have that hash. Blocks are run in
/// batches through one window pipeline kept open from batch to batch, each executed and
/// checked as full sync checks it (state root, receipts, gas, header rules, and the body
/// against the header unless the source checked it), and the head moves to the newest block
/// stored after each batch (see [`crate::era1::import_era1_dir`]).
///
/// An era that stopped midway (by `cancel`, an error, or a crash) resumes when run again on
/// the same store with the same start: the record in `out_dir` stands for the start, which
/// is not installed again, and the blocks run from the store's head on. The store's head
/// state must be at hand, as after a restart once its blocks above the disk edge are
/// executed again (the caller's to do, as for any node start). The record's last block
/// follows `options.to` when that changed, as long as the head is not past it. An era whose
/// manifest `out_dir` holds already, for the same blocks, is done: its manifest is returned
/// without running anything.
pub async fn import_era_from_source(
    store: &Store,
    blockchain: &Blockchain,
    source: &mut dyn BlockSource,
    options: &EraOptions,
    archive: Option<&RocksDbArchiveStore>,
    out_dir: &Path,
    cancel: &CancellationToken,
) -> Result<EraDoneManifest, StoreError> {
    if options.to <= options.from {
        return Err(StoreError::Custom(format!(
            "an era ends after it starts: blocks {} to {}",
            options.from, options.to
        )));
    }
    if out_dir.join(ERA_DONE_FILE).exists() {
        let done = EraDoneManifest::read(out_dir)?;
        if (done.start_block, done.end_block) != (options.from, options.to) {
            return Err(StoreError::Custom(format!(
                "{} holds the finished era of the blocks after {} to {}, not of those after {} \
                 to {}",
                out_dir.display(),
                done.start_block,
                done.end_block,
                options.from,
                options.to
            )));
        }
        check_end_block_hash(options.expected_end_block_hash, &done)?;
        return Ok(done);
    }
    let recorded = EraStartRecord::read(out_dir)?;
    if let Some(record) = &recorded
        && record.start_block != options.from
    {
        return Err(StoreError::Custom(format!(
            "{} holds an era started after block {}, not after block {}",
            out_dir.display(),
            record.start_block,
            options.from
        )));
    }
    // The start block is canonical once the era has started: genesis always, a checkpoint's
    // block once it is installed.
    let holds_chain = store.get_canonical_block_hash_sync(options.from)?.is_some();
    let start = match recorded {
        Some(mut record) if holds_chain => {
            // A stopped era, resumed from its database's head.
            let head = store.get_latest_block_number()?;
            if head < options.from || head > options.to {
                return Err(StoreError::Custom(format!(
                    "the era's database is at block {head}, outside the era of the blocks \
                     after {} to {}",
                    options.from, options.to
                )));
            }
            if store.get_canonical_block_hash_sync(options.from)? != Some(record.start_block_hash) {
                return Err(StoreError::Custom(format!(
                    "the era's database does not hold its start block {} ({:#x})",
                    record.start_block, record.start_block_hash
                )));
            }
            // A run stopped between installing the checkpoint and storing the ancestors its
            // first blocks read stores them now, the head still at the start.
            if let Some(parent) = options.from.checked_sub(1)
                && store.get_canonical_block_hash_sync(parent)?.is_none()
            {
                let (mut headers, bodies) = read_start_ancestors(source, options.from)?;
                headers.pop();
                store.seed_checkpoint_ancestors(&headers, &bodies).await?;
            }
            if record.target_end_block != options.to {
                record.target_end_block = options.to;
                record.write(out_dir)?;
            }
            info!(
                from = options.from,
                to = options.to,
                head,
                "Resuming an era from its database's head"
            );
            record
        }
        recorded => {
            if options.from > 0 {
                start_era_from_checkpoint(
                    store,
                    source,
                    options,
                    archive,
                    recorded.as_ref(),
                    out_dir,
                )
                .await?
            } else {
                let genesis = era_start(store)?;
                if genesis.number != 0 {
                    return Err(StoreError::Custom(format!(
                        "the store's head is block {}, the era starts after block 0",
                        genesis.number
                    )));
                }
                let record = EraStartRecord {
                    start_block: 0,
                    start_block_hash: genesis.hash(),
                    start_state_root: genesis.state_root,
                    target_end_block: options.to,
                };
                if recorded.is_some_and(|recorded| {
                    (recorded.start_block_hash, recorded.start_state_root)
                        != (record.start_block_hash, record.start_state_root)
                }) {
                    return Err(StoreError::Custom(format!(
                        "{} holds an era started from another genesis",
                        out_dir.display()
                    )));
                }
                record.write(out_dir)?;
                record
            }
        }
    };

    let head = store.get_latest_block_number()?;
    if head < options.to {
        let summary =
            run_source_blocks(store, blockchain, source, options.to, archive, cancel).await?;
        if summary.interrupted || summary.head != options.to {
            return Err(StoreError::Custom(format!(
                "the era stopped at block {}, before its last block {}: run it again to resume \
                 from there",
                summary.head, options.to
            )));
        }
    }
    let head = store.get_latest_block_number()?;
    if head != options.to {
        return Err(StoreError::Custom(format!(
            "the era's database is at block {head}, not at the era's last block {}",
            options.to
        )));
    }
    finish_era(
        store,
        start.start_block,
        start.start_state_root,
        options.expected_end_block_hash,
        archive,
        out_dir,
    )
    .await
}

/// Starts the era of `options`, after block `options.from`, on `store`, which holds no chain
/// yet: reads the start block and its ancestors from `source`, records the start in `out_dir`
/// (it must be the one `recorded` names, when an earlier run recorded one and stopped before
/// the start was installed), and installs the checkpoint (see [`bootstrap_era`]).
async fn start_era_from_checkpoint(
    store: &Store,
    source: &mut dyn BlockSource,
    options: &EraOptions,
    archive: Option<&RocksDbArchiveStore>,
    recorded: Option<&EraStartRecord>,
    out_dir: &Path,
) -> Result<EraStartRecord, StoreError> {
    if let Some(stride) = archive.and_then(RocksDbArchiveStore::trie_stride)
        && !options.from.is_multiple_of(stride)
    {
        return Err(StoreError::Custom(format!(
            "an era of a sparse archive starts at one of its trie checkpoints, every {stride} \
             blocks, not at block {}",
            options.from
        )));
    }
    let checkpoint = options.checkpoint.as_deref().ok_or_else(|| {
        StoreError::Custom(format!(
            "an era starting after block {} needs a checkpoint of its state",
            options.from
        ))
    })?;
    let (mut headers, bodies) = read_start_ancestors(source, options.from)?;
    let header = headers
        .pop()
        .filter(|header| header.number == options.from)
        .ok_or_else(|| {
            StoreError::Custom(format!("the block source lacks block {}", options.from))
        })?;
    let record = EraStartRecord {
        start_block: options.from,
        start_block_hash: header.hash(),
        start_state_root: header.state_root,
        target_end_block: options.to,
    };
    if recorded.is_some_and(|recorded| {
        (recorded.start_block_hash, recorded.start_state_root)
            != (record.start_block_hash, record.start_state_root)
    }) {
        return Err(StoreError::Custom(format!(
            "{} holds an era started from another block {}",
            out_dir.display(),
            options.from
        )));
    }
    // Recorded before the start is installed: a run stopped while installing it finds the
    // record and a store without a chain, and installs it again.
    record.write(out_dir)?;
    // Serialize heavy checkpoint installations machine-wide when orchestrated by
    // `import-parallel` (`ETHREX_BOOTSTRAP_LOCK_PATH`) to avoid NVMe read/write contention.
    let _bootstrap_lock = acquire_bootstrap_lock()?;
    bootstrap_era(store, checkpoint, &header, &headers, &bodies).await?;
    Ok(record)
}

fn acquire_bootstrap_lock() -> Result<Option<File>, StoreError> {
    let Ok(path_str) = std::env::var("ETHREX_BOOTSTRAP_LOCK_PATH") else {
        return Ok(None);
    };
    let trimmed = path_str.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(trimmed);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|error| io_error(&path, error))?;
    info!(lock = %path.display(), "Acquiring machine-wide checkpoint bootstrap lock");
    file.lock().map_err(|error| io_error(&path, error))?;
    Ok(Some(file))
}

/// The headers an era started after block `from` stores, `from`'s own last, and the bodies of
/// `from` and its last ancestors (see [`ERA_ANCESTOR_HEADERS`] and [`ERA_ANCESTOR_BODIES`]).
fn read_start_ancestors(
    source: &mut dyn BlockSource,
    from: BlockNumber,
) -> Result<Ancestors, StoreError> {
    source.read_ancestors(
        from.saturating_sub(ERA_ANCESTOR_HEADERS.saturating_sub(1)),
        from,
        from.saturating_sub(ERA_ANCESTOR_BODIES.saturating_sub(1)),
    )
}

/// Runs the blocks of `source` after `store`'s head, up to `last`, in batches through one
/// window pipeline kept open from batch to batch, each block checked to continue the block
/// before it (its number and parent hash), and moves the head as an era1 import does (see
/// [`crate::era1::import_era1_dir`]): after each batch, to the newest block stored, and once
/// every block run is stored at the end, whether the run ended, `cancel` stopped it, or an
/// error did. Waits for the persist worker before returning, so the next run re-executes as
/// little as an era1 import's does.
async fn run_source_blocks(
    store: &Store,
    blockchain: &Blockchain,
    source: &mut dyn BlockSource,
    last: BlockNumber,
    archive: Option<&RocksDbArchiveStore>,
    cancel: &CancellationToken,
) -> Result<Era1ImportSummary, StoreError> {
    if store.has_archive() && !store.flatkeyvalue_fully_generated()? {
        return Err(StoreError::Custom(
            "flat key-value generation must complete before blocks are archived".to_string(),
        ));
    }
    let head_number = store.get_latest_block_number()?;
    let head = store.get_block_header(head_number)?.ok_or_else(|| {
        StoreError::Custom(format!("the database lacks its head, block {head_number}"))
    })?;
    if !store.has_state_root(head.state_root)? {
        return Err(StoreError::Custom(format!(
            "the state of the head block {head_number} is not at hand: regenerate it first"
        )));
    }
    // History far below any chain head: its commits keep no `STATE_HISTORY` entries (see
    // `import_era1_dir`).
    let _journal_skip = store.skip_state_history_upto(BlockNumber::MAX);
    let mut import = Import::new(
        store,
        blockchain,
        archive,
        (head_number, head.hash()),
        source.bodies_checked(),
    );
    let mut parent = (head_number, head.hash());
    let batch_size = import_batch_size();
    // Whatever stops the run, the blocks it ran are stored and made canonical first.
    let ran = async {
        while let Some(next) = parent.0.checked_add(1).filter(|next| *next <= last) {
            if cancel.is_cancelled() {
                import.summary.interrupted = true;
                break;
            }
            let batch = source.read_batch(next, last, batch_size)?;
            if batch.is_empty() {
                return Err(StoreError::Custom(format!(
                    "the block source holds no block {next}"
                )));
            }
            for block in &batch {
                let hash = block.hash();
                if parent.0.checked_add(1) != Some(block.header.number)
                    || block.header.parent_hash != parent.1
                {
                    return Err(StoreError::Custom(format!(
                        "block {} ({hash:#x}) from the block source does not continue block {} \
                         ({:#x})",
                        block.header.number, parent.0, parent.1
                    )));
                }
                parent = (block.header.number, hash);
            }
            import.execute_chunk(batch).await.map_err(era1_error)?;
            tokio::task::yield_now().await;
        }
        Ok::<(), StoreError>(())
    }
    .await;
    let finished = import.finish().await.map_err(era1_error);
    ran?;
    finished?;
    store.wait_for_persistence_idle().await?;
    info!(
        head = import.summary.head,
        blocks = import.summary.blocks_imported,
        interrupted = import.summary.interrupted,
        "Era blocks stopped"
    );
    Ok(import.summary)
}

/// Fails unless the era of `done` ended at `expected`, when given.
fn check_end_block_hash(expected: Option<H256>, done: &EraDoneManifest) -> Result<(), StoreError> {
    match expected {
        Some(expected) if expected != done.end_block_hash => Err(StoreError::Custom(format!(
            "the era's last block {} is {:#x}, not the expected {expected:#x}",
            done.end_block, done.end_block_hash
        ))),
        _ => Ok(()),
    }
}

fn canonical_header_id(store: &Store, blk: BlockNumber) -> Result<(H256, H256), StoreError> {
    let hdr = store.get_block_header(blk)?.ok_or_else(|| {
        StoreError::Custom(format!(
            "missing canonical header for sparse checkpoint block {blk}"
        ))
    })?;
    Ok((hdr.hash(), hdr.state_root))
}

/// Ends an era started after block `start_block`, at state `start_state_root`, on `store`:
/// commits every block's state up to the canonical head to disk and to `archive` (see
/// [`Store::commit_through_head`]), flushes `CodeSlab` and main history tables, proves exact
/// durable head identity (`(number, hash, state_root)`) plus complete archive coverage (and
/// complete native Merkle anchor at stride boundaries), checks `expected_end_block_hash`, and
/// only then durably writes the era's [`EraDoneManifest`] in `out_dir`.
async fn finish_era(
    store: &Store,
    start_block: BlockNumber,
    start_state_root: H256,
    expected_end_block_hash: Option<H256>,
    archive: Option<&RocksDbArchiveStore>,
    out_dir: &Path,
) -> Result<EraDoneManifest, StoreError> {
    store.commit_through_head().await?;
    store.flush_code_slab()?;
    store.flush_all_cfs()?;
    let head = era_start(store)?;
    let head_hash = head.hash();
    if !store.has_state_root(head.state_root)? {
        return Err(StoreError::Custom(format!(
            "the state of the era's last block {} is not held",
            head.number
        )));
    }
    verify_store_durable_endpoint(store, head.number, head_hash, head.state_root)?;
    if let Some(arch) = archive {
        let oldest = arch.oldest_archived_block()?;
        let highest = arch.highest_archived_block()?;
        if oldest != Some(start_block) || highest != Some(head.number) {
            return Err(StoreError::Custom(format!(
                "era archive coverage ({oldest:?}..={highest:?}) does not match expected \
                 {start_block}..={}",
                head.number
            )));
        }
        if arch.mode() == ArchiveMode::Sparse
            && (store.is_inline_merkle_v2() || arch.has_native_merkle_data()?)
        {
            let disk_view = store.disk_read_view()?;
            arch.verify_native_sparse_coverage_with_headers(
                start_block,
                head.number,
                Some((disk_view, head.number)),
                Some(&|blk| canonical_header_id(store, blk)),
            )?;
            if arch
                .trie_stride()
                .is_some_and(|stride| stride > 0 && head.number.is_multiple_of(stride))
            {
                arch.verify_native_anchor(head.number, head_hash, head.state_root)?;
            }
        }
    }
    let manifest = EraDoneManifest {
        start_block,
        end_block: head.number,
        start_state_root,
        end_state_root: head.state_root,
        end_block_hash: head_hash,
        archive_mode: archive_mode_byte(archive.map(RocksDbArchiveStore::mode)),
        trie_checkpoint_stride: archive
            .and_then(RocksDbArchiveStore::trie_stride)
            .unwrap_or(0),
    };
    check_end_block_hash(expected_end_block_hash, &manifest)?;
    manifest.write(out_dir)?;
    Ok(manifest)
}

/// Verifies that `store`'s durable on-disk state matches `(block_number, block_hash, state_root)`.
fn verify_store_durable_endpoint(
    store: &Store,
    block_number: BlockNumber,
    block_hash: H256,
    state_root: H256,
) -> Result<(), StoreError> {
    if let Some((d_num, d_hash, d_root)) = store.inline_merkle_v2_durable_head_block() {
        if d_num != block_number || d_hash != block_hash || d_root != state_root {
            return Err(StoreError::Custom(format!(
                "era durable head is block {d_num} ({d_hash:#x}, state {d_root:#x}), expected \
                 block {block_number} ({block_hash:#x}, state {state_root:#x})"
            )));
        }
        return Ok(());
    }
    let snap = store.disk_snapshot()?;
    if snap.edge_block != Some(block_number) {
        return Err(StoreError::Custom(format!(
            "era disk edge is {:?}, expected block {block_number}",
            snap.edge_block
        )));
    }
    if let Some(edge_hash) = snap.edge_hash
        && edge_hash != block_hash
    {
        return Err(StoreError::Custom(format!(
            "era disk edge hash is {edge_hash:#x}, expected {block_hash:#x}"
        )));
    }
    Ok(())
}

/// The header of `store`'s canonical head.
fn era_start(store: &Store) -> Result<BlockHeader, StoreError> {
    let number = store.get_latest_block_number()?;
    store
        .get_block_header(number)?
        .ok_or_else(|| StoreError::Custom(format!("the store lacks its head, block {number}")))
}

fn era1_error(error: Era1Error) -> StoreError {
    StoreError::Custom(format!("era1 files: {error}"))
}

/// Where an era's data lives: its main database, its archive, and the directory holding its
/// [`EraDoneManifest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraDirs {
    pub db: PathBuf,
    pub archive: PathBuf,
    pub manifest: PathBuf,
}

impl EraDirs {
    /// The layout of a node's data directory: the main database in it, the archive in its
    /// `archive` directory, and the era's manifest beside the database's files.
    pub fn of_datadir(datadir: &Path) -> Self {
        Self {
            db: datadir.to_path_buf(),
            archive: datadir.join("archive"),
            manifest: datadir.to_path_buf(),
        }
    }
}

/// What [`merge_eras`] assembled: the blocks the merged archive serves, how many eras it
/// merged, and how many archive records and main-database blocks, codes and trie nodes it
/// copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeReport {
    pub lowest_block: u64,
    pub highest_block: u64,
    pub eras_merged: usize,
    pub archive_entries_merged: u64,
    pub main_entries_merged: u64,
}

/// The archive mode `byte` names in an [`EraDoneManifest`] (see [`archive_mode_byte`]).
fn archive_mode_of_byte(byte: u8) -> Result<Option<ArchiveMode>, StoreError> {
    match byte {
        0 => Ok(Some(ArchiveMode::Full)),
        1 => Ok(Some(ArchiveMode::Plain)),
        2 => Ok(Some(ArchiveMode::Sparse)),
        0xff => Ok(None),
        other => Err(StoreError::Custom(format!(
            "an era manifest names archive mode {other}"
        ))),
    }
}

/// Checks that the eras of `manifests`, oldest first, together run one stretch of the chain
/// from genesis: the first starts at genesis, each starts at the block and state the one
/// before it ends at, all keep their archives alike, and with a sparse archive each era
/// ends at one of its trie checkpoints.
pub fn check_era_seams(manifests: &[EraDoneManifest]) -> Result<(), StoreError> {
    let Some(first) = manifests.first() else {
        return Err(StoreError::Custom("no era to merge".to_string()));
    };
    if first.start_block != 0 {
        return Err(StoreError::Custom(format!(
            "the first era starts after block {}, not at genesis",
            first.start_block
        )));
    }
    if let Some(manifest) = manifests
        .iter()
        .find(|manifest| manifest.end_block <= manifest.start_block)
    {
        return Err(StoreError::Custom(format!(
            "an era ends at block {} but starts after block {}",
            manifest.end_block, manifest.start_block
        )));
    }
    let sparse = archive_mode_byte(Some(ArchiveMode::Sparse));
    for pair in manifests.windows(2) {
        let (earlier, later) = (&pair[0], &pair[1]);
        if earlier.end_block != later.start_block {
            return Err(StoreError::Custom(format!(
                "an era ends at block {} and the next starts after block {}",
                earlier.end_block, later.start_block
            )));
        }
        if earlier.end_state_root != later.start_state_root {
            return Err(StoreError::Custom(format!(
                "the era ending at block {} ends at state {:#x}, the next starts from {:#x}",
                earlier.end_block, earlier.end_state_root, later.start_state_root
            )));
        }
        if earlier.archive_mode != later.archive_mode
            || earlier.trie_checkpoint_stride != later.trie_checkpoint_stride
        {
            return Err(StoreError::Custom(format!(
                "the eras meeting at block {} keep their archives differently",
                earlier.end_block
            )));
        }
        if earlier.archive_mode == sparse
            && (earlier.trie_checkpoint_stride == 0
                || !earlier
                    .end_block
                    .is_multiple_of(earlier.trie_checkpoint_stride))
        {
            return Err(StoreError::Custom(format!(
                "an era of a sparse archive ends at block {}, not at one of its trie \
                 checkpoints",
                earlier.end_block
            )));
        }
    }
    Ok(())
}

/// Assembles in `out` the data of a node that ran the whole stretch of the chain the eras in
/// `eras`, oldest first, ran on their own (see [`check_era_seams`]), opening main databases
/// with `open_store`, which must take them without their archives (see
/// [`ethrex_storage::MissingArchive::Allow`]):
/// - the main database is a copy of the last era's, which holds the state at the chain's last
///   block, with the blocks and codes of the eras before it copied in (see
///   [`Store::import_history_from`]), the trie nodes they left on disk that it lacks (see
///   [`Store::import_trie_nodes_from`]), and genesis as its earliest block;
/// - the archive merges every era's records, reading the disks of the eras before the last
///   (see [`RocksDbArchiveStore::merge_eras_from`]), and serves every block from genesis on.
///
/// Each era's start block must be, in the era it starts, the block the era before it ended
/// at. `out`'s database and archive must not exist yet. The eras are only read.
pub async fn merge_eras(
    eras: &[EraDirs],
    out: &EraDirs,
    open_store: impl Fn(&Path) -> Result<Store, StoreError>,
) -> Result<MergeReport, StoreError> {
    if eras.len() < 2 {
        return Err(StoreError::Custom(
            "merging needs two eras or more".to_string(),
        ));
    }
    for dir in [&out.db, &out.archive] {
        if dir.exists() {
            return Err(StoreError::Custom(format!(
                "{} exists already: eras merge into new directories",
                dir.display()
            )));
        }
    }
    let manifests = eras
        .iter()
        .map(|era| EraDoneManifest::read(&era.manifest))
        .collect::<Result<Vec<_>, _>>()?;
    check_era_seams(&manifests)?;
    let (Some(last), Some(last_manifest)) = (eras.last(), manifests.last()) else {
        return Err(StoreError::Custom("no era to merge".to_string()));
    };
    let mode = archive_mode_of_byte(last_manifest.archive_mode)?;
    // Preflight every era archive's schema, mode/stride, bounds, and end HEADER_TAG identity
    // BEFORE creating `out.db` so a mismatch never leaves a half-populated output directory.
    if let Some(expected_mode) = mode {
        let mut expected_schema = None;
        for (era, manifest) in eras.iter().zip(&manifests) {
            let era_arch = RocksDbArchiveStore::open_existing(&era.archive)?;
            era_arch.require_no_segments()?;
            if era_arch.mode() != expected_mode
                || (expected_mode == ArchiveMode::Sparse
                    && era_arch.trie_stride() != Some(manifest.trie_checkpoint_stride))
            {
                return Err(StoreError::Custom(format!(
                    "era archive at {} does not match manifest mode/stride",
                    era.archive.display()
                )));
            }
            if let Some(prev) = expected_schema {
                if era_arch.schema() != prev {
                    return Err(StoreError::Custom(format!(
                        "the eras' archives are of layout versions {} and {}, which do not merge",
                        prev.version(),
                        era_arch.schema().version()
                    )));
                }
            } else {
                expected_schema = Some(era_arch.schema());
            }
            if era_arch.oldest_archived_block()? != Some(manifest.start_block)
                || era_arch.highest_archived_block()? != Some(manifest.end_block)
            {
                return Err(StoreError::Custom(format!(
                    "era archive bounds ({:?}..={:?}) do not match manifest {}..={}",
                    era_arch.oldest_archived_block()?,
                    era_arch.highest_archived_block()?,
                    manifest.start_block,
                    manifest.end_block
                )));
            }
            era_arch.verify_block_header_hash(manifest.end_block, manifest.end_block_hash)?;
            if mode == Some(ArchiveMode::Sparse) {
                let era_store = open_store(&era.db)?;
                let preflight_sparse = async {
                    era_store.load_initial_state().await?;
                    if era_store.is_inline_merkle_v2() || era_arch.has_native_merkle_data()? {
                        let disk_view = era_store.disk_read_view()?;
                        era_arch.verify_native_sparse_coverage_with_headers(
                            manifest.start_block,
                            manifest.end_block,
                            Some((disk_view, manifest.end_block)),
                            Some(&|blk| canonical_header_id(&era_store, blk)),
                        )?;
                    }
                    Ok::<(), StoreError>(())
                }
                .await;
                let closed = era_store.shutdown().await;
                preflight_sparse?;
                closed?;
            }
        }
    }
    let starts_where_ended = |store: &Store, index: usize| -> Result<(), StoreError> {
        let (Some(manifest), Some(previous)) = (
            manifests.get(index),
            index
                .checked_sub(1)
                .and_then(|previous| manifests.get(previous)),
        ) else {
            return Ok(());
        };
        let start = store.get_block_header(manifest.start_block)?;
        if start.map(|header| header.hash()) != Some(previous.end_block_hash) {
            return Err(StoreError::Custom(format!(
                "the era starting after block {} does not start at the block the era before it \
                 ended at",
                manifest.start_block
            )));
        }
        Ok(())
    };

    // The main database: the last era's, with the blocks of the eras before it.
    if let Some(parent) = out.db.parent() {
        std::fs::create_dir_all(parent).map_err(|error| io_error(parent, error))?;
    }
    {
        let base = open_store(&last.db)?;
        let copied = base.create_checkpoint(&out.db);
        let closed = base.shutdown().await;
        copied?;
        closed?;
    }
    let target = open_store(&out.db)?;
    let is_v2 = target.is_inline_merkle_v2();
    // On legacy RocksDB, earlier stores stay open until archive merge reads their trie tables.
    // On EthrexDB v6 (`is_v2`), legacy trie tables are empty so each source closes immediately.
    let mut sources: Vec<Store> = Vec::with_capacity(if is_v2 { 0 } else { eras.len() - 1 });
    let mut main_entries = 0u64;
    let merged = async {
        target.load_initial_state().await?;
        // Verify the last era's durable endpoint, seam continuity, and full history BEFORE mutating.
        starts_where_ended(&target, eras.len() - 1)?;
        verify_store_durable_endpoint(
            &target,
            last_manifest.end_block,
            last_manifest.end_block_hash,
            last_manifest.end_state_root,
        )?;
        let prev_of_last = manifests
            .get(eras.len() - 2)
            .map(|prev| prev.end_block_hash);
        target
            .verify_history_range_checked(
                last_manifest.start_block.saturating_add(1),
                last_manifest.end_block,
                last_manifest.end_block_hash,
                prev_of_last,
                Some(0),
            )
            .await?;

        // Durably fence live node startup BEFORE mutating `target`.
        target.set_pending_backfill_join(
            last_manifest.end_block,
            last_manifest.end_block_hash,
            last_manifest.end_state_root,
        )?;

        for (index, (era, manifest)) in eras.iter().zip(&manifests).enumerate() {
            if index + 1 == eras.len() {
                break;
            }
            let source = open_store(&era.db)?;
            let copied = async {
                source.load_initial_state().await?;
                starts_where_ended(&source, index)?;
                verify_store_durable_endpoint(
                    &source,
                    manifest.end_block,
                    manifest.end_block_hash,
                    manifest.end_state_root,
                )?;
                let first = if index == 0 {
                    0
                } else {
                    manifest.start_block.saturating_add(1)
                };
                let expected_first_parent = index
                    .checked_sub(1)
                    .and_then(|p| manifests.get(p))
                    .map(|prev| prev.end_block_hash);
                source
                    .verify_history_range_checked(
                        first,
                        manifest.end_block,
                        manifest.end_block_hash,
                        expected_first_parent,
                        Some(0),
                    )
                    .await?;
                target
                    .import_history_from(&source, first, manifest.end_block)
                    .await
            }
            .await;
            if is_v2 {
                let shutdown_res = source.shutdown().await;
                main_entries = main_entries.saturating_add(copied?);
                shutdown_res?;
            } else {
                sources.push(source);
                main_entries = main_entries.saturating_add(copied?);
            }
        }
        // The trie nodes the eras before the last left on their disks, the newest era's
        // first, where a node that ran every block holds them too. Inline-Merkle backends
        // (`EthrexDB` v6) store no legacy trie tables and skip this step.
        if !is_v2 {
            for source in sources.iter().rev() {
                main_entries = main_entries.saturating_add(target.import_trie_nodes_from(source)?);
            }
        }
        target.flush_code_slab()?;
        target.flush_all_cfs()?;
        Ok::<(), StoreError>(())
    }
    .await;
    let closed = target.shutdown().await;
    drop(target);

    // The archive: every era's records.
    let merge_archives = || -> Result<u64, StoreError> {
        merged?;
        closed?;
        let Some(mode) = mode else {
            return Ok(0);
        };
        let stride = (mode == ArchiveMode::Sparse).then_some(last_manifest.trie_checkpoint_stride);
        let era_archives = eras
            .iter()
            .map(|era| RocksDbArchiveStore::open_existing(&era.archive))
            .collect::<Result<Vec<_>, _>>()?;
        // Records are copied byte for byte, so every era's history keys must be laid out
        // alike, and the merged archive takes their layout. Checked before it is created.
        let schema = era_archives
            .first()
            .map(RocksDbArchiveStore::schema)
            .unwrap_or(HistorySchema::CURRENT);
        if let Some(other) = era_archives.iter().find(|era| era.schema() != schema) {
            return Err(StoreError::Custom(format!(
                "the eras' archives are of layout versions {} and {}, which do not merge",
                schema.version(),
                other.schema().version()
            )));
        }
        // Bind every era archive's exact coverage and end header hash to its verified manifest
        // BEFORE creating the destination archive or copying any records.
        for (era_arch, manifest) in era_archives.iter().zip(&manifests) {
            if era_arch.oldest_archived_block()? != Some(manifest.start_block)
                || era_arch.highest_archived_block()? != Some(manifest.end_block)
            {
                return Err(StoreError::Custom(format!(
                    "era archive bounds ({:?}..={:?}) do not match manifest {}..={}",
                    era_arch.oldest_archived_block()?,
                    era_arch.highest_archived_block()?,
                    manifest.start_block,
                    manifest.end_block
                )));
            }
            era_arch.verify_block_header_hash(manifest.end_block, manifest.end_block_hash)?;
        }
        let archive = RocksDbArchiveStore::open_with_schema(
            &out.archive,
            mode,
            crate::archive_block_cache_size(),
            stride,
            schema,
        )?;
        let era_archives: Vec<&RocksDbArchiveStore> = era_archives.iter().collect();
        let era_disks = sources
            .iter()
            .map(Store::disk_read_view)
            .collect::<Result<Vec<_>, _>>()?;
        archive.merge_eras_from_with_policy(
            &era_archives,
            &era_disks,
            is_v2 && mode == ArchiveMode::Sparse,
        )
    };
    let archive_entries = merge_archives();
    let mut closed = Ok(());
    for source in sources {
        let result = source.shutdown().await;
        if closed.is_ok() {
            closed = result;
        }
    }
    let archive_entries = archive_entries?;
    closed?;

    // Publish expanded genesis history bounds `(earliest=0, tx_index_floor=0, reconciled=true)`
    // and clear the outer merge fence LAST, only after both main history and archive are durable.
    let finalize_target = open_store(&out.db)?;
    let published = async {
        finalize_target.load_initial_state().await?;
        finalize_target
            .publish_backfill_history_bounds(0, 0)
            .await?;
        finalize_target.flush_all_cfs()?;
        finalize_target.clear_pending_backfill_join()?;
        Ok::<(), StoreError>(())
    }
    .await;
    let fin_closed = finalize_target.shutdown().await;
    published?;
    fin_closed?;

    Ok(MergeReport {
        lowest_block: 0,
        highest_block: last_manifest.end_block,
        eras_merged: eras.len(),
        archive_entries_merged: archive_entries,
        main_entries_merged: main_entries,
    })
}

/// Low-disk-overhead consuming merge for EthrexDB v6 eras: moves the newest era's directory into a
/// fenced staging location on the same filesystem (avoiding copying `ethrexdb.dat` and
/// `ethrexdb.code`), then prepends each preceding era newest-to-oldest (`k-2 ..= 0`), verifying
/// every era's history and native archive coverage before importing and reclaiming each consumed
/// source directory only after its history and archive records are durably committed.
///
/// Requires standard `EraDirs::of_datadir` layout (`archive == db/archive`) on every era and on
/// `out`, and fails closed if any source era is invalid or on a different filesystem.
pub const CONSUME_MERGE_STATE_FILE: &str = "consume_merge_state.rlp";

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveRetireRecord {
    path: String,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn dir_identity(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn dir_identity(_meta: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

#[derive(Debug)]
struct ConsumeMergeState {
    manifests: Vec<EraDoneManifest>,
    remaining_eras: u64,
    /// Canonicalized input era paths recorded by v2+ journals (`None` on legacy 2-field journals).
    era_db_paths: Option<Vec<String>>,
    /// Canonicalized output path recorded by v2+ journals (`None` on legacy 2-field journals).
    out_db_path: Option<String>,
    /// Exact retirement directory path and directory `(dev, ino)` identity durably recorded BEFORE
    /// renaming a verified consumed era so retries only remove the exact directory inode this
    /// merge renamed (`None` on legacy 2/4-field journals).
    active_retire: Option<ActiveRetireRecord>,
    /// Set durably when resuming an interrupted `prepend_verified_era` (and conservatively `true`
    /// on legacy 2/4-field journals) so source eras remain retained across any subsequent
    /// interruption until final `0..=end_block` verification passes.
    deferred_cleanup: bool,
}

impl ConsumeMergeState {
    fn to_rlp(&self) -> Vec<u8> {
        let encoded_manifests: Vec<Vec<u8>> =
            self.manifests.iter().map(EraDoneManifest::to_rlp).collect();
        let encoded_paths: Vec<Vec<u8>> = self
            .era_db_paths
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect();
        let encoded_out = self
            .out_db_path
            .as_deref()
            .unwrap_or("")
            .as_bytes()
            .to_vec();
        let (encoded_retire, retire_dev, retire_ino) = match &self.active_retire {
            Some(rec) => (rec.path.as_bytes().to_vec(), rec.dev, rec.ino),
            None => (Vec::new(), 0u64, 0u64),
        };
        let deferred_flag: u8 = u8::from(self.deferred_cleanup);
        let mut buf = Vec::new();
        Encoder::new(&mut buf)
            .encode_field(&self.remaining_eras)
            .encode_field(&encoded_manifests)
            .encode_field(&encoded_paths)
            .encode_field(&encoded_out)
            .encode_field(&encoded_retire)
            .encode_field(&deferred_flag)
            .encode_field(&retire_dev)
            .encode_field(&retire_ino)
            .finish();
        buf
    }

    fn from_rlp(bytes: &[u8]) -> Result<Self, StoreError> {
        let decoder = Decoder::new(bytes)?;
        let (remaining_eras, decoder): (u64, _) = decoder.decode_field("remaining_eras")?;
        let (encoded_manifests, decoder): (Vec<Vec<u8>>, _) = decoder.decode_field("manifests")?;
        let manifests = encoded_manifests
            .into_iter()
            .map(|raw| EraDoneManifest::from_rlp(&raw).map_err(StoreError::from))
            .collect::<Result<Vec<_>, _>>()?;
        // Accept legacy 2-field and 4-field journals conservatively: they cannot establish
        // whether sparse cleanup was deferred or prove retirement-directory inode ownership, so
        // decode `active_retire = None` and `deferred_cleanup = true`.
        if decoder.is_done() {
            decoder.finish()?;
            return Ok(Self {
                manifests,
                remaining_eras,
                era_db_paths: None,
                out_db_path: None,
                active_retire: None,
                deferred_cleanup: true,
            });
        }
        let (encoded_paths, decoder): (Vec<Vec<u8>>, _) = decoder.decode_field("era_db_paths")?;
        let (out_bytes, decoder): (Vec<u8>, _) = decoder.decode_field("out_db_path")?;
        let era_db_paths = encoded_paths
            .into_iter()
            .map(|raw| {
                String::from_utf8(raw).map_err(|e| {
                    StoreError::Custom(format!("non-utf8 era_db_path in consume merge state: {e}"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let out_db_path = String::from_utf8(out_bytes).map_err(|e| {
            StoreError::Custom(format!("non-utf8 out_db_path in consume merge state: {e}"))
        })?;
        if decoder.is_done() {
            decoder.finish()?;
            return Ok(Self {
                manifests,
                remaining_eras,
                era_db_paths: Some(era_db_paths),
                out_db_path: Some(out_db_path),
                active_retire: None,
                deferred_cleanup: true,
            });
        }
        let (retire_bytes, decoder): (Vec<u8>, _) = decoder.decode_field("active_retire_path")?;
        let (deferred_flag, decoder): (u8, _) = decoder.decode_field("deferred_cleanup")?;
        let retire_str = String::from_utf8(retire_bytes).map_err(|e| {
            StoreError::Custom(format!(
                "non-utf8 active_retire_path in consume merge state: {e}"
            ))
        })?;
        if deferred_flag > 1 {
            return Err(StoreError::Custom(format!(
                "invalid deferred_cleanup flag {deferred_flag} in consume merge state"
            )));
        }
        if decoder.is_done() {
            decoder.finish()?;
            if !retire_str.is_empty() {
                return Err(StoreError::Custom(format!(
                    "legacy 6-field consume merge journal records active retirement path {retire_str} \
                     without directory identity; refusing ambiguous automated deletion"
                )));
            }
            return Ok(Self {
                manifests,
                remaining_eras,
                era_db_paths: Some(era_db_paths),
                out_db_path: Some(out_db_path),
                active_retire: None,
                deferred_cleanup: deferred_flag == 1,
            });
        }
        let (retire_dev, decoder): (u64, _) = decoder.decode_field("active_retire_dev")?;
        let (retire_ino, decoder): (u64, _) = decoder.decode_field("active_retire_ino")?;
        decoder.finish()?;
        let active_retire = if retire_str.is_empty() {
            if retire_dev != 0 || retire_ino != 0 {
                return Err(StoreError::Custom(
                    "consume merge state has non-zero retire identity with empty path".to_string(),
                ));
            }
            None
        } else {
            Some(ActiveRetireRecord {
                path: retire_str,
                dev: retire_dev,
                ino: retire_ino,
            })
        };
        Ok(Self {
            manifests,
            remaining_eras,
            era_db_paths: Some(era_db_paths),
            out_db_path: Some(out_db_path),
            active_retire,
            deferred_cleanup: deferred_flag == 1,
        })
    }

    fn write(&self, dir: &Path) -> Result<(), StoreError> {
        write_durably(dir, CONSUME_MERGE_STATE_FILE, &self.to_rlp())
    }

    fn read(dir: &Path) -> Result<Option<Self>, StoreError> {
        let path = dir.join(CONSUME_MERGE_STATE_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(Self::from_rlp(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(&path, error)),
        }
    }
}

/// Resolves `path` by walking raw UTF-8 path segments from root, canonicalizing the deepest
/// existing prefix (following symlinks) and appending strictly literal normal entries for the
/// non-existent tail. Rejects non-UTF-8 paths and any literal `.` or `..` segment in the
/// non-existent tail (including interior `.` segments that `Path::components` would elide) so
/// containment checks always inspect the exact path used by filesystem operations.
fn resolve_path_with_existing_ancestor(path: &Path) -> Result<PathBuf, StoreError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| io_error(path, e))?
            .join(path)
    };
    // Require strict UTF-8 path representation so path isolation and journal binding never diverge
    // from the OS path used for rename/deletion via lossy replacement characters.
    let raw_str = abs.to_str().ok_or_else(|| {
        StoreError::Custom(format!(
            "path {} contains non-UTF-8 bytes; refusing consuming merge",
            path.display()
        ))
    })?;
    let is_abs_unix = raw_str.starts_with(std::path::MAIN_SEPARATOR);
    let raw_segs: Vec<&str> = raw_str
        .split(std::path::MAIN_SEPARATOR)
        .filter(|s| !s.is_empty())
        .collect();
    let mut prefix = if is_abs_unix {
        PathBuf::from(std::path::MAIN_SEPARATOR.to_string())
    } else {
        PathBuf::new()
    };
    let mut first_missing = raw_segs.len();
    for (idx, seg) in raw_segs.iter().enumerate() {
        let mut candidate = prefix.clone();
        candidate.push(seg);
        if candidate.exists() {
            prefix = candidate;
        } else {
            first_missing = idx;
            break;
        }
    }
    let mut resolved = if prefix.exists() {
        std::fs::canonicalize(&prefix).map_err(|e| io_error(&prefix, e))?
    } else {
        return Err(StoreError::Custom(format!(
            "path {} has no existing ancestor directory",
            path.display()
        )));
    };
    if resolved.to_str().is_none() {
        return Err(StoreError::Custom(format!(
            "canonicalized path {} contains non-UTF-8 bytes; refusing consuming merge",
            resolved.display()
        )));
    }
    for &seg in &raw_segs[first_missing..] {
        if seg == "." || seg == ".." {
            return Err(StoreError::Custom(format!(
                "path {} contains unresolved relative segment '{seg}' in non-existent tail",
                path.display()
            )));
        }
        resolved.push(seg);
    }
    Ok(resolved)
}

fn sync_parent_dir(path: &Path) -> Result<(), StoreError> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| io_error(dir, e))
}

/// Creates `dir` and any missing ancestors while fsyncing every ancestor directory from `dir` up
/// to the filesystem root (or `"."` for bare relative paths), guaranteeing power-loss reachability
/// even when retrying after a crash between `create_dir` and a parent fsync.
fn create_dir_all_durable(dir: &Path) -> Result<(), StoreError> {
    if dir.as_os_str().is_empty() {
        return File::open(".")
            .and_then(|d| d.sync_all())
            .map_err(|e| io_error(Path::new("."), e));
    }
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| io_error(dir, e))?
            .join(dir)
    };
    let mut missing = Vec::new();
    let mut cur: &Path = &abs;
    while !cur.exists() {
        missing.push(cur.to_path_buf());
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() || parent == cur {
            break;
        }
        cur = parent;
    }
    for to_create in missing.into_iter().rev() {
        match std::fs::create_dir(&to_create) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io_error(&to_create, e)),
        }
        sync_parent_dir(&to_create)?;
    }
    // Sync every ancestor from `abs` upward so a retry after an interrupted ancestor creation
    // never leaves an upper directory entry unsynced before moving a source beneath `abs`.
    let mut anc: Option<&Path> = Some(&abs);
    while let Some(d) = anc {
        if !d.as_os_str().is_empty() {
            File::open(d)
                .and_then(|f| f.sync_all())
                .map_err(|e| io_error(d, e))?;
        }
        let next = d.parent();
        if next == Some(d) {
            break;
        }
        anc = next;
    }
    Ok(())
}

/// Returns the manifest-bound retirement path (`<era.db>.deleting-<hash16>`) used to atomically
/// mark a consumed era directory before recursive removal so crashes mid-`remove_dir_all` remain
/// cleanly resumable without ever colliding with unrelated directories.
fn consumed_era_retire_dir(era_db: &Path, expected_manifest: &EraDoneManifest) -> PathBuf {
    let digest = ethrex_common::utils::keccak(expected_manifest.to_rlp());
    let tag: String = digest.0[..8].iter().map(|b| format!("{b:02x}")).collect();
    let name = format!(
        "{}.deleting-{tag}",
        era_db.file_name().and_then(|n| n.to_str()).unwrap_or("era")
    );
    era_db.with_file_name(name)
}

/// Safely reclaims an already-consumed era directory:
/// 1. Inspects `symlink_metadata` on BOTH `retired` and `era.db` first. If both exist, fails
///    closed because an atomic `rename(era.db, retired)` cannot leave both present.
/// 2. If `retired` exists alone, deletes it ONLY when `owned_retire` matches BOTH its exact
///    canonicalized path AND its filesystem `(dev, ino)` directory identity recorded before the
///    rename (syncing the parent directory before and after `remove_dir_all` and clearing
///    ownership afterward).
/// 3. If both `retired` and `era.db` are absent and `owned_retire` points to `retired`, syncs
///    the parent directory FIRST so any prior completed `remove_dir_all` is durable before
///    clearing ownership.
/// 4. If `era.db` exists alone, verifies a real directory containing a regular `era_done.rlp`
///    matching `expected_manifest.to_rlp()` byte-for-byte, durably records `(retired, dev, ino)`
///    BEFORE `rename(&era.db, &retired)`, syncs the parent, deletes `retired`, syncs the parent,
///    and clears ownership.
fn remove_verified_consumed_era_dir(
    era: &EraDirs,
    expected_manifest: &EraDoneManifest,
    owned_retire: Option<&ActiveRetireRecord>,
    record_retire: &mut dyn FnMut(Option<ActiveRetireRecord>) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let retired = consumed_era_retire_dir(&era.db, expected_manifest);
    let retired_resolved = resolve_path_with_existing_ancestor(&retired)?;
    let retired_str = retired_resolved
        .to_str()
        .ok_or_else(|| {
            StoreError::Custom(format!("non-UTF-8 retirement path {}", retired.display()))
        })?
        .to_owned();
    if let Some(other) = owned_retire.filter(|rec| rec.path != retired_str) {
        return Err(StoreError::Custom(format!(
            "refusing to retire {} while another active retirement path {} is unreconciled",
            era.db.display(),
            other.path
        )));
    }
    let retired_meta = match std::fs::symlink_metadata(&retired) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(&retired, e)),
        Ok(meta) => Some(meta),
    };
    let era_meta = match std::fs::symlink_metadata(&era.db) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(&era.db, e)),
        Ok(meta) => Some(meta),
    };
    let owns_this_retire = owned_retire.filter(|rec| rec.path == retired_str);

    match (retired_meta, era_meta) {
        (Some(_), Some(_)) => Err(StoreError::Custom(format!(
            "refusing to delete retirement path {}: source era {} still exists (ambiguous ownership)",
            retired.display(),
            era.db.display()
        ))),
        (Some(meta), None) => {
            let Some(rec) = owns_this_retire else {
                return Err(StoreError::Custom(format!(
                    "refusing to delete unowned pre-existing retirement path {}",
                    retired.display()
                )));
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::Custom(format!(
                    "refusing to delete non-directory or symlinked retired path {}",
                    retired.display()
                )));
            }
            let actual_id = dir_identity(&meta);
            if actual_id != (rec.dev, rec.ino) {
                return Err(StoreError::Custom(format!(
                    "refusing to delete retirement path {}: directory identity ({}, {}) does not match recorded era identity ({}, {})",
                    retired.display(),
                    actual_id.0,
                    actual_id.1,
                    rec.dev,
                    rec.ino
                )));
            }
            // Persist any in-flight `era.db -> retired` rename BEFORE starting recursive deletion.
            sync_parent_dir(&retired)?;
            std::fs::remove_dir_all(&retired).map_err(|error| io_error(&retired, error))?;
            sync_parent_dir(&retired)?;
            record_retire(None)?;
            Ok(())
        }
        (None, None) => {
            if owns_this_retire.is_some() {
                // Ensure any prior completed `remove_dir_all(&retired)` is durable on its parent
                // directory before clearing ownership in the journal.
                sync_parent_dir(&retired)?;
                record_retire(None)?;
            }
            Ok(())
        }
        (None, Some(meta)) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(StoreError::Custom(format!(
                    "refusing to delete non-directory or symlinked leftover path {}",
                    era.db.display()
                )));
            }
            let marker_path = era.db.join(ERA_DONE_FILE);
            let marker_meta = std::fs::symlink_metadata(&marker_path).map_err(|e| {
                StoreError::Custom(format!(
                    "refusing to delete leftover directory {} without a regular {ERA_DONE_FILE}: {e}",
                    era.db.display()
                ))
            })?;
            if !marker_meta.file_type().is_file() {
                return Err(StoreError::Custom(format!(
                    "refusing to delete leftover directory {}: {ERA_DONE_FILE} is not a regular file",
                    era.db.display()
                )));
            }
            let raw_bytes = std::fs::read(&marker_path).map_err(|e| io_error(&marker_path, e))?;
            if raw_bytes != expected_manifest.to_rlp() {
                return Err(StoreError::Custom(format!(
                    "refusing to delete leftover directory {}: on-disk {ERA_DONE_FILE} bytes do not match the consumed era manifest",
                    era.db.display()
                )));
            }
            let (dev, ino) = dir_identity(&meta);
            if let Some(rec) = owns_this_retire
                && (dev, ino) != (rec.dev, rec.ino)
            {
                return Err(StoreError::Custom(format!(
                    "refusing to delete source era {}: directory identity ({dev}, {ino}) does not match active retirement record ({}, {})",
                    era.db.display(),
                    rec.dev,
                    rec.ino
                )));
            }
            // Durably record and parent-sync the verified owner BEFORE every source rename,
            // including a matching-owner retry (in case a prior crash occurred before the journal's
            // parent directory was synced).
            record_retire(Some(ActiveRetireRecord {
                path: retired_str,
                dev,
                ino,
            }))?;
            std::fs::rename(&era.db, &retired).map_err(|error| io_error(&era.db, error))?;
            sync_parent_dir(&retired)?;
            std::fs::remove_dir_all(&retired).map_err(|error| io_error(&retired, error))?;
            sync_parent_dir(&retired)?;
            record_retire(None)?;
            Ok(())
        }
    }
}

/// Reclaims a contiguous range of already-consumed era directories, reconciling any active
/// `owned_retire` record FIRST so a prior in-flight retirement is never overwritten or bypassed
/// before its parent directory is durably synced and its ownership cleared.
fn reclaim_verified_consumed_eras(
    eras: &[EraDirs],
    manifests: &[EraDoneManifest],
    indices: std::ops::Range<usize>,
    owned_retire: &mut Option<ActiveRetireRecord>,
    write_journal: &mut dyn FnMut(Option<ActiveRetireRecord>) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let mut reconciled_owner_idx = None;
    if let Some(ref rec) = *owned_retire {
        let mut matched = None;
        for idx in indices.clone() {
            let retired = consumed_era_retire_dir(&eras[idx].db, &manifests[idx]);
            let resolved = resolve_path_with_existing_ancestor(&retired)?;
            let retired_str = resolved.to_str().ok_or_else(|| {
                StoreError::Custom(format!("non-UTF-8 retirement path {}", retired.display()))
            })?;
            if retired_str == rec.path {
                matched = Some(idx);
                break;
            }
        }
        let Some(owner_idx) = matched else {
            return Err(StoreError::Custom(format!(
                "refusing to proceed while active retirement path {} does not match any eligible consumed era",
                rec.path
            )));
        };
        let cur_owned = owned_retire.clone();
        let mut record_retire =
            |next_retire: Option<ActiveRetireRecord>| -> Result<(), StoreError> {
                *owned_retire = next_retire.clone();
                write_journal(next_retire)
            };
        remove_verified_consumed_era_dir(
            &eras[owner_idx],
            &manifests[owner_idx],
            cur_owned.as_ref(),
            &mut record_retire,
        )?;
        reconciled_owner_idx = Some(owner_idx);
    }
    for idx in indices {
        if Some(idx) == reconciled_owner_idx {
            continue;
        }
        let cur_owned = owned_retire.clone();
        let mut record_retire =
            |next_retire: Option<ActiveRetireRecord>| -> Result<(), StoreError> {
                *owned_retire = next_retire.clone();
                write_journal(next_retire)
            };
        remove_verified_consumed_era_dir(
            &eras[idx],
            &manifests[idx],
            cur_owned.as_ref(),
            &mut record_retire,
        )?;
    }
    Ok(())
}

/// Returns the staging directory path (`<out.db>.merging`) used by [`merge_eras_consuming`].
pub fn consume_merge_staging_dir(out_db: &Path) -> PathBuf {
    let staging_name = format!(
        "{}.merging",
        out_db
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("merged")
    );
    out_db.with_file_name(staging_name)
}

/// Returns `true` when an interrupted [`merge_eras_consuming`] run has a durable resume journal
/// either in `<out.db>.merging` (pre-publish) or in `<out.db>` (post-rename journal cleanup).
pub fn has_pending_consume_merge(out_db: &Path) -> bool {
    consume_merge_staging_dir(out_db)
        .join(CONSUME_MERGE_STATE_FILE)
        .exists()
        || out_db.join(CONSUME_MERGE_STATE_FILE).exists()
}

/// Low-disk consuming merge for EthrexDB v6 eras (`--consume-eras`).
///
/// See [`merge_eras_consuming_checked`] for the full durability contract and optional caller
/// era-spec pinning (`(from, to, expected_end_hash)`).
pub async fn merge_eras_consuming(
    eras: &[EraDirs],
    out: &EraDirs,
    open_store: impl Fn(&Path) -> Result<Store, StoreError>,
) -> Result<MergeReport, StoreError> {
    merge_eras_consuming_checked(eras, out, None, open_store).await
}

/// Like [`merge_eras_consuming`], additionally binding every era (including on resume from an
/// interrupted staging or post-rename journal) to the caller's trusted
/// `(start_block, end_block, expected_end_hash)` specifications.
pub async fn merge_eras_consuming_checked(
    eras: &[EraDirs],
    out: &EraDirs,
    expected_eras: Option<&[(BlockNumber, BlockNumber, H256)]>,
    open_store: impl Fn(&Path) -> Result<Store, StoreError>,
) -> Result<MergeReport, StoreError> {
    if eras.len() < 2 {
        return Err(StoreError::Custom(
            "merging needs two eras or more".to_string(),
        ));
    }
    if let Some(exp) = expected_eras
        && exp.len() != eras.len()
    {
        return Err(StoreError::Custom(format!(
            "expected_eras length {} does not match eras length {}",
            exp.len(),
            eras.len()
        )));
    }
    if out.archive != out.db.join("archive") {
        return Err(StoreError::Custom(
            "--consume-eras requires default <datadir>/archive layout on output".to_string(),
        ));
    }
    for era in eras {
        if era.archive != era.db.join("archive") || era.manifest != era.db {
            return Err(StoreError::Custom(format!(
                "--consume-eras requires default <datadir>/archive and <datadir>/{ERA_DONE_FILE} layout on era {}",
                era.db.display()
            )));
        }
    }

    let staging_db = consume_merge_staging_dir(&out.db);
    let post_publish_journal =
        !staging_db.exists() && out.db.join(CONSUME_MERGE_STATE_FILE).exists();
    if !post_publish_journal {
        for dir in [&out.db, &out.archive] {
            if dir.exists() {
                return Err(StoreError::Custom(format!(
                    "{} exists already: eras merge into new directories",
                    dir.display()
                )));
            }
        }
    }

    let resolved_out_db = resolve_path_with_existing_ancestor(&out.db)?;
    let resolved_staging_db = resolve_path_with_existing_ancestor(&staging_db)?;
    let mut resolved_era_dbs = Vec::with_capacity(eras.len());
    let mut labeled: Vec<(String, PathBuf)> = Vec::with_capacity(eras.len() * 2 + 2);
    for (i, era) in eras.iter().enumerate() {
        // Reject symlinks at era directory entries so rename/deletion operates strictly on real
        // directories with stable paths across retries.
        if let Ok(meta) = std::fs::symlink_metadata(&era.db)
            && meta.file_type().is_symlink()
        {
            return Err(StoreError::Custom(format!(
                "--consume-eras does not allow symlinked era directory {}",
                era.db.display()
            )));
        }
        if let Ok(meta) = std::fs::symlink_metadata(&era.archive)
            && meta.file_type().is_symlink()
        {
            return Err(StoreError::Custom(format!(
                "--consume-eras does not allow symlinked era archive directory {}",
                era.archive.display()
            )));
        }
        let r_db = resolve_path_with_existing_ancestor(&era.db)?;
        let r_arch = resolve_path_with_existing_ancestor(&era.archive)?;
        if era.db.exists() && r_arch != r_db.join("archive") {
            return Err(StoreError::Custom(format!(
                "--consume-eras requires era-{i} archive ({}) to reside directly inside {} \
                 without symlinks pointing elsewhere",
                r_arch.display(),
                r_db.display()
            )));
        }
        resolved_era_dbs.push(r_db.clone());
        labeled.push((format!("era-{i}"), r_db));
    }
    labeled.push(("staging".to_string(), resolved_staging_db));
    labeled.push(("output".to_string(), resolved_out_db.clone()));
    for i in 0..labeled.len() {
        for j in (i + 1)..labeled.len() {
            let (li, pi) = &labeled[i];
            let (lj, pj) = &labeled[j];
            if pi == pj || pi.starts_with(pj) || pj.starts_with(pi) {
                return Err(StoreError::Custom(format!(
                    "--consume-eras path conflict: {li} ({}) overlaps {lj} ({}); \
                     output and staging directories must be disjoint from every input era",
                    pi.display(),
                    pj.display()
                )));
            }
        }
    }
    let resolved_era_db_strings: Vec<String> = resolved_era_dbs
        .iter()
        .map(|p| {
            p.to_str()
                .map(str::to_owned)
                .ok_or_else(|| StoreError::Custom(format!("non-UTF-8 era path {}", p.display())))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let resolved_out_db_string = resolved_out_db.to_str().map(str::to_owned).ok_or_else(|| {
        StoreError::Custom(format!(
            "non-UTF-8 output path {}",
            resolved_out_db.display()
        ))
    })?;

    let verify_expected_specs = |manifests: &[EraDoneManifest]| -> Result<(), StoreError> {
        if let Some(exp) = expected_eras {
            for (idx, (m, &(exp_from, exp_to, exp_hash))) in
                manifests.iter().zip(exp.iter()).enumerate()
            {
                if m.start_block != exp_from
                    || m.end_block != exp_to
                    || m.end_block_hash != exp_hash
                {
                    return Err(StoreError::Custom(format!(
                        "era {idx} manifest ({}..={}, {:#x}) does not match requested spec ({exp_from}..={exp_to}, {exp_hash:#x})",
                        m.start_block, m.end_block, m.end_block_hash
                    )));
                }
            }
        }
        Ok(())
    };

    // Post-final-rename crash recovery: `staging_db -> out.db` already succeeded, leaving only
    // `consume_merge_state.rlp` (and any stale era markers) to verify and clean up.
    if post_publish_journal {
        let Some(state) = ConsumeMergeState::read(&out.db)? else {
            return Err(StoreError::Custom(format!(
                "output directory {} lost {CONSUME_MERGE_STATE_FILE} during recovery",
                out.db.display()
            )));
        };
        if state.manifests.len() != eras.len()
            || state.remaining_eras != 0
            || state
                .era_db_paths
                .as_ref()
                .is_some_and(|p| p != &resolved_era_db_strings)
            || state
                .out_db_path
                .as_ref()
                .is_some_and(|p| p != &resolved_out_db_string)
        {
            return Err(StoreError::Custom(format!(
                "published output {} resume journal does not match a completed consuming merge for these eras",
                out.db.display()
            )));
        }
        check_era_seams(&state.manifests)?;
        verify_expected_specs(&state.manifests)?;
        let last_manifest = state
            .manifests
            .last()
            .ok_or_else(|| StoreError::Custom("no era in published journal".to_string()))?;
        let mode = archive_mode_of_byte(last_manifest.archive_mode)?.ok_or_else(|| {
            StoreError::Custom("--consume-eras requires attached archive".to_string())
        })?;

        let out_archive = RocksDbArchiveStore::open_existing(&out.archive)?;
        if out_archive.mode() != mode
            || (mode == ArchiveMode::Sparse
                && out_archive.trie_stride() != Some(last_manifest.trie_checkpoint_stride))
        {
            return Err(StoreError::Custom(format!(
                "published archive mode/stride ({}/{:?}) does not match journal ({}/{})",
                out_archive.mode(),
                out_archive.trie_stride(),
                mode,
                last_manifest.trie_checkpoint_stride
            )));
        }
        let out_store = open_store(&out.db)?;
        let check_published = async {
            out_store.load_initial_state().await?;
            verify_store_durable_endpoint(
                &out_store,
                last_manifest.end_block,
                last_manifest.end_block_hash,
                last_manifest.end_state_root,
            )?;
            out_store
                .verify_history_range_checked(
                    0,
                    last_manifest.end_block,
                    last_manifest.end_block_hash,
                    None,
                    Some(0),
                )
                .await?;
            if out_archive.oldest_archived_block()? != Some(0)
                || out_archive.highest_archived_block()? != Some(last_manifest.end_block)
            {
                return Err(StoreError::Custom(format!(
                    "published archive bounds ({:?}..={:?}) do not match expected 0..={}",
                    out_archive.oldest_archived_block()?,
                    out_archive.highest_archived_block()?,
                    last_manifest.end_block
                )));
            }
            out_archive
                .verify_block_header_hash(last_manifest.end_block, last_manifest.end_block_hash)?;
            if mode == ArchiveMode::Sparse {
                let disk_view = out_store.disk_read_view()?;
                out_archive.verify_native_sparse_coverage_with_headers(
                    0,
                    last_manifest.end_block,
                    Some((disk_view, last_manifest.end_block)),
                    Some(&|blk| canonical_header_id(&out_store, blk)),
                )?;
            }
            Ok::<(), StoreError>(())
        }
        .await;
        let closed = out_store.shutdown().await;
        drop(out_store);
        drop(out_archive);
        check_published?;
        closed?;

        // Ensure the final `staging_db -> out.db` rename is durably synced on the parent directory
        // BEFORE retiring `consume_merge_state.rlp` or reclaiming any leftover source eras.
        sync_parent_dir(&out.db)?;
        let mut owned_retire = state.active_retire.clone();
        reclaim_verified_consumed_eras(
            eras,
            &state.manifests,
            0..(eras.len() - 1),
            &mut owned_retire,
            &mut |next_retire| {
                ConsumeMergeState {
                    manifests: state.manifests.clone(),
                    remaining_eras: 0,
                    era_db_paths: Some(resolved_era_db_strings.clone()),
                    out_db_path: Some(resolved_out_db_string.clone()),
                    active_retire: next_retire,
                    deferred_cleanup: false,
                }
                .write(&out.db)
            },
        )?;
        if let Some(ref stale) = owned_retire {
            return Err(StoreError::Custom(format!(
                "refusing to discard consume merge journal while retirement path {} remains unreconciled",
                stale.path
            )));
        }
        for marker in [CONSUME_MERGE_STATE_FILE, ERA_DONE_FILE, ERA_START_FILE] {
            let p = out.db.join(marker);
            if p.exists() {
                std::fs::remove_file(&p).map_err(|e| io_error(&p, e))?;
                sync_parent_dir(&p)?;
            }
        }
        return Ok(MergeReport {
            lowest_block: 0,
            highest_block: last_manifest.end_block,
            eras_merged: eras.len(),
            archive_entries_merged: 0,
            main_entries_merged: 0,
        });
    }

    let resuming = staging_db.exists();
    let (manifests, mut remaining_eras, mut owned_retire_path, mut deferred_consumed_cleanup) =
        if resuming {
            let Some(state) = ConsumeMergeState::read(&staging_db)? else {
                return Err(StoreError::Custom(format!(
                    "staging directory {} exists without a valid {CONSUME_MERGE_STATE_FILE}; \
                     do not delete it before verifying whether it holds the only copy of consumed eras",
                    staging_db.display()
                )));
            };
            if state.manifests.len() != eras.len()
                || state.remaining_eras as usize >= eras.len()
                || state
                    .era_db_paths
                    .as_ref()
                    .is_some_and(|p| p != &resolved_era_db_strings)
                || state
                    .out_db_path
                    .as_ref()
                    .is_some_and(|p| p != &resolved_out_db_string)
            {
                return Err(StoreError::Custom(format!(
                    "staging directory {} resume state does not match the requested input eras or output path",
                    staging_db.display()
                )));
            }
            check_era_seams(&state.manifests)?;
            verify_expected_specs(&state.manifests)?;
            // Verify every still-unconsumed era matches its recorded manifest.
            for idx in 0..(state.remaining_eras as usize) {
                let disk_manifest = EraDoneManifest::read(&eras[idx].manifest)?;
                if disk_manifest != state.manifests[idx] {
                    return Err(StoreError::Custom(format!(
                        "resumed --consume-eras mismatch on era {idx}: on-disk manifest differs from staging record"
                    )));
                }
            }
            (
                state.manifests,
                state.remaining_eras as usize,
                state.active_retire,
                state.deferred_cleanup,
            )
        } else {
            let manifests = eras
                .iter()
                .map(|era| EraDoneManifest::read(&era.manifest))
                .collect::<Result<Vec<_>, _>>()?;
            check_era_seams(&manifests)?;
            verify_expected_specs(&manifests)?;
            (manifests, eras.len() - 1, None, false)
        };

    let (Some(last), Some(last_manifest)) = (eras.last(), manifests.last()) else {
        return Err(StoreError::Custom("no era to merge".to_string()));
    };
    let mode = archive_mode_of_byte(last_manifest.archive_mode)?;
    let Some(mode) = mode else {
        return Err(StoreError::Custom(
            "--consume-eras requires attached era archives".to_string(),
        ));
    };

    if !resuming {
        // Full preflight: verify EVERY era's archive compatibility, pending markers, pivot_base
        // identity (on the newest era), end HEADER_TAG identity, main store durable endpoint +
        // full history, AND (for sparse) cryptographic checkpoint shard commitments bound to
        // canonical headers BEFORE renaming or deleting ANY era!
        let mut expected_schema = None;
        for (index, (era, manifest)) in eras.iter().zip(&manifests).enumerate() {
            // A fresh run must refuse any pre-existing retirement path (including dangling symlinks)
            // so unrelated data can never be touched, and must verify it does not overlap merge paths.
            let retire = consumed_era_retire_dir(&era.db, manifest);
            match std::fs::symlink_metadata(&retire) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(StoreError::Custom(format!(
                        "--consume-eras retirement path {} already exists; refusing fresh merge",
                        retire.display()
                    )));
                }
                Err(e) => return Err(io_error(&retire, e)),
            }
            let r_retire = resolve_path_with_existing_ancestor(&retire)?;
            for (li, pi) in &labeled {
                if r_retire == *pi || r_retire.starts_with(pi) || pi.starts_with(&r_retire) {
                    return Err(StoreError::Custom(format!(
                        "--consume-eras path conflict: era-{index} retirement path ({}) overlaps {li} ({})",
                        r_retire.display(),
                        pi.display()
                    )));
                }
            }
            let arch = RocksDbArchiveStore::open_existing(&era.archive)?;
            arch.require_no_segments()?;
            if arch.has_pending_reorg()? {
                return Err(StoreError::Custom(format!(
                    "era {index} archive at {} has a pending reorg; refusing consuming merge",
                    era.archive.display()
                )));
            }
            if arch.has_pending_backfill()? {
                return Err(StoreError::Custom(format!(
                    "era {index} archive at {} has an interrupted backfill marker; refusing consuming merge",
                    era.archive.display()
                )));
            }
            if arch.mode() != mode
                || (mode == ArchiveMode::Sparse
                    && arch.trie_stride() != Some(manifest.trie_checkpoint_stride))
            {
                return Err(StoreError::Custom(format!(
                    "era archive at {} does not match manifest mode/stride",
                    era.archive.display()
                )));
            }
            if let Some(prev) = expected_schema {
                if arch.schema() != prev {
                    return Err(StoreError::Custom(
                        "era archives have mismatched layout versions".to_string(),
                    ));
                }
            } else {
                expected_schema = Some(arch.schema());
            }
            if arch.has_legacy_trie_history()? {
                return Err(StoreError::Custom(
                    "--consume-eras is supported on EthrexDB v6 eras without legacy trie history"
                        .to_string(),
                ));
            }
            if arch.oldest_archived_block()? != Some(manifest.start_block)
                || arch.highest_archived_block()? != Some(manifest.end_block)
            {
                return Err(StoreError::Custom(format!(
                    "era archive at {} bounds ({:?}..={:?}) do not match manifest {}..={}",
                    era.archive.display(),
                    arch.oldest_archived_block()?,
                    arch.highest_archived_block()?,
                    manifest.start_block,
                    manifest.end_block
                )));
            }
            arch.verify_block_header_hash(manifest.end_block, manifest.end_block_hash)?;

            let prev_end_hash = index
                .checked_sub(1)
                .and_then(|p| manifests.get(p))
                .map(|m| m.end_block_hash);
            // Verify newest era's `pivot_base` BEFORE moving `last.db` so an invalid pivot
            // identity never creates an unadvanceable staging directory.
            if index == eras.len() - 1 {
                let expected_pivot_hash = prev_end_hash.ok_or_else(|| {
                    StoreError::Custom(
                        "missing previous era end hash for newest era pivot".to_string(),
                    )
                })?;
                let Some(pivot) = arch.pivot_base()? else {
                    return Err(StoreError::Custom(format!(
                        "newest era archive at {} is missing verified pivot_base at block {}",
                        era.archive.display(),
                        manifest.start_block
                    )));
                };
                if pivot.block_number != manifest.start_block
                    || pivot.block_hash != expected_pivot_hash
                    || pivot.state_root != manifest.start_state_root
                {
                    return Err(StoreError::Custom(format!(
                        "newest era archive pivot_base ({}, {:#x}, {:#x}) does not match expected seam ({}, {expected_pivot_hash:#x}, {:#x})",
                        pivot.block_number,
                        pivot.block_hash,
                        pivot.state_root,
                        manifest.start_block,
                        manifest.start_state_root
                    )));
                }
            }

            let first = if index == 0 {
                0
            } else {
                manifest.start_block.saturating_add(1)
            };
            let era_store = open_store(&era.db)?;
            let preflight_store = async {
                era_store.load_initial_state().await?;
                if !era_store.is_inline_merkle_v2() {
                    return Err(StoreError::Custom(
                        "--consume-eras requires EthrexDB v6 storage backend".to_string(),
                    ));
                }
                verify_store_durable_endpoint(
                    &era_store,
                    manifest.end_block,
                    manifest.end_block_hash,
                    manifest.end_state_root,
                )?;
                if let Some(prev_hash) = prev_end_hash {
                    let start_hdr = era_store.get_block_header(manifest.start_block)?;
                    if start_hdr.map(|h| h.hash()) != Some(prev_hash) {
                        return Err(StoreError::Custom(format!(
                            "era {index} start block {} hash does not match previous era end {prev_hash:#x}",
                            manifest.start_block
                        )));
                    }
                }
                era_store
                    .verify_history_range_checked(
                        first,
                        manifest.end_block,
                        manifest.end_block_hash,
                        prev_end_hash,
                        Some(0),
                    )
                    .await?;
                if mode == ArchiveMode::Sparse {
                    let disk_view = era_store.disk_read_view()?;
                    arch.verify_native_sparse_coverage_with_headers(
                        manifest.start_block,
                        manifest.end_block,
                        Some((disk_view, manifest.end_block)),
                        Some(&|blk| canonical_header_id(&era_store, blk)),
                    )?;
                }
                Ok::<(), StoreError>(())
            }
            .await;
            let closed = era_store.shutdown().await;
            preflight_store?;
            closed?;
        }

        // Write the durable resume journal INSIDE `last.db` BEFORE renaming `last.db -> staging_db`
        // so there is zero crash window where `staging_db` exists without its resume journal.
        ConsumeMergeState {
            manifests: manifests.clone(),
            remaining_eras: remaining_eras as u64,
            era_db_paths: Some(resolved_era_db_strings.clone()),
            out_db_path: Some(resolved_out_db_string.clone()),
            active_retire: None,
            deferred_cleanup: false,
        }
        .write(&last.db)?;
        if let Some(parent) = out.db.parent() {
            create_dir_all_durable(parent)?;
        }
        std::fs::rename(&last.db, &staging_db).map_err(|error| {
            let _ = std::fs::remove_file(last.db.join(CONSUME_MERGE_STATE_FILE));
            StoreError::Custom(format!(
                "failed to move newest era {} -> {} (must reside on the same filesystem): {error}",
                last.db.display(),
                staging_db.display()
            ))
        })?;
        sync_parent_dir(&staging_db)?;
        sync_parent_dir(&last.db)?;
    }

    // Remove stale era marker files from staging unconditionally (covering both fresh runs and
    // resumes after an interruption right after the `last.db -> staging_db` rename).
    for marker in [ERA_DONE_FILE, ERA_START_FILE] {
        let p = staging_db.join(marker);
        if p.exists() {
            std::fs::remove_file(&p).map_err(|e| io_error(&p, e))?;
            sync_parent_dir(&p)?;
        }
    }

    let target_archive_path = staging_db.join("archive");
    let target_archive = RocksDbArchiveStore::open_existing(&target_archive_path)?;
    target_archive.require_no_segments()?;
    let target = open_store(&staging_db)?;
    let mut main_entries = 0u64;
    let mut archive_entries = 0u64;
    let run_consume = async {
        target.load_initial_state().await?;
        // Verify staged endpoint & archive identity unconditionally BEFORE any leftover cleanup
        // or merge mutation!
        verify_store_durable_endpoint(
            &target,
            last_manifest.end_block,
            last_manifest.end_block_hash,
            last_manifest.end_state_root,
        )?;
        if target_archive.highest_archived_block()? != Some(last_manifest.end_block) {
            return Err(StoreError::Custom(format!(
                "staged archive highest block {:?} does not match expected {}",
                target_archive.highest_archived_block()?,
                last_manifest.end_block
            )));
        }
        target_archive
            .verify_block_header_hash(last_manifest.end_block, last_manifest.end_block_hash)?;

        if resuming {
            // Reconcile journal `remaining_eras` against actual staged archive mode/stride,
            // lower bound, pivot seam, main-store history, and (when no partial prepend is in
            // flight) cryptographic shard commitments BEFORE reclaiming any source era directory!
            if target_archive.mode() != mode
                || (mode == ArchiveMode::Sparse
                    && target_archive.trie_stride() != Some(last_manifest.trie_checkpoint_stride))
            {
                return Err(StoreError::Custom(format!(
                    "staged archive mode/stride ({}/{:?}) does not match journal ({}/{})",
                    target_archive.mode(),
                    target_archive.trie_stride(),
                    mode,
                    last_manifest.trie_checkpoint_stride
                )));
            }
            let pending_prepend = target_archive.has_pending_backfill()?;
            if pending_prepend && remaining_eras == 0 {
                return Err(StoreError::Custom(
                    "staged archive has an interrupted backfill marker while journal records remaining_eras=0"
                        .to_string(),
                ));
            }
            let expected_staged_lowest = manifests[remaining_eras].start_block;
            let Some(actual_oldest) = target_archive.oldest_archived_block()? else {
                return Err(StoreError::Custom(
                    "staged archive is missing oldest archived block on resume".to_string(),
                ));
            };
            let staged_start_idx = if actual_oldest == expected_staged_lowest {
                remaining_eras
            } else if !pending_prepend
                && remaining_eras > 0
                && actual_oldest == manifests[remaining_eras - 1].start_block
            {
                // Interrupted after `prepend_verified_era` for `remaining_eras - 1` succeeded
                // cleanly (and cleared `PENDING_BACKFILL_KEY`) before `ConsumeMergeState` advanced.
                remaining_eras - 1
            } else {
                return Err(StoreError::Custom(format!(
                    "staged archive oldest block {actual_oldest} does not reconcile with journal \
                     remaining_eras={remaining_eras} (expected lower bound {expected_staged_lowest}, \
                     pending_prepend={pending_prepend}); refusing to reclaim source eras"
                )));
            };
            let staged_start_manifest = &manifests[staged_start_idx];
            if actual_oldest > 0 {
                let prev_seam_hash = manifests[staged_start_idx - 1].end_block_hash;
                let Some(pivot) = target_archive.pivot_base()? else {
                    return Err(StoreError::Custom(format!(
                        "staged archive at oldest block {actual_oldest} is missing pivot_base on resume"
                    )));
                };
                if pivot.block_number != actual_oldest
                    || pivot.block_hash != prev_seam_hash
                    || pivot.state_root != staged_start_manifest.start_state_root
                {
                    return Err(StoreError::Custom(format!(
                        "staged archive pivot_base ({}, {:#x}, {:#x}) disagrees with expected seam ({actual_oldest}, {prev_seam_hash:#x}, {:#x})",
                        pivot.block_number,
                        pivot.block_hash,
                        pivot.state_root,
                        staged_start_manifest.start_state_root
                    )));
                }
            }
            let staged_first = if staged_start_idx == 0 {
                0
            } else {
                actual_oldest.saturating_add(1)
            };
            let staged_prev_hash = staged_start_idx
                .checked_sub(1)
                .and_then(|p| manifests.get(p))
                .map(|m| m.end_block_hash);
            target
                .verify_history_range_checked(
                    staged_first,
                    last_manifest.end_block,
                    last_manifest.end_block_hash,
                    staged_prev_hash,
                    Some(0),
                )
                .await?;
            if pending_prepend {
                // An interrupted `prepend_verified_era` left partial archive rows below
                // `actual_oldest` that its own recovery pass will cleanly wipe and rewrite on the
                // next loop iteration (`index = remaining_eras - 1`). Durably persist the deferral
                // BEFORE retrying so even a second interruption retains all source eras until the
                // final `0..=end_block` verification passes.
                deferred_consumed_cleanup = true;
                ConsumeMergeState {
                    manifests: manifests.clone(),
                    remaining_eras: remaining_eras as u64,
                    era_db_paths: Some(resolved_era_db_strings.clone()),
                    out_db_path: Some(resolved_out_db_string.clone()),
                    active_retire: owned_retire_path.clone(),
                    deferred_cleanup: true,
                }
                .write(&staging_db)?;
            } else if !deferred_consumed_cleanup {
                if mode == ArchiveMode::Sparse {
                    let disk_view = target.disk_read_view()?;
                    target_archive.verify_native_sparse_coverage_with_headers(
                        actual_oldest,
                        last_manifest.end_block,
                        Some((disk_view, last_manifest.end_block)),
                        Some(&|blk| canonical_header_id(&target, blk)),
                    )?;
                }
                // Only after proving staged DB & archive actually hold every claimed consumed era,
                // safely reclaim any leftover directory matching its exact `era_done.rlp` bytes
                // (reconciling any active owned retirement path FIRST before touching other eras).
                reclaim_verified_consumed_eras(
                    eras,
                    &manifests,
                    remaining_eras..(eras.len() - 1),
                    &mut owned_retire_path,
                    &mut |next_retire| {
                        ConsumeMergeState {
                            manifests: manifests.clone(),
                            remaining_eras: remaining_eras as u64,
                            era_db_paths: Some(resolved_era_db_strings.clone()),
                            out_db_path: Some(resolved_out_db_string.clone()),
                            active_retire: next_retire,
                            deferred_cleanup: false,
                        }
                        .write(&staging_db)
                    },
                )?;
            }
        }

        target.set_pending_backfill_join(
            last_manifest.end_block,
            last_manifest.end_block_hash,
            last_manifest.end_state_root,
        )?;

        for index in (0..remaining_eras).rev() {
            let era = &eras[index];
            let manifest = &manifests[index];
            let first = if index == 0 {
                0
            } else {
                manifest.start_block.saturating_add(1)
            };
            let prev_end_hash = index
                .checked_sub(1)
                .and_then(|p| manifests.get(p))
                .map(|m| m.end_block_hash);

            // On crash recovery after `prepend_verified_era` succeeded but before `ConsumeMergeState`
            // advanced or `era.db` was removed, skip re-importing an already-joined era cleanly.
            let already_joined = target_archive
                .oldest_archived_block()?
                .is_some_and(|oldest| oldest <= manifest.start_block);
            if !already_joined {
                let source = open_store(&era.db)?;
                let copied = async {
                    source.load_initial_state().await?;
                    if resuming {
                        if let Some(prev_hash) = prev_end_hash {
                            let start_hdr = source.get_block_header(manifest.start_block)?;
                            if start_hdr.map(|h| h.hash()) != Some(prev_hash) {
                                return Err(StoreError::Custom(format!(
                                    "era {index} start block {} hash does not match previous era end {prev_hash:#x}",
                                    manifest.start_block
                                )));
                            }
                        }
                        verify_store_durable_endpoint(
                            &source,
                            manifest.end_block,
                            manifest.end_block_hash,
                            manifest.end_state_root,
                        )?;
                        source
                            .verify_history_range_checked(
                                first,
                                manifest.end_block,
                                manifest.end_block_hash,
                                prev_end_hash,
                                Some(0),
                            )
                            .await?;
                        let pre_arch = RocksDbArchiveStore::open_existing(&era.archive)?;
                        pre_arch.verify_block_header_hash(
                            manifest.end_block,
                            manifest.end_block_hash,
                        )?;
                        if mode == ArchiveMode::Sparse {
                            let disk_view = source.disk_read_view()?;
                            pre_arch.verify_native_sparse_coverage_with_headers(
                                manifest.start_block,
                                manifest.end_block,
                                Some((disk_view, manifest.end_block)),
                                Some(&|blk| canonical_header_id(&source, blk)),
                            )?;
                        }
                    }
                    target
                        .import_history_from(&source, first, manifest.end_block)
                        .await
                }
                .await;
                let src_closed = source.shutdown().await;
                drop(source);
                main_entries = main_entries.saturating_add(copied?);
                src_closed?;

                target.flush_code_slab()?;
                target.flush_all_cfs()?;

                let source_archive = RocksDbArchiveStore::open_existing(&era.archive)?;
                let next_pivot = if index == 0 {
                    None
                } else {
                    let prev_hash = prev_end_hash.ok_or_else(|| {
                        StoreError::Custom(
                            "missing previous era end hash for intermediate pivot".to_string(),
                        )
                    })?;
                    Some(crate::store::ArchivePivotBase {
                        block_number: manifest.start_block,
                        block_hash: prev_hash,
                        state_root: manifest.start_state_root,
                    })
                };
                let joined = target_archive.prepend_verified_era(
                    &source_archive,
                    manifest.end_state_root,
                    manifest.end_block_hash,
                    manifest.end_state_root,
                    next_pivot,
                )?;
                archive_entries = archive_entries.saturating_add(joined);
                drop(source_archive);
            }

            // Durably record progress BEFORE removing the consumed source directory so an
            // interruption at any point can safely resume from `<out.db>.merging`.
            remaining_eras = index;
            ConsumeMergeState {
                manifests: manifests.clone(),
                remaining_eras: remaining_eras as u64,
                era_db_paths: Some(resolved_era_db_strings.clone()),
                out_db_path: Some(resolved_out_db_string.clone()),
                active_retire: owned_retire_path.clone(),
                deferred_cleanup: deferred_consumed_cleanup,
            }
            .write(&staging_db)?;

            if !deferred_consumed_cleanup {
                let cur_owned = owned_retire_path.clone();
                let mut record_retire =
                    |next_retire: Option<ActiveRetireRecord>| -> Result<(), StoreError> {
                        owned_retire_path = next_retire.clone();
                        ConsumeMergeState {
                            manifests: manifests.clone(),
                            remaining_eras: remaining_eras as u64,
                            era_db_paths: Some(resolved_era_db_strings.clone()),
                            out_db_path: Some(resolved_out_db_string.clone()),
                            active_retire: next_retire,
                            deferred_cleanup: false,
                        }
                        .write(&staging_db)
                    };
                remove_verified_consumed_era_dir(
                    era,
                    manifest,
                    cur_owned.as_ref(),
                    &mut record_retire,
                )?;
            }
        }

        if mode == ArchiveMode::Sparse {
            let disk_view = target.disk_read_view()?;
            target_archive.verify_native_sparse_coverage_with_headers(
                0,
                last_manifest.end_block,
                Some((disk_view, last_manifest.end_block)),
                Some(&|blk| canonical_header_id(&target, blk)),
            )?;
        }
        if deferred_consumed_cleanup {
            reclaim_verified_consumed_eras(
                eras,
                &manifests,
                0..(eras.len() - 1),
                &mut owned_retire_path,
                &mut |next_retire| {
                    ConsumeMergeState {
                        manifests: manifests.clone(),
                        remaining_eras: 0,
                        era_db_paths: Some(resolved_era_db_strings.clone()),
                        out_db_path: Some(resolved_out_db_string.clone()),
                        active_retire: next_retire,
                        deferred_cleanup: true,
                    }
                    .write(&staging_db)
                },
            )?;
            deferred_consumed_cleanup = false;
            ConsumeMergeState {
                manifests: manifests.clone(),
                remaining_eras: 0,
                era_db_paths: Some(resolved_era_db_strings.clone()),
                out_db_path: Some(resolved_out_db_string.clone()),
                active_retire: owned_retire_path.clone(),
                deferred_cleanup: false,
            }
            .write(&staging_db)?;
        }
        if let Some(ref stale) = owned_retire_path {
            return Err(StoreError::Custom(format!(
                "refusing to finalize consume merge while retirement path {} remains unreconciled",
                stale.path
            )));
        }
        target.publish_backfill_history_bounds(0, 0).await?;
        target.flush_all_cfs()?;
        target_archive.clear_pending_earliest_floor()?;
        target.clear_pending_backfill_join()?;
        Ok::<(), StoreError>(())
    }
    .await;
    let closed = target.shutdown().await;
    drop(target);
    drop(target_archive);
    run_consume?;
    closed?;

    // Keep `consume_merge_state.rlp` intact until AFTER `staging_db -> out.db` is durably
    // published and parent-synced so a crash right before OR right after rename remains 100%
    // resumable via the same command!
    std::fs::rename(&staging_db, &out.db).map_err(|error| {
        StoreError::Custom(format!(
            "failed to publish merged datadir {} -> {}: {error}",
            staging_db.display(),
            out.db.display()
        ))
    })?;
    sync_parent_dir(&out.db)?;
    let published_state = out.db.join(CONSUME_MERGE_STATE_FILE);
    if published_state.exists() {
        std::fs::remove_file(&published_state).map_err(|e| io_error(&published_state, e))?;
        sync_parent_dir(&published_state)?;
    }

    Ok(MergeReport {
        lowest_block: 0,
        highest_block: last_manifest.end_block,
        eras_merged: eras.len(),
        archive_entries_merged: archive_entries,
        main_entries_merged: main_entries,
    })
}

/// Writes a checkpoint's files as their entries come, in ascending key order: one file each
/// for its accounts, storage slots and codes.
struct CheckpointWriter {
    dir: PathBuf,
    state: StateFiles,
    codes: SstOutput,
}

impl CheckpointWriter {
    /// Starts a checkpoint in `dir`, removing the files of one already there.
    fn create(dir: &Path) -> Result<Self, StoreError> {
        clear_checkpoint_dir(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            state: StateFiles::new(dir.join(ACCOUNTS_FILE), dir.join(STORAGES_FILE)),
            codes: SstOutput::new(dir.join(CODES_FILE)),
        })
    }

    fn put_account(&mut self, hashed_address: H256, value: &[u8]) -> Result<(), StoreError> {
        self.state.put_account(hashed_address, value)
    }

    fn put_slot(
        &mut self,
        hashed_address: H256,
        hashed_slot: H256,
        value: &[u8],
    ) -> Result<(), StoreError> {
        self.state.put_slot(hashed_address, hashed_slot, value)
    }

    fn put_code(&mut self, code_hash: H256, bytecode: &[u8]) -> Result<(), StoreError> {
        self.codes.put(code_hash.as_bytes(), bytecode)
    }

    /// Finishes the files and writes the manifest, of `header`'s state, last: a checkpoint
    /// without one is incomplete.
    fn finish(self, header: BlockHeader) -> Result<CheckpointManifest, StoreError> {
        let (account_count, storage_count) = self.state.finish()?;
        let code_count = self.codes.finish()?;
        write_manifest(&self.dir, header, account_count, storage_count, code_count)
    }
}

/// The accounts and storage slots files of a checkpoint, or of one shard of one, written as
/// their entries come, in ascending key order.
struct StateFiles {
    accounts: SstOutput,
    storages: SstOutput,
}

impl StateFiles {
    fn new(accounts: PathBuf, storages: PathBuf) -> Self {
        Self {
            accounts: SstOutput::new(accounts),
            storages: SstOutput::new(storages),
        }
    }

    fn put_account(&mut self, hashed_address: H256, value: &[u8]) -> Result<(), StoreError> {
        self.accounts.put(hashed_address.as_bytes(), value)
    }

    fn put_slot(
        &mut self,
        hashed_address: H256,
        hashed_slot: H256,
        value: &[u8],
    ) -> Result<(), StoreError> {
        let mut key = [0u8; 64];
        key[..32].copy_from_slice(hashed_address.as_bytes());
        key[32..].copy_from_slice(hashed_slot.as_bytes());
        self.storages.put(&key, value)
    }

    /// Finishes both files, and returns how many accounts and slots they hold.
    fn finish(self) -> Result<(u64, u64), StoreError> {
        Ok((self.accounts.finish()?, self.storages.finish()?))
    }
}

/// The name of the file of column family `cf` (accounts, storages or codes) that holds the
/// entries whose key starts with `nibble`, in a checkpoint written in shards.
fn shard_file_name(cf: &str, nibble: u8) -> String {
    format!("{cf}_{nibble:x}.sst")
}

/// The names of every file a checkpoint can hold, in either layout, the manifest first.
fn checkpoint_file_names() -> Vec<String> {
    let mut names: Vec<String> = [MANIFEST_FILE, ACCOUNTS_FILE, STORAGES_FILE, CODES_FILE]
        .into_iter()
        .map(String::from)
        .collect();
    for cf in [ACCOUNTS_CF, STORAGES_CF, CODES_CF] {
        names.extend((0..16u8).map(|nibble| shard_file_name(cf, nibble)));
    }
    names
}

/// Makes `dir` hold no checkpoint, creating it when it is missing: its manifest is removed
/// first, so a removal that stops midway leaves an incomplete checkpoint, then its files of
/// either layout, so a checkpoint written there never mixes with an older one.
fn clear_checkpoint_dir(dir: &Path) -> Result<(), StoreError> {
    std::fs::create_dir_all(dir).map_err(|error| io_error(dir, error))?;
    for name in checkpoint_file_names() {
        let path = dir.join(name);
        if path.exists() {
            std::fs::remove_file(&path).map_err(|error| io_error(&path, error))?;
        }
    }
    Ok(())
}

/// Writes the manifest of a checkpoint of `header`'s state in `dir`, whose files are written
/// and hold the counts given: the last thing a checkpoint gets, since one without it is
/// incomplete.
fn write_manifest(
    dir: &Path,
    header: BlockHeader,
    account_count: u64,
    storage_count: u64,
    code_count: u64,
) -> Result<CheckpointManifest, StoreError> {
    let manifest = CheckpointManifest {
        block_number: header.number,
        block_hash: header.hash(),
        state_root: header.state_root,
        account_count,
        storage_count,
        code_count,
        header,
    };
    write_durably(dir, MANIFEST_FILE, &manifest.to_rlp())?;
    Ok(manifest)
}

static SCRATCH_READER_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One SST file, created at its first entry: a file with no entries cannot be written.
struct SstOutput {
    path: PathBuf,
    writer: Option<SstFileWriter<'static>>,
    entries: u64,
}

impl SstOutput {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            writer: None,
            entries: 0,
        }
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        if self.writer.is_none() {
            let writer = SstFileWriter::create(&SST_OPTIONS);
            writer.open(&self.path).map_err(rocksdb_error)?;
            self.writer = Some(writer);
        }
        let Some(writer) = self.writer.as_mut() else {
            return Err(StoreError::Custom(format!(
                "{} is not open",
                self.path.display()
            )));
        };
        writer.put(key, value).map_err(rocksdb_error)?;
        self.entries += 1;
        Ok(())
    }

    /// Finishes the file and returns how many entries it holds.
    fn finish(mut self) -> Result<u64, StoreError> {
        if let Some(mut writer) = self.writer.take() {
            writer.finish().map_err(rocksdb_error)?;
        }
        Ok(self.entries)
    }
}

/// A checkpoint read back: its files ingested, in key order, into a scratch database inside
/// its directory, which is removed when the reader is dropped.
pub struct CheckpointReader {
    db: Option<DB>,
    scratch: PathBuf,
    manifest: CheckpointManifest,
}

impl CheckpointReader {
    /// Opens the checkpoint in `dir` with an isolated per-reader scratch directory so concurrent
    /// readers of the same immutable checkpoint directory never collide.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        let manifest = CheckpointManifest::read(dir)?;
        let seq = SCRATCH_READER_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let scratch = dir.join(format!("{SCRATCH_DIR}.{}.{seq}", std::process::id()));
        if scratch.exists() {
            std::fs::remove_dir_all(&scratch).map_err(|error| io_error(&scratch, error))?;
        }
        let mut options = Options::default();
        options.create_if_missing(true);
        options.create_missing_column_families(true);
        let column_families = [ACCOUNTS_CF, STORAGES_CF, CODES_CF]
            .map(|name| ColumnFamilyDescriptor::new(name, Options::default()));
        let db =
            DB::open_cf_descriptors(&options, &scratch, column_families).map_err(rocksdb_error)?;
        // Copied in, so the checkpoint's own files stay as they are.
        let ingest = IngestExternalFileOptions::default();
        for (name, file) in [
            (ACCOUNTS_CF, ACCOUNTS_FILE),
            (STORAGES_CF, STORAGES_FILE),
            (CODES_CF, CODES_FILE),
        ] {
            let paths = checkpoint_files_of(dir, name, file)?;
            if paths.is_empty() {
                continue;
            }
            let handle = db
                .cf_handle(name)
                .ok_or_else(|| StoreError::Custom(format!("no column family {name}")))?;
            // A shard's keys all start with its nibble: the files hold ranges that do not
            // overlap, and go in at once.
            db.ingest_external_file_cf_opts(handle, &ingest, paths)
                .map_err(rocksdb_error)?;
        }
        Ok(Self {
            db: Some(db),
            scratch,
            manifest,
        })
    }

    pub fn manifest(&self) -> &CheckpointManifest {
        &self.manifest
    }

    /// The entries of column family `name` from `lower` up to, not including, `upper`, in key
    /// order. Each is read once, so none is kept in the cache, and the files are read ahead.
    fn entries(
        &self,
        name: &'static str,
        lower: Option<Vec<u8>>,
        upper: Option<Vec<u8>>,
    ) -> Result<impl Iterator<Item = PrefixResult> + Send + '_, StoreError> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| StoreError::Custom("the checkpoint is closed".to_string()))?;
        let handle = db
            .cf_handle(name)
            .ok_or_else(|| StoreError::Custom(format!("no column family {name}")))?;
        let mut options = ReadOptions::default();
        options.fill_cache(false);
        options.set_readahead_size(CHECKPOINT_READAHEAD);
        if let Some(lower) = lower {
            options.set_iterate_lower_bound(lower);
        }
        if let Some(upper) = upper {
            options.set_iterate_upper_bound(upper);
        }
        Ok(db
            .iterator_cf_opt(handle, options, IteratorMode::Start)
            .map(|entry| entry.map_err(rocksdb_error)))
    }

    /// Accounts by hashed address, in order.
    pub fn accounts(
        &self,
    ) -> Result<
        impl Iterator<Item = Result<(H256, AccountState), StoreError>> + Send + '_,
        StoreError,
    > {
        Ok(self.entries(ACCOUNTS_CF, None, None)?.map(decode_account))
    }

    /// The accounts whose hashed address starts with `nibble`, by hashed address, in order.
    pub fn accounts_in_nibble(
        &self,
        nibble: u8,
    ) -> Result<
        impl Iterator<Item = Result<(H256, AccountState), StoreError>> + Send + '_,
        StoreError,
    > {
        let (lower, upper) = nibble_bounds(nibble)?;
        Ok(self
            .entries(ACCOUNTS_CF, Some(lower), upper)?
            .map(decode_account))
    }

    /// Storage slots by hashed address and hashed slot, in order.
    pub fn storages(
        &self,
    ) -> Result<impl Iterator<Item = Result<(H256, H256, U256), StoreError>> + Send + '_, StoreError>
    {
        Ok(self.entries(STORAGES_CF, None, None)?.map(decode_slot))
    }

    /// The storage slots of the accounts whose hashed address starts with `nibble`, by hashed
    /// address and hashed slot, in order.
    pub fn storages_in_nibble(
        &self,
        nibble: u8,
    ) -> Result<impl Iterator<Item = Result<(H256, H256, U256), StoreError>> + Send + '_, StoreError>
    {
        let (lower, upper) = nibble_bounds(nibble)?;
        Ok(self
            .entries(STORAGES_CF, Some(lower), upper)?
            .map(decode_slot))
    }

    /// The storage slots of one specific account (`account_hash`), sought directly in O(log N)
    /// using RocksDB key bounds `[account_hash || 0..0, next_prefix(account_hash))`.
    pub fn storages_for_account(
        &self,
        account_hash: H256,
    ) -> Result<impl Iterator<Item = Result<(H256, H256, U256), StoreError>> + Send + '_, StoreError>
    {
        let mut lower = vec![0u8; 64];
        lower[..32].copy_from_slice(account_hash.as_bytes());
        let mut upper_bytes = account_hash.0;
        let mut carried = false;
        for byte in upper_bytes.iter_mut().rev() {
            if let Some(inc) = byte.checked_add(1) {
                *byte = inc;
                carried = true;
                break;
            }
            *byte = 0;
        }
        let upper = carried.then(|| {
            let mut u = vec![0u8; 64];
            u[..32].copy_from_slice(&upper_bytes);
            u
        });
        Ok(self
            .entries(STORAGES_CF, Some(lower), upper)?
            .map(decode_slot))
    }

    /// Codes by hash, in order.
    pub fn codes(
        &self,
    ) -> Result<impl Iterator<Item = Result<(H256, Bytes), StoreError>> + Send + '_, StoreError>
    {
        Ok(self.entries(CODES_CF, None, None)?.map(decode_code))
    }

    /// The codes whose hash starts with `nibble`, by hash, in order.
    pub fn codes_in_nibble(
        &self,
        nibble: u8,
    ) -> Result<impl Iterator<Item = Result<(H256, Bytes), StoreError>> + Send + '_, StoreError>
    {
        let (lower, upper) = nibble_bounds(nibble)?;
        Ok(self.entries(CODES_CF, Some(lower), upper)?.map(decode_code))
    }
}

/// The files of `dir`'s checkpoint that hold column family `cf`: `file` alone, as a checkpoint
/// written whole has it, or those of its shards that hold any entry, as one written in shards
/// has them (see [`shard_file_name`]); none when it holds no entry. A checkpoint holding
/// files of both layouts for one column family is refused: one of them is left over from
/// another checkpoint.
fn checkpoint_files_of(dir: &Path, cf: &str, file: &str) -> Result<Vec<PathBuf>, StoreError> {
    let whole = dir.join(file);
    let shards: Vec<PathBuf> = (0..16u8)
        .map(|nibble| dir.join(shard_file_name(cf, nibble)))
        .filter(|path| path.exists())
        .collect();
    match (whole.exists(), shards.is_empty()) {
        (true, false) => Err(StoreError::Custom(format!(
            "the checkpoint in {} holds both {file} and shards of {cf}",
            dir.display()
        ))),
        (true, true) => Ok(vec![whole]),
        (false, _) => Ok(shards),
    }
}

impl Drop for CheckpointReader {
    fn drop(&mut self) {
        drop(self.db.take());
        let _ = std::fs::remove_dir_all(&self.scratch);
    }
}

/// Bytes a checkpoint's files are read ahead by as their entries are read in order.
const CHECKPOINT_READAHEAD: usize = 4 * 1024 * 1024;

/// The keys of the checkpoint entries of the accounts whose hashed address starts with
/// `nibble`: from its first byte on, up to, not including, the next nibble's first byte, the
/// last nibble's up to the end.
fn nibble_bounds(nibble: u8) -> Result<(Vec<u8>, Option<Vec<u8>>), StoreError> {
    if nibble > 0x0f {
        return Err(StoreError::Custom(format!("{nibble} is not a nibble")));
    }
    let upper = (nibble < 0x0f).then(|| vec![(nibble + 1) << 4]);
    Ok((vec![nibble << 4], upper))
}

/// A checkpoint account entry as its hashed address and state.
fn decode_account(entry: PrefixResult) -> Result<(H256, AccountState), StoreError> {
    let (key, value) = entry?;
    let hashed_address = hash_key(&key)?;
    Ok((hashed_address, AccountState::decode(&value)?))
}

/// A checkpoint code entry as its hash and bytecode.
fn decode_code(entry: PrefixResult) -> Result<(H256, Bytes), StoreError> {
    let (key, value) = entry?;
    Ok((hash_key(&key)?, Bytes::from(value.into_vec())))
}

/// A checkpoint slot entry as its hashed address, hashed slot and value.
fn decode_slot(entry: PrefixResult) -> Result<(H256, H256, U256), StoreError> {
    let (key, value) = entry?;
    let (Some(address), Some(slot)) = (key.get(..32), key.get(32..)) else {
        return Err(StoreError::Custom(format!(
            "checkpoint slot key of {} bytes",
            key.len()
        )));
    };
    Ok((hash_key(address)?, hash_key(slot)?, U256::decode(&value)?))
}

/// A 32-byte key as a hash.
fn hash_key(key: &[u8]) -> Result<H256, StoreError> {
    if key.len() != 32 {
        return Err(StoreError::Custom(format!(
            "checkpoint key of {} bytes where a hash belongs",
            key.len()
        )));
    }
    Ok(H256::from_slice(key))
}

fn rocksdb_error(error: rocksdb::Error) -> StoreError {
    StoreError::Custom(format!("checkpoint files: {error}"))
}

fn io_error(path: &Path, error: std::io::Error) -> StoreError {
    StoreError::Custom(format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;
    use crate::view::{account_leaf_key, hashed_storage_leaf_key};
    use ethrex_common::utils::keccak;

    /// Hashes spread over the key space, the extremes included.
    fn hashes(count: u64) -> Vec<H256> {
        let mut hashes: Vec<H256> = (0..count)
            .map(|index| keccak(index.to_be_bytes()))
            .collect();
        hashes.extend([
            H256::zero(),
            H256::repeat_byte(0xff),
            H256::from_low_u64_be(1),
            H256::from_low_u64_be(0x10),
        ]);
        hashes
    }

    /// An account's flat key SHALL decode back to its hashed address, and flat keys SHALL order
    /// as their hashed addresses do; anything else SHALL not decode.
    #[test]
    fn account_flat_keys_decode_back_and_keep_the_order() {
        let hashes = hashes(64);
        for a in &hashes {
            let key = account_leaf_key(*a);
            assert_eq!(key.len(), ACCOUNT_LEAF_KEY_LEN);
            assert_eq!(decode_account_leaf_key(&key), Some(*a));
            for b in &hashes {
                assert_eq!(key.cmp(&account_leaf_key(*b)), a.cmp(b), "{a:#x} {b:#x}");
            }
        }
        let key = account_leaf_key(hashes[0]);
        assert_eq!(decode_account_leaf_key(&key[..64]), None);
        let mut flag = key.clone();
        flag[64] = 0;
        assert_eq!(decode_account_leaf_key(&flag), None);
        let mut nibble = key;
        nibble[3] = 0x10;
        assert_eq!(decode_account_leaf_key(&nibble), None);
        assert_eq!(
            decode_account_leaf_key(&hashed_storage_leaf_key(hashes[0], hashes[1])),
            None
        );
    }

    /// A slot's flat key SHALL decode back to its hashed address and hashed slot, and flat keys
    /// SHALL order as those pairs do; anything else SHALL not decode.
    #[test]
    fn storage_flat_keys_decode_back_and_keep_the_order() {
        let hashes = hashes(12);
        let pairs: Vec<(H256, H256)> = hashes
            .iter()
            .flat_map(|address| hashes.iter().map(move |slot| (*address, *slot)))
            .collect();
        for (address, slot) in &pairs {
            let key = hashed_storage_leaf_key(*address, *slot);
            assert_eq!(key.len(), STORAGE_LEAF_KEY_LEN);
            assert_eq!(decode_storage_leaf_key(&key), Some((*address, *slot)));
            for other in &pairs {
                assert_eq!(
                    key.cmp(&hashed_storage_leaf_key(other.0, other.1)),
                    (*address, *slot).cmp(other),
                    "{address:#x}/{slot:#x} against {:#x}/{:#x}",
                    other.0,
                    other.1
                );
            }
        }
        let key = hashed_storage_leaf_key(hashes[0], hashes[1]);
        assert_eq!(decode_storage_leaf_key(&key[..130]), None);
        let mut separator = key.clone();
        separator[ACCOUNT_LEAF_KEY_LEN] = LEAF_FLAG;
        assert_eq!(decode_storage_leaf_key(&separator), None);
        let mut nibble = key;
        nibble[100] = PREFIX_SEPARATOR;
        assert_eq!(decode_storage_leaf_key(&nibble), None);
        assert_eq!(decode_storage_leaf_key(&account_leaf_key(hashes[0])), None);
    }

    /// The key a history scan seeks to past one key's entries SHALL be the prefix with its
    /// last byte below `0xFF` raised by one and the bytes after it dropped: above every key
    /// that starts with the prefix, and at or below every greater key that does not. An empty
    /// prefix, or one of `0xFF` bytes only, SHALL have none.
    #[test]
    fn next_prefix_is_above_every_key_with_the_prefix() {
        let mut out = Vec::new();
        let cases: [(&[u8], Option<&[u8]>); 6] = [
            (&[0x01, 0x02][..], Some(&[0x01, 0x03][..])),
            (&[0x01, 0xff][..], Some(&[0x02][..])),
            (&[0x0f, 0x10, 0xff][..], Some(&[0x0f, 0x11][..])),
            (&[0xfe, 0xff, 0xff][..], Some(&[0xff][..])),
            (&[0xff, 0xff][..], None),
            (&[0u8; 0][..], None),
        ];
        for (prefix, expected) in cases {
            let found = next_prefix_into(prefix, &mut out);
            assert_eq!(found.then(|| out.clone()), expected.map(<[u8]>::to_vec));
        }

        // A layout 1 identity: an on-disk key and the separator.
        let identity = [0x03, 0x07, 0x10, 0xff];
        assert!(next_prefix_into(&identity, &mut out));
        for tail in [&[0x00][..], &[0xff, 0xff, 0xff, 0xff]] {
            assert!([&identity[..], tail].concat() < out);
        }
        assert!([0x03, 0x07, 0x11, 0x00].as_slice() >= out.as_slice());
        assert!([0x03, 0x08].as_slice() >= out.as_slice());
    }

    /// Every flat key, and every flat history key in either layout, SHALL fall in exactly one
    /// shard's range: that of its hashed address's first nibble.
    #[test]
    fn flat_shards_split_every_key_by_its_first_nibble() {
        let in_range = |key: &[u8], (start, end): (Vec<u8>, Option<Vec<u8>>)| {
            key >= start.as_slice() && end.is_none_or(|end| key < end.as_slice())
        };
        for hash in hashes(64) {
            let slot = keccak(hash.as_bytes());
            let account = account_leaf_key(hash);
            let storage = hashed_storage_leaf_key(hash, slot);
            let mut keys: Vec<(Vec<u8>, Option<HistorySchema>)> =
                vec![(account.clone(), None), (storage.clone(), None)];
            for schema in [HistorySchema::V1, HistorySchema::V2] {
                for (cf, on_disk_key) in [
                    (HistoryCf::AccountFlat, &account),
                    (HistoryCf::StorageFlat, &storage),
                ] {
                    for block in [0, 7, u64::from(u32::MAX)] {
                        let key = schema
                            .encode_key(cf, on_disk_key, block)
                            .expect("encode a history key");
                        keys.push((key, Some(schema)));
                    }
                }
            }
            for (key, schema) in keys {
                let holding: Vec<u8> = (0..16u8)
                    .filter(|nibble| {
                        let range = match schema {
                            None => flat_table_shard(*nibble),
                            Some(schema) => flat_history_shard(schema, *nibble),
                        };
                        in_range(key.as_slice(), range)
                    })
                    .collect();
                assert_eq!(holding, vec![hash.0[0] >> 4], "{hash:#x} {schema:?}");
            }
        }
    }

    #[test]
    fn consume_merge_state_legacy_and_current_roundtrip() {
        let m = EraDoneManifest {
            start_block: 0,
            start_state_root: H256::from_low_u64_be(1),
            end_block: 10,
            end_block_hash: H256::from_low_u64_be(2),
            end_state_root: H256::from_low_u64_be(3),
            archive_mode: 2,
            trie_checkpoint_stride: 4096,
        };
        let encoded_manifests = vec![m.to_rlp()];

        // Legacy 2-field journal conservatively enables deferred_cleanup and clears active_retire.
        let mut legacy2 = Vec::new();
        Encoder::new(&mut legacy2)
            .encode_field(&1u64)
            .encode_field(&encoded_manifests)
            .finish();
        let d2 = ConsumeMergeState::from_rlp(&legacy2).expect("decode legacy 2-field");
        assert!(d2.deferred_cleanup);
        assert!(d2.active_retire.is_none());

        // Legacy 4-field journal also conservatively preserves deferred_cleanup = true.
        let mut legacy4 = Vec::new();
        Encoder::new(&mut legacy4)
            .encode_field(&1u64)
            .encode_field(&encoded_manifests)
            .encode_field(&vec![b"/tmp/era-0".to_vec()])
            .encode_field(&b"/tmp/out".to_vec())
            .finish();
        let d4 = ConsumeMergeState::from_rlp(&legacy4).expect("decode legacy 4-field");
        assert!(d4.deferred_cleanup);
        assert!(d4.active_retire.is_none());
        assert_eq!(d4.out_db_path.as_deref(), Some("/tmp/out"));

        // Legacy 6-field journal with empty retirement path preserves deferred_cleanup safely.
        let mut legacy6_empty = Vec::new();
        Encoder::new(&mut legacy6_empty)
            .encode_field(&1u64)
            .encode_field(&encoded_manifests)
            .encode_field(&vec![b"/tmp/era-0".to_vec()])
            .encode_field(&b"/tmp/out".to_vec())
            .encode_field(&Vec::<u8>::new())
            .encode_field(&1u8)
            .finish();
        let d6 = ConsumeMergeState::from_rlp(&legacy6_empty).expect("decode legacy 6-field empty");
        assert!(d6.deferred_cleanup);
        assert!(d6.active_retire.is_none());

        // Legacy 6-field journal with non-empty retirement path lacks (dev, ino) and fails closed.
        let mut legacy6_active = Vec::new();
        Encoder::new(&mut legacy6_active)
            .encode_field(&1u64)
            .encode_field(&encoded_manifests)
            .encode_field(&vec![b"/tmp/era-0".to_vec()])
            .encode_field(&b"/tmp/out".to_vec())
            .encode_field(&b"/tmp/era-0.deleting-1234".to_vec())
            .encode_field(&0u8)
            .finish();
        let err6 = ConsumeMergeState::from_rlp(&legacy6_active)
            .expect_err("legacy 6-field non-empty retire must fail closed");
        assert!(
            err6.to_string().contains("without directory identity"),
            "{err6}"
        );

        // Current 8-field journal round-trips exact ActiveRetireRecord and deferred_cleanup=false.
        let current = ConsumeMergeState {
            manifests: vec![m],
            remaining_eras: 0,
            era_db_paths: Some(vec!["/tmp/era-0".to_string()]),
            out_db_path: Some("/tmp/out".to_string()),
            active_retire: Some(ActiveRetireRecord {
                path: "/tmp/era-0.deleting-1234".to_string(),
                dev: 42,
                ino: 9999,
            }),
            deferred_cleanup: false,
        };
        let rt = ConsumeMergeState::from_rlp(&current.to_rlp()).expect("decode current 8-field");
        assert!(!rt.deferred_cleanup);
        assert_eq!(rt.active_retire, current.active_retire);
    }

    /// A file SHALL be replaced whole: one opened before still reads as it was, a write that
    /// was interrupted before does not get in the way, and one that fails leaves the file alone.
    #[test]
    fn write_durably_replaces_a_file_whole() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("new");
        let path = dir.join("state");
        let temp = dir.join("state.tmp");
        write_durably(&dir, "state", b"the first contents").expect("a new file");
        assert_eq!(std::fs::read(&path).expect("read"), b"the first contents");

        let mut before = File::open(&path).expect("open");
        std::fs::write(&temp, b"left by an interrupted write, and longer").expect("write");
        write_durably(&dir, "state", b"second").expect("overwrite");
        assert_eq!(std::fs::read(&path).expect("read"), b"second");
        let mut contents = Vec::new();
        before.read_to_end(&mut contents).expect("read");
        assert_eq!(contents, b"the first contents");
        assert!(!temp.exists());

        std::fs::create_dir(&temp).expect("nowhere to write");
        write_durably(&dir, "state", b"third").expect_err("no temporary file");
        assert_eq!(std::fs::read(&path).expect("read"), b"second");
    }

    #[test]
    fn remove_verified_consumed_era_dir_enforces_identity_and_clears_absent_owner() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manifest = EraDoneManifest {
            start_block: 0,
            start_state_root: H256::from_low_u64_be(11),
            end_block: 20,
            end_block_hash: H256::from_low_u64_be(22),
            end_state_root: H256::from_low_u64_be(33),
            archive_mode: 2,
            trie_checkpoint_stride: 4096,
        };
        let era_db = tmp.path().join("era-0");
        std::fs::create_dir_all(&era_db).expect("mkdir era-0");
        std::fs::write(era_db.join(ERA_DONE_FILE), manifest.to_rlp()).expect("write manifest");
        let era = EraDirs::of_datadir(&era_db);
        let retired = consumed_era_retire_dir(&era.db, &manifest);
        let retired_str = resolve_path_with_existing_ancestor(&retired)
            .expect("resolve")
            .to_str()
            .expect("utf8")
            .to_owned();
        let (era_dev, era_ino) = dir_identity(&std::fs::symlink_metadata(&era_db).expect("meta"));

        // 1. If both era.db and retired exist (e.g., crash before rename + unrelated dir placed
        //    at retired), fail closed even when owned_retire matches.
        std::fs::create_dir_all(&retired).expect("mkdir unrelated retired");
        let unrelated_file = retired.join("keep.txt");
        std::fs::write(&unrelated_file, b"important").expect("write keep");
        let owned = ActiveRetireRecord {
            path: retired_str.clone(),
            dev: era_dev,
            ino: era_ino,
        };
        let mut recorded: Vec<Option<ActiveRetireRecord>> = Vec::new();
        let err = remove_verified_consumed_era_dir(&era, &manifest, Some(&owned), &mut |r| {
            recorded.push(r);
            Ok(())
        })
        .expect_err("must fail closed when both era.db and retired exist");
        assert!(err.to_string().contains("ambiguous ownership"), "{err}");
        assert!(unrelated_file.exists(), "unrelated dir must remain intact");

        // 2. Even if era.db is removed, a mismatched directory identity on Unix must fail closed.
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(&era_db).expect("rm era-0");
            let err = remove_verified_consumed_era_dir(&era, &manifest, Some(&owned), &mut |r| {
                recorded.push(r);
                Ok(())
            })
            .expect_err("must fail closed on (dev, ino) mismatch");
            assert!(
                err.to_string().contains("directory identity"),
                "unexpected error: {err}"
            );
            assert!(unrelated_file.exists(), "unrelated dir must remain intact");
        }

        // 3. Source-only recovery with a restored directory carrying the same manifest but a
        //    different (dev, ino) than the active retirement record must fail closed.
        #[cfg(unix)]
        {
            std::fs::remove_dir_all(&retired).expect("rm retired");
            let restored_era = tmp.path().join("era-0");
            std::fs::create_dir_all(&restored_era).expect("mkdir restored");
            std::fs::write(restored_era.join(ERA_DONE_FILE), manifest.to_rlp())
                .expect("write manifest");
            let (restored_dev, restored_ino) =
                dir_identity(&std::fs::symlink_metadata(&restored_era).expect("restored meta"));
            let fake_owned = ActiveRetireRecord {
                path: retired_str.clone(),
                dev: restored_dev,
                ino: restored_ino.wrapping_add(1),
            };
            let err =
                remove_verified_consumed_era_dir(&era, &manifest, Some(&fake_owned), &mut |r| {
                    recorded.push(r);
                    Ok(())
                })
                .expect_err("must fail closed when source-only dir identity differs from owner");
            assert!(
                err.to_string()
                    .contains("does not match active retirement record"),
                "unexpected error: {err}"
            );
            assert!(restored_era.exists(), "restored era dir must remain intact");
            // Matching-owner retry MUST still call record_retire(Some(...)) before rename; if that
            // journal write fails, source stays in place and retired path stays absent.
            let matching_owned = ActiveRetireRecord {
                path: retired_str.clone(),
                dev: restored_dev,
                ino: restored_ino,
            };
            let err = remove_verified_consumed_era_dir(
                &era,
                &manifest,
                Some(&matching_owned),
                &mut |_| {
                    Err(StoreError::Custom(
                        "injected journal write failure".to_string(),
                    ))
                },
            )
            .expect_err("matching-owner retry must persist journal before rename");
            assert!(
                err.to_string().contains("injected journal write failure"),
                "unexpected error: {err}"
            );
            assert!(
                restored_era.exists(),
                "source must remain in place when journal write fails"
            );
            assert!(
                !retired.exists(),
                "retired path must remain absent when journal write fails"
            );
            std::fs::remove_dir_all(&restored_era).expect("rm restored");
        }

        // 4. Reclaim reconciles the active owner (era 1, absent) BEFORE retiring era 0, so era 1's
        //    parent sync + ownership clear is never overwritten or skipped.
        let _ = std::fs::remove_dir_all(&retired);
        let _ = std::fs::remove_dir_all(&era_db);
        std::fs::create_dir_all(&era_db).expect("mkdir era-0 again");
        std::fs::write(era_db.join(ERA_DONE_FILE), manifest.to_rlp()).expect("write manifest 0");
        let manifest1 = EraDoneManifest {
            start_block: 20,
            start_state_root: H256::from_low_u64_be(33),
            end_block: 30,
            end_block_hash: H256::from_low_u64_be(44),
            end_state_root: H256::from_low_u64_be(55),
            archive_mode: 2,
            trie_checkpoint_stride: 4096,
        };
        let era1_db = tmp.path().join("era-1");
        let era1 = EraDirs::of_datadir(&era1_db);
        let retired1 = consumed_era_retire_dir(&era1.db, &manifest1);
        let retired1_str = resolve_path_with_existing_ancestor(&retired1)
            .expect("resolve 1")
            .to_str()
            .expect("utf8")
            .to_owned();
        let mut owned_state = Some(ActiveRetireRecord {
            path: retired1_str,
            dev: 1,
            ino: 2,
        });
        recorded.clear();
        reclaim_verified_consumed_eras(
            &[era, era1],
            &[manifest, manifest1],
            0..2,
            &mut owned_state,
            &mut |next| {
                recorded.push(next);
                Ok(())
            },
        )
        .expect("reclaim must reconcile absent owner first then retire era-0");
        assert!(owned_state.is_none());
        assert!(!era_db.exists());
        // First journal write MUST clear era-1's owner (`None`) BEFORE recording era-0's retire!
        assert_eq!(recorded.len(), 3, "expected [None, Some(era0), None]");
        assert!(recorded[0].is_none());
        assert!(recorded[1].as_ref().is_some_and(|r| r.path == retired_str));
        assert!(recorded[2].is_none());
    }
}
