//! Build new databases from the authenticated records of an archive.
use super::{bad, printable, state::ArchiveState};
use crate::{open, timed};
use anyhow::{Context, Result, anyhow, ensure};
use ethrex_common::{
    H256,
    constants::EMPTY_KECCAK_HASH,
    types::{BlockHeader, Code, Genesis},
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_storage::{
    ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME, EngineType, STORAGE_META_FILENAME, Store,
    StoreConfig,
    error::StoreError,
    offline_import::{HeaderRecord, HistoryArchive},
    store::BackfilledBlock,
};
use ethrexdb::PosixFileStore;
use rayon::prelude::*;
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path, sync::Arc};

/// Headers written at once, and batches waiting to be written.
const HEADERS: usize = 20_000;
const QUEUED_BATCHES: usize = 4;
/// Blocks checked and written at once.
const BLOCKS: usize = 64;
/// Contracts written in one synced transaction. At 24 KiB each this is at most 200 MB.
const CODES: usize = 8192;

pub(super) struct Target<'a> {
    pub(super) genesis: &'a Genesis,
    pub(super) header: &'a BlockHeader,
    pub(super) hash: H256,
    pub(super) data_epoch: Option<&'a str>,
}

// Keep the typed cause for Instant Boot. Clone also needs the marker to
// decide when to revalidate the downloaded files after a failed import.
fn archive_error(error: impl Into<anyhow::Error>) -> anyhow::Error {
    let error = error.into();
    let detail = printable(format!("{error:#}"));
    error.context(super::BadSnapshot(detail))
}

/// Build a datadir at `build` from `archive`. Return the first block with body and receipts.
pub(super) fn import(archive: &Path, build: &Path, target: &Target<'_>) -> Result<u64> {
    import_with_state(archive, build, target, None)
}

pub(super) fn import_with_state(
    archive: &Path,
    build: &Path,
    target: &Target<'_>,
    instant: Option<(&Path, u64)>,
) -> Result<u64> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let history = HistoryArchive::open(archive).map_err(archive_error)?;
        let mut store = Store::new(build, EngineType::EthrexDbPureRust)?;
        store.add_initial_state(target.genesis.clone()).await?;
        let state = archive.join(ETHREXDB_STATE_FILENAME);
        let metadata = ethrex_storage::STORE_METADATA_FILENAME;
        let original = if instant.is_some() {
            let original = fs::read(build.join(metadata))?;
            // A killed import must never be mistaken for a usable native DB.
            crate::instant::save(
                build,
                metadata,
                br#"{"schema_version":18446744073709551615}"#,
            )?;
            Some(original)
        } else {
            None
        };
        let result = fill(
            &history,
            archive,
            instant.map_or(state.as_path(), |(path, _)| path),
            &store,
            target,
        )
        .await;
        // Close it either way. The caller may delete the directory.
        let closed = store.shutdown().await;
        let first = result?;
        closed?;
        // shutdown drains the writers, Drop releases the exclusive file lock.
        drop(store);
        if let Some(original) = original {
            if instant.is_some_and(|(_, floor)| first > floor) {
                return Err(bad("incomplete required history"));
            }
            crate::verify(
                &build.join(ETHREXDB_STATE_FILENAME),
                &crate::Checkpoint {
                    block_number: target.header.number,
                    block_hash: format!("{:#x}", target.hash),
                    state_root: format!("{:#x}", target.header.state_root),
                },
            )?;
            crate::instant::save(build, metadata, &original)?;
        }
        Ok(first)
    })
}

async fn fill(
    history: &HistoryArchive,
    archive: &Path,
    state_path: &Path,
    store: &Store,
    target: &Target<'_>,
) -> Result<u64> {
    timed("imported headers", || headers(history, store, target))?;
    let start = std::time::Instant::now();
    let first = blocks(history, store, target).await?;
    eprintln!(
        "clone: imported bodies and receipts from block {first} in {:.2?}",
        start.elapsed()
    );
    let hashes = timed("built state", || state(state_path, store, target))?;
    let start = std::time::Instant::now();
    codes(history, archive, store, hashes).await?;
    eprintln!("clone: imported bytecode in {:.2?}", start.elapsed());
    store.finish_offline_import(target.header)?;
    store.flush_all_cfs()?;
    Ok(first)
}

fn headers(history: &HistoryArchive, store: &Store, target: &Target<'_>) -> Result<()> {
    let (sender, receiver) = std::sync::mpsc::sync_channel::<Vec<HeaderRecord>>(QUEUED_BATCHES);
    let genesis = target.genesis.get_block().hash();
    let (read, written) = std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let pending = std::sync::Mutex::new(Vec::new());
            let closed = || StoreError::Custom("the writer stopped".into());
            history.visit_canonical_chain(
                genesis,
                target.header.number,
                target.hash,
                &|_, record| {
                    let mut batch = pending.lock().map_err(|_| StoreError::LockError)?;
                    batch.push(record);
                    if batch.len() < HEADERS {
                        return Ok(());
                    }
                    let full = std::mem::take(&mut *batch);
                    drop(batch);
                    sender.send(full).map_err(|_| closed())
                },
            )?;
            let rest = pending.into_inner().map_err(|_| StoreError::LockError)?;
            sender.send(rest).map_err(|_| closed())
        });
        // Leaving early drops the receiver, which stops the readers.
        let written = receiver
            .into_iter()
            .try_for_each(|batch| store.import_canonical_headers(&batch));
        (reader.join(), written)
    });
    written?;
    read.map_err(|_| anyhow!("header reader crashed"))?
        .map_err(archive_error)
}

async fn blocks(history: &HistoryArchive, store: &Store, target: &Target<'_>) -> Result<u64> {
    let mut first = target.header.number + 1;
    let mut next = target.header.clone();
    loop {
        if first == 1 {
            // Everything since genesis is here, and the store wrote genesis itself.
            store.update_earliest_block_number(0).await?;
            return Ok(0);
        }
        // Follow parents through the imported headers, not the archive's.
        let mut headers = Vec::new();
        while next.number > 0 && headers.len() < BLOCKS {
            let parent = store
                .get_block_header_by_hash(next.parent_hash)?
                .with_context(|| format!("header #{} was not imported", next.number - 1))?;
            headers.push(std::mem::replace(&mut next, parent));
        }
        let loaded = headers
            .into_par_iter()
            .map(|header| Ok((history.block_data(&header).map_err(archive_error)?, header)))
            .collect::<Result<Vec<_>>>()?;
        let (mut good, mut stopped) = (Vec::new(), None);
        for (data, header) in loaded {
            match data {
                Ok((body, receipts)) => good.push(BackfilledBlock {
                    header,
                    body,
                    receipts,
                    index_transactions: true,
                }),
                Err(why) => {
                    stopped = Some((header.number, why));
                    break;
                }
            }
        }
        if let Some(lowest) = good.last().map(|block| block.header.number) {
            store.add_backfilled_blocks(good, lowest).await?;
            first = lowest;
        }
        if let Some((number, why)) = stopped {
            if number == target.header.number {
                return Err(bad(format!("block #{number} is incomplete: {why}")));
            }
            let why = printable(why);
            eprintln!("clone: history starts above block {number}: {why}");
            return Ok(first);
        }
    }
}

fn state(
    path: &Path,
    store: &Store,
    target: &Target<'_>,
) -> Result<std::collections::HashSet<H256>> {
    let header = target.header;
    let db = open(path).map_err(archive_error)?;
    let head = db.durable_head().block;
    if (head.number, head.hash.0, head.state_root.0)
        != (header.number, target.hash.0, header.state_root.0)
    {
        return Err(bad("the state is for another block"));
    }
    // Proves that every page has one owner, so that walking the tree ends.
    timed("audited state pages", || {
        db.audit_allocator().map_err(archive_error)
    })?;
    let file = Arc::new(PosixFileStore::open_read_only(path)?);
    let source = ArchiveState::new(&db, file)?;
    store
        .bulk_load_inline_merkle_v2_sharded_staged_pivot(
            header.number,
            target.hash,
            Some(header.state_root),
            true,
            &source,
        )
        .map_err(|err| {
            // Writing can fail for local reasons. Only a wrong root or unreadable input is
            // certain to be the snapshot's fault.
            let snapshot = matches!(err, StoreError::StateRootMismatch(_))
                || err.to_string().contains("snapshot state: ");
            if snapshot {
                archive_error(err)
            } else {
                err.into()
            }
        })?;
    store.complete_pivot_installation(header.number, target.hash, header.state_root)?;
    Ok(source.into_codes())
}

async fn codes(
    history: &HistoryArchive,
    archive: &Path,
    store: &Store,
    hashes: std::collections::HashSet<H256>,
) -> Result<()> {
    let path = archive.join(ETHREXDB_CODE_FILENAME);
    let slab = path
        .try_exists()?
        .then(|| ethrexdb::CodeSlab::open_read_only(&path, 0))
        .transpose()
        .map_err(archive_error)?;
    let mut hashes: Vec<_> = hashes.into_iter().collect();
    hashes.retain(|hash| *hash != *EMPTY_KECCAK_HASH);
    hashes.sort_unstable();
    for batch in hashes.chunks(CODES) {
        let codes = batch
            .par_iter()
            .map(|hash| {
                let stored = match &slab {
                    Some(slab) => slab
                        .get(ethrexdb::H256(hash.0))
                        .map_err(archive_error)?
                        .filter(|code| keccak_hash(code) == hash.0)
                        .map(|code| code.to_vec()),
                    None => None,
                };
                let code = match stored {
                    Some(code) => code,
                    None => history
                        .bytecode(*hash)
                        .map_err(archive_error)?
                        .ok_or_else(|| bad(format!("bytecode {hash:#x} is missing or wrong")))?,
                };
                // Built from the bytes alone, so nothing stored beside them comes along.
                Ok((*hash, Code::from_bytecode(code.into(), &NativeCrypto)))
            })
            .collect::<Result<Vec<_>>>()?;
        store.write_account_code_batch(codes).await?;
    }
    Ok(())
}

/// Add what a node would have left behind, reopen the result as a node would, and check it.
pub(super) fn seal(build: &Path, target: &Target<'_>) -> Result<()> {
    write_node_record(build, target)?;
    let genesis_hash = target.genesis.get_block().hash();
    let (store, backend) =
        Store::open_read_only_strict_with_config(build, StoreConfig::default(), None)?;
    let head = store.try_get_latest_block_header()?;
    ensure!(
        backend == "ethrexdb-pure"
            && head.compute_block_hash(&NativeCrypto) == target.hash
            && store.get_chain_config() == target.genesis.config
            && store.get_canonical_block_hash_sync(0)? == Some(genesis_hash),
        "the rebuilt database does not match the trusted block"
    );
    drop(store);
    sync_tree(build)
}

/// [`seal`] for a database that was opened and compared with the target already.
pub(super) fn seal_opened(build: &Path, target: &Target<'_>) -> Result<()> {
    write_node_record(build, target)?;
    sync_tree(build)
}

fn write_node_record(build: &Path, target: &Target<'_>) -> Result<()> {
    let genesis_hash = target.genesis.get_block().hash();
    let record = serde_json::json!({        "backend": "ethrexdb-pure",
        "data_epoch": target.data_epoch,
        "sync_mode": "snap",
        "chain_id": target.genesis.config.chain_id,
        "genesis_hash": format!("{genesis_hash:#x}"),
    });
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(build.join(STORAGE_META_FILENAME))?;
    file.write_all(&serde_json::to_vec(&record)?)?;
    file.sync_all()?;
    let lock = build.join(ethrex_storage::DATADIR_LOCK_FILENAME);
    if !lock.try_exists()? {
        fs::File::create_new(lock)?.sync_all()?;
    }
    Ok(())
}

fn sync_tree(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            fs::File::open(entry.path())?.sync_all()?;
        } else {
            return Err(anyhow!("unexpected entry {:?}", entry.path()));
        }
    }
    Ok(fs::File::open(dir)?.sync_all()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One history batch holds at most a million rows, and Mainnet has 26 times as many headers.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "slow without optimizations"]
    async fn more_headers_than_one_batch_can_hold() -> Result<()> {
        const COUNT: u64 = 1_100_000;
        let genesis = Genesis::default();
        let (from, to) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let mut source = Store::new(from.path(), EngineType::EthrexDbPureRust)?;
        source.add_initial_state(genesis.clone()).await?;
        let mut last = genesis.get_block().header;
        let mut batch = Vec::new();
        for number in 1..=COUNT {
            last = BlockHeader {
                number,
                parent_hash: last.compute_block_hash(&NativeCrypto),
                timestamp: number,
                base_fee_per_gas: Some(7),
                ..Default::default()
            };
            batch.push(HeaderRecord::new(&last));
            if batch.len() == 50_000 {
                source.import_canonical_headers(&std::mem::take(&mut batch))?;
            }
        }
        source.shutdown().await?;
        let mut store = Store::new(to.path(), EngineType::EthrexDbPureRust)?;
        store.add_initial_state(genesis.clone()).await?;
        let history = HistoryArchive::open(from.path())?;
        let mut target = Target {
            genesis: &genesis,
            header: &last,
            hash: last.compute_block_hash(&NativeCrypto),
            data_epoch: None,
        };
        timed("imported headers", || headers(&history, &store, &target))?;
        // Nothing vouches for the last header but the trusted hash.
        target.hash = H256::repeat_byte(1);
        let err = headers(&history, &store, &target).unwrap_err();
        assert!(err.to_string().contains("only 1099999 of"), "{err}");
        // No state was built, so the import cannot be finished.
        assert!(store.finish_offline_import(&last).is_err());
        store.shutdown().await?;
        Ok(())
    }
}
