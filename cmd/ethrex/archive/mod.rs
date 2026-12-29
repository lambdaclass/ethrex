//! Archive mode. `--archive` opens the archive database and attaches it to the store;
//! `ethrex archive` maintains an archive node's database: it imports era1 history files
//! into it, reports its extent and size, and verifies it.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use clap::{ArgAction, Parser, Subcommand};
use ethrex_archive::{
    ArchiveMode, RocksDbArchiveStore, archive_block_cache_size,
    block_source::{
        BlockSource, CompositeBlockSource, Era1BlockSource, RlpBlockFileSource, StoreBlockSource,
    },
    era_parallel::{
        CONSUME_MERGE_STATE_FILE, ERA_DONE_FILE, EraDirs, EraDoneManifest, EraOptions,
        EraStartRecord, MergeReport, export_checkpoint_with_archive, has_pending_consume_merge,
        import_era_from_source, merge_eras, merge_eras_consuming, merge_eras_consuming_checked,
    },
    era1::{Era1ImportOptions, import_era1_dir, parse_accumulator_list},
    erae::EraEBlockSource,
    verify::{VerifyOptions, verify_archive, verify_archive_state},
};
use ethrex_blockchain::{BlockchainOptions, BlockchainType};
use ethrex_common::{H256, fd_limit::raise_fd_limit};
use ethrex_config::networks::Network;
use ethrex_p2p::sync::{HistoryFiles, SyncMode};
use ethrex_storage::{
    ArchiveBackend, EthrexDbConfig, MissingArchive, Store, StoreConfig, error::StoreError,
    has_valid_db,
};
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};
use tracing::{info, warn};

use crate::{
    cli::{Options, compute_effective_datadir},
    config::ethrexdb_toml_for_another_database,
    initializers::{
        get_network, init_blockchain, init_store_with_config_and_backend, init_tracing,
        load_store_with_config_and_backend, migrate_datadir_if_needed, open_restored_store,
        open_store_with_backend, regenerate_head_state, with_shutdown,
    },
    labs_self_heal::refuse_unfinished_snapshot_restore,
    utils::{cancel_on_shutdown_signal, init_datadir, is_memory_datadir},
};

/// How often the wait for flat key-value generation reports that it is still waiting.
const FLAT_KEY_VALUE_PROGRESS_INTERVAL: Duration = Duration::from_secs(30);

/// Default number of blocks `ethrex archive verify` checks.
const DEFAULT_VERIFY_SAMPLE: u64 = 32;

/// The era1 files in `dir` as the history full sync executes before it asks peers for blocks
/// (`--history.era-dir`), each file's accumulator checked against the trusted roots in the
/// file `accumulators`, when given.
pub fn open_history_files(
    dir: &Path,
    accumulators: Option<&Path>,
    network: &Network,
) -> eyre::Result<HistoryFiles> {
    let options = Era1ImportOptions {
        // Files of a public network carry its name; a custom genesis names its own.
        network: matches!(network, Network::PublicNetwork(_)).then(|| network.to_string()),
        max_block: None,
        expected_accumulators: accumulators.map(read_accumulators).transpose()?,
    };
    let source = Era1BlockSource::new(dir, options)
        .map_err(|error| eyre::eyre!("--history.era-dir {}: {error}", dir.display()))?;
    Ok(HistoryFiles::new(Box::new(source)))
}

/// The trusted accumulator roots in the file at `path`, by epoch.
fn read_accumulators(path: &Path) -> eyre::Result<Vec<H256>> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| eyre::eyre!("Failed to read {}: {error}", path.display()))?;
    parse_accumulator_list(&text).map_err(|error| eyre::eyre!("{}: {error}", path.display()))
}

/// Opens the archive `--archive` asks for, or `None` without the flag.
///
/// On RocksDB, the archive requires `--syncmode full`. On EthrexDB v6, `--archive` supports both
/// `--syncmode full` and `--syncmode snap` (archiving from the verified SnapSync pivot onward,
/// with pre-pivot history joinable via `ethrex archive backfill-join`), in either `plain` or
/// `sparse` mode.
pub fn open_archive(
    opts: &Options,
    datadir: &Path,
    requested_backend: &str,
) -> eyre::Result<Option<Arc<RocksDbArchiveStore>>> {
    if !opts.archive {
        return Ok(None);
    }
    // `--dev` always runs full sync, whatever `--syncmode` says. On EthrexDB v6, `--syncmode snap`
    // is supported with `--archive` (archiving immediately from the verified SnapSync pivot
    // onward while historical pre-pivot blocks can be joined via verified backfill).
    if !opts.dev && opts.syncmode != SyncMode::Full && requested_backend != "ethrexdb" {
        return Err(eyre::eyre!(
            "--archive requires --syncmode full on --storage-backend {requested_backend}: use \
             --storage-backend ethrexdb for --syncmode snap with --archive"
        ));
    }
    if requested_backend == "ethrexdb" && opts.archive_mode == ArchiveMode::Full {
        return Err(eyre::eyre!(
            "--archive.mode full is not supported with --storage-backend ethrexdb: use \
             --archive.mode sparse (for full historical proofs on EthrexDB v6) or \
             --archive.mode plain"
        ));
    }
    let path = archive_path(opts, datadir)?;
    let archive = open_archive_store(opts, &path)?;
    archive.set_bulk_ingest(opts.archive_bulk_ingest);
    info!(
        path = %path.display(),
        mode = %opts.archive_mode,
        layout_version = archive.schema().version(),
        trie_stride = ?archive.trie_stride(),
        bulk_ingest = opts.archive_bulk_ingest,
        backend = requested_backend,
        "Archive mode enabled"
    );
    Ok(Some(Arc::new(archive)))
}

/// [`open_archive`] for `ethrex import` and `import-bench`, which execute every block whatever
/// `--syncmode` says.
pub fn open_archive_for_import(
    opts: &Options,
    datadir: &Path,
    uses_ethrexdb: bool,
) -> eyre::Result<Option<Arc<dyn ArchiveBackend>>> {
    if !opts.archive {
        return Ok(None);
    }
    raise_fd_limit()?;
    init_datadir(datadir);
    let opts = Options {
        syncmode: SyncMode::Full,
        ..opts.clone()
    };
    let backend = if uses_ethrexdb { "ethrexdb" } else { "rocksdb" };
    let archive = open_archive(&opts, datadir, backend)?;
    Ok(archive.map(|archive| archive as Arc<dyn ArchiveBackend>))
}

/// Resolves the storage backend for offline archive subcommands from `--storage-backend`
/// (taking precedence over `ETHREX_STORAGE_BACKEND`), returning `(explicit_override, normalized_name)`.
fn resolve_archive_backend(opts: &Options) -> eyre::Result<(Option<&'static str>, &'static str)> {
    let explicit = opts
        .storage_backend
        .map(crate::cli::StorageBackendArg::as_str);
    let env_backend = std::env::var("ETHREX_STORAGE_BACKEND").ok();
    let requested_raw = explicit.or_else(|| {
        env_backend
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    });
    let normalized = crate::labs_self_heal::normalize_storage_backend_name(requested_raw)
        .map_err(|error| eyre::eyre!("{error}"))?;
    Ok((explicit, normalized))
}

fn check_backend_archive_mode(requested_backend: &str, mode: ArchiveMode) -> eyre::Result<()> {
    if requested_backend == "ethrexdb" && mode == ArchiveMode::Full {
        return Err(eyre::eyre!(
            "--archive.mode full is not supported with --storage-backend ethrexdb: use \
             --archive.mode sparse (for full historical proofs on EthrexDB v6) or \
             --archive.mode plain"
        ));
    }
    Ok(())
}

/// How a subcommand opens a database: as `opts` say, with `archive` attached. Those that attach
/// none read the database, or bring it a new archive, and execute no block.
fn store_config(opts: &Options, archive: Option<Arc<dyn ArchiveBackend>>) -> StoreConfig {
    StoreConfig {
        archive,
        missing_archive: MissingArchive::Allow,
        ..opts.store_config()
    }
}

/// [`store_config`] for another database than the one of the node `opts` are for: its bytecode is
/// where it has it, never in the node's file.
fn other_store_config(opts: &Options, archive: Option<Arc<dyn ArchiveBackend>>) -> StoreConfig {
    let mut config = store_config(opts, archive);
    config.ethrexdb.own_code_slab = true;
    config
}

/// The data directory `opts` name, unless a snapshot restore into it is not finished.
fn settled_datadir(opts: &Options, network: &Network) -> eyre::Result<PathBuf> {
    let datadir = compute_effective_datadir(&opts.datadir, network, opts.dev);
    refuse_unfinished_snapshot_restore(&datadir)?;
    Ok(datadir)
}

/// Opens (or creates) the archive at `path` in the mode and trie stride the options ask for.
fn open_archive_store(opts: &Options, path: &Path) -> eyre::Result<RocksDbArchiveStore> {
    RocksDbArchiveStore::open_with_options(
        path,
        opts.archive_mode,
        archive_block_cache_size(),
        opts.archive_trie_stride,
    )
    .map_err(|error| eyre::eyre!("Failed to open the archive at {}: {error}", path.display()))
}

/// Samples the archive's coverage, size and RocksDB internals into its Prometheus gauges
/// (`ethrex_archive_*`), at once and then on the main database collector's interval (see
/// `spawn_rocksdb_metrics_collector`). Spawned beside that collector when metrics are on.
pub fn spawn_archive_metrics_collector(
    archive: Arc<RocksDbArchiveStore>,
    store: Store,
    tracker: &TaskTracker,
    cancel_token: CancellationToken,
) {
    tracker.spawn(async move {
        loop {
            // RocksDB property reads, kept off the async runtime like the main collector's.
            let sampled = {
                let archive = archive.clone();
                let store = store.clone();
                tokio::task::spawn_blocking(
                    move || -> Result<(), ethrex_storage::error::StoreError> {
                        archive.record_db_metrics()?;
                        let header =
                            match ethrex_storage::archive::ArchiveBackend::highest_archived_block(
                                archive.as_ref(),
                            )? {
                                Some(highest) => store.get_block_header(highest)?,
                                None => None,
                            }
                            .unwrap_or_else(|| (*store.get_latest_block_header()).clone());
                        let fork = store.get_chain_config().fork_for_header(&header);
                        ethrex_archive::metrics::record_current_fork(&format!("{fork:?}"));
                        let sync_head = ethrex_p2p::current_sync_head_block();
                        if sync_head > 0 {
                            ethrex_archive::metrics::record_sync_target_block(sync_head);
                        }
                        Ok(())
                    },
                )
                .await
            };
            match sampled {
                Ok(Ok(())) => {}
                Ok(Err(error)) => warn!("Archive metrics sample failed: {error}"),
                Err(error) => warn!("Archive metrics sample panicked: {error}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(crate::initializers::DB_METRICS_SAMPLE_INTERVAL) => {}
                _ = cancel_token.cancelled() => return,
            }
        }
    });
}

/// The archive's directory: `--archive.datadir`, or `archive` inside the node's data
/// directory.
fn archive_path(opts: &Options, datadir: &Path) -> eyre::Result<PathBuf> {
    match &opts.archive_datadir {
        Some(path) => Ok(path.clone()),
        None if is_memory_datadir(datadir) => Err(eyre::eyre!(
            "--archive with an in-memory data directory needs --archive.datadir"
        )),
        None => Ok(datadir.join("archive")),
    }
}

/// Waits until flat key-value generation has completed, starting it first when
/// `start_generation` is set (the caller has not started it). Fails as soon as the generator
/// stops on an error.
pub async fn wait_for_flat_key_values(store: &Store, start_generation: bool) -> eyre::Result<()> {
    if store.is_inline_merkle_v2() {
        return Ok(());
    }
    if start_generation {
        store.generate_flatkeyvalue()?;
    }
    let mut last_report = Instant::now();
    while !store.flatkeyvalue_fully_generated()? {
        if last_report.elapsed() >= FLAT_KEY_VALUE_PROGRESS_INTERVAL {
            info!("Archive mode: waiting for flat key-value generation to complete");
            last_report = Instant::now();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// `ethrex archive`.
#[derive(Parser)]
pub struct ArchiveCommand {
    #[command(subcommand)]
    pub command: ArchiveSubcommand,
}

#[derive(Subcommand)]
pub enum ArchiveSubcommand {
    /// Import era1 history files into an archive node's database, executing every block
    /// from genesis (or from the database's head) so the archive holds the state of each.
    #[command(name = "import-era1")]
    ImportEra1(ImportEra1Command),
    /// Show the archive's block range, mode and size on disk.
    #[command(name = "stats")]
    Stats(StatsCommand),
    /// Check sampled archived blocks against their headers: servable state, receipts, and
    /// account proofs against each block's state root.
    #[command(name = "verify")]
    Verify(VerifyCommand),
    /// Write the state of one block as a checkpoint an era of the chain can start from (see
    /// `import-era`).
    #[command(name = "export-checkpoint")]
    ExportCheckpoint(ExportCheckpointCommand),
    /// Run one era of the chain from era1 files into a new data directory, with its archive:
    /// from genesis, or from a checkpoint of the block it starts after, installed only once
    /// it hashes to that block's state root.
    #[command(name = "import-era")]
    ImportEra(ImportEraCommand),
    /// Assemble, from the data directories of consecutive eras, the data directory of a node
    /// that ran them all: the last era's state, every era's blocks, and one archive serving
    /// every block from genesis on.
    #[command(name = "merge-eras")]
    MergeEras(MergeErasCommand),
    /// Run multiple consecutive eras in parallel on a single machine with bounded CPU/RAM
    /// budgets per worker, then merge and cryptographically verify the assembled archive.
    #[command(name = "import-parallel")]
    ImportParallel(ImportParallelCommand),
    /// Cryptographically verify and prepend a genesis-through-pivot backfill archive onto a
    /// SnapSynced EthrexDB archive node so it serves every block from genesis onward.
    #[command(name = "backfill-join")]
    BackfillJoin(BackfillJoinCommand),
    /// Cryptographically anchor a fresh empty archive directory at the current durable EthrexDB v6
    /// head so the node can continue archiving from that block onward (and later prepend earlier
    /// archive segments with `backfill-join`).
    #[command(name = "anchor-pivot")]
    AnchorPivot(AnchorPivotCommand),
    /// Export a minimal, verified RocksDB bootstrap sidecar (complete canonical headers 0..=D,
    /// hash mappings, recent tail bodies/receipts, legacy bytecodes, and durable chain metadata)
    /// bound to an exact durable block D for Snapshot Sync distribution.
    #[command(name = "export-bootstrap")]
    ExportBootstrap(ExportBootstrapCommand),
    /// Synchronize an EthrexDB v6 archive node from a remote HTTP Range / S3 or local snapshot
    /// manifest using zero-merge immutable segment mounting and streaming SHA-256 verification.
    #[command(name = "snapshot-sync")]
    SnapshotSync(SnapshotSyncCommand),
    /// Inspect HyperSync reverse-time materialization plan, QoS priority schedule, and honest
    /// local-vs-remote capability status for a snapshot manifest and history profile.
    #[command(name = "hypersync-plan")]
    HyperSyncPlan(HyperSyncPlanCommand),
    /// Build a zero-wire compact 256-bucket SHA-256 verified local transaction locator (V2,
    /// bounded-RAM spill-and-sort with 16 KiB sparse fence index) from canonical block bodies.
    #[command(name = "build-tx-locator")]
    BuildTxLocator(BuildTxLocatorCommand),
    /// Export verified immutable `HistoryFileV1` segments (`<sha256>.bodies` + `<sha256>.receipts`)
    /// from `.ere`/`.erae` files or a local store for Snapshot Sync distribution.
    #[command(name = "export-history")]
    ExportHistory(ExportHistoryCommand),
    /// Prune expired mounted immutable chain-history segments in O(1) via `unlink()` under
    /// EIP-4444 retention rules (preserving genesis `#0`, supporting `--dry-run`).
    #[command(name = "prune-history")]
    PruneHistory(PruneHistoryCommand),
}

impl ArchiveSubcommand {
    /// The options of a subcommand that opens a database.
    pub fn options_mut(&mut self) -> Option<&mut Options> {
        Some(match self {
            Self::ImportEra1(command) => &mut command.opts,
            Self::Stats(command) => &mut command.opts,
            Self::Verify(command) => &mut command.opts,
            Self::ExportCheckpoint(command) => &mut command.opts,
            Self::ImportEra(command) => &mut command.opts,
            Self::MergeEras(command) => &mut command.opts,
            Self::ImportParallel(command) => &mut command.opts,
            Self::BackfillJoin(command) => &mut command.opts,
            Self::AnchorPivot(command) => &mut command.opts,
            Self::ExportBootstrap(command) => &mut command.opts,
            Self::SnapshotSync(command) => &mut command.opts,
            Self::BuildTxLocator(command) => &mut command.opts,
            Self::ExportHistory(command) => &mut command.opts,
            Self::PruneHistory(command) => &mut command.opts,
            Self::HyperSyncPlan(command) => &mut command.opts,
        })
    }
}

impl ArchiveCommand {
    pub async fn run(self) -> eyre::Result<()> {
        match self.command {
            ArchiveSubcommand::ImportEra1(command) => command.run().await,
            ArchiveSubcommand::Stats(command) => command.run().await,
            ArchiveSubcommand::Verify(command) => command.run().await,
            ArchiveSubcommand::ExportCheckpoint(command) => command.run().await,
            ArchiveSubcommand::ImportEra(command) => command.run().await,
            ArchiveSubcommand::MergeEras(command) => command.run().await,
            ArchiveSubcommand::ImportParallel(command) => command.run().await,
            ArchiveSubcommand::BackfillJoin(command) => command.run().await,
            ArchiveSubcommand::AnchorPivot(command) => command.run().await,
            ArchiveSubcommand::ExportBootstrap(command) => command.run().await,
            ArchiveSubcommand::SnapshotSync(command) => command.run().await,
            ArchiveSubcommand::HyperSyncPlan(command) => command.run().await,
            ArchiveSubcommand::BuildTxLocator(command) => command.run().await,
            ArchiveSubcommand::ExportHistory(command) => command.run().await,
            ArchiveSubcommand::PruneHistory(command) => command.run().await,
        }
    }
}

/// `ethrex archive import-era1`.
#[derive(Parser)]
pub struct ImportEra1Command {
    /// Directory of era1 files, named `<network>-<epoch>-<short-root>.era1`.
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,
    /// Stop after this block.
    #[arg(long = "max-block", value_name = "NUMBER")]
    pub max_block: Option<u64>,
    /// File of trusted accumulator roots, one hex root per line in epoch order. Each era1
    /// file's accumulator must then be its epoch's root, which ties the files to a known
    /// history before any of their blocks executes.
    #[arg(long = "era1.accumulators", value_name = "FILE")]
    pub accumulators: Option<PathBuf>,
    /// Network, data directory, archive and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl ImportEra1Command {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        let opts = &self.opts;
        let network = get_network(opts);
        let datadir = settled_datadir(opts, &network)?;
        if is_memory_datadir(&datadir) {
            return Err(eyre::eyre!(
                "importing era1 files needs a data directory on disk"
            ));
        }
        // Both databases keep their table files open, as on a node.
        raise_fd_limit()?;
        migrate_datadir_if_needed(&opts.datadir, &datadir, &network, opts.no_migrate);
        init_datadir(&datadir);

        let expected_accumulators = self
            .accumulators
            .as_deref()
            .map(read_accumulators)
            .transpose()?;

        let (backend_override, requested_backend) = resolve_archive_backend(opts)?;
        check_backend_archive_mode(requested_backend, opts.archive_mode)?;

        let archive_path = archive_path(opts, &datadir)?;
        let archive = Arc::new(open_archive_store(opts, &archive_path)?);
        // An import's commits are large and far below any head: SST files ingested beat the
        // write-ahead log for them, unless explicitly disabled for memory-constrained hosts.
        let disable_bulk = std::env::var("ETHREX_ARCHIVE_BULK_INGEST")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"));
        archive.set_bulk_ingest(!disable_bulk);
        let store_config = store_config(opts, Some(archive.clone()));
        let store = init_store_with_config_and_backend(
            &datadir,
            network.get_genesis()?,
            store_config,
            backend_override,
        )
        .await
        .map_err(|error| eyre::eyre!("Failed to open the database: {error}"))?;
        let imported = async {
            wait_for_flat_key_values(&store, true).await?;
            let blockchain = init_blockchain(
                store.clone(),
                BlockchainOptions {
                    r#type: BlockchainType::L1,
                    ..Default::default()
                },
            );
            // The state of the blocks above the disk edge was left in memory by the last run.
            regenerate_head_state(&store, &blockchain).await?;

            let options = Era1ImportOptions {
                // Files of a public network carry its name; a custom genesis names its own.
                network: matches!(network, Network::PublicNetwork(_)).then(|| network.to_string()),
                max_block: self.max_block,
                expected_accumulators,
            };
            info!(
                dir = %self.dir.display(),
                datadir = %datadir.display(),
                archive = %archive_path.display(),
                mode = %archive.mode(),
                "Importing era1 files"
            );
            let cancel = CancellationToken::new();
            let signal =
                cancel_on_shutdown_signal(&cancel, "Stopping the import after the current block")?;
            let result = import_era1_dir(
                &store,
                &blockchain,
                &self.dir,
                &options,
                Some(&archive),
                &cancel,
            )
            .await;
            signal.abort();
            Ok(result?)
        }
        .await;
        // Flush what was imported, the head included, whether or not the import failed.
        let summary = with_shutdown(&store, imported).await?;
        println!(
            "{} blocks imported from {} era1 files; head {}{}",
            summary.blocks_imported,
            summary.files_checked,
            summary.head,
            if summary.interrupted {
                " (interrupted: run again to resume)"
            } else {
                ""
            }
        );
        Ok(())
    }
}

/// `ethrex archive export-checkpoint`.
#[derive(Parser)]
pub struct ExportCheckpointCommand {
    /// The block whose state to write: the head, or a block the archive holds. Blocks the
    /// flat key-values on disk or the archive's flat history give are read in one pass over
    /// them; any other needs the archive to keep trie nodes.
    #[arg(long = "block", value_name = "NUMBER")]
    pub block: u64,
    /// Directory to write the checkpoint into.
    #[arg(long = "out", value_name = "DIR")]
    pub out: PathBuf,
    /// Network, data directory, archive and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl ExportCheckpointCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        let (store, archive) = open_era_datadir(&self.opts).await?;
        let body =
            export_checkpoint_with_archive(&store, archive.as_deref(), self.block, &self.out)
                .map(|manifest| {
                    println!(
                        "checkpoint of block {} ({:#x}, state {:#x}) in {}: {} accounts, {} slots, \
                     {} codes",
                        manifest.block_number,
                        manifest.block_hash,
                        manifest.state_root,
                        self.out.display(),
                        manifest.account_count,
                        manifest.storage_count,
                        manifest.code_count
                    );
                })
                .map_err(|error| eyre::eyre!("Failed to export the checkpoint: {error}"));
        with_shutdown(&store, body).await
    }
}

/// `ethrex archive import-era`.
#[derive(Parser)]
pub struct ImportEraCommand {
    /// Directory of era1 files, named `<network>-<epoch>-<short-root>.era1`: the era's blocks,
    /// up to the last block the files hold when `--blocks-file`, `--erae-dir`, or
    /// `--source-datadir` gives the blocks after it.
    #[arg(long = "era1-dir", value_name = "DIR")]
    pub era1_dir: Option<PathBuf>,
    /// Directory of `.erae` history files (`<network>-<epoch>-<short-id>.erae`), supporting both
    /// pre-Merge and post-Merge execution blocks with O(1) component-index seeks.
    #[arg(
        long = "erae-dir",
        value_name = "DIR",
        conflicts_with_all = ["blocks_file", "source_datadir"]
    )]
    pub erae_dir: Option<PathBuf>,
    /// File of RLP-encoded blocks back to back, as `ethrex export` writes them, or a directory
    /// of such `.rlp` files read in the order of their names: the era's blocks, or with
    /// `--era1-dir` those after the last block the era1 files hold.
    #[arg(
        long = "blocks-file",
        value_name = "PATH",
        conflicts_with = "source_datadir"
    )]
    pub blocks_file: Option<PathBuf>,
    /// Data directory of another node, which must not be running: its canonical blocks are
    /// the era's blocks, or with `--era1-dir` those after the last block the era1 files hold.
    #[arg(long = "source-datadir", value_name = "DIR")]
    pub source_datadir: Option<PathBuf>,
    /// The hash the era's last block must have, from a source trusted for it (a finalized
    /// block's hash, say). Every block the era runs must be the child of the one before it,
    /// from its start block on, so this ties all of them to that chain; the era ends without
    /// its manifest when its last block has another hash.
    #[arg(long = "expected-end-hash", value_name = "HASH", value_parser = parse_block_hash)]
    pub expected_end_hash: Option<H256>,
    /// The block the era starts after: 0 to start at genesis.
    #[arg(long = "from", value_name = "NUMBER")]
    pub from: u64,
    /// The era's last block.
    #[arg(long = "to", value_name = "NUMBER")]
    pub to: u64,
    /// Checkpoint of block `--from` (see `export-checkpoint`); required unless `--from` is 0.
    #[arg(long = "checkpoint", value_name = "DIR")]
    pub checkpoint: Option<PathBuf>,
    /// File of trusted accumulator roots, one hex root per line in epoch order: each era1
    /// file read, the one holding the era's start block included, must carry its epoch's.
    #[arg(long = "era1.accumulators", value_name = "FILE")]
    pub accumulators: Option<PathBuf>,
    /// Network, data directory, archive and logging options.
    #[command(flatten)]
    pub opts: Options,
}

/// Parses a 32-byte block hash written in hex, with or without `0x`.
fn parse_block_hash(text: &str) -> Result<H256, String> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    let bytes = hex::decode(digits).map_err(|error| format!("not a hex hash: {error}"))?;
    if bytes.len() != 32 {
        return Err(format!("a block hash is 32 bytes, not {}", bytes.len()));
    }
    Ok(H256::from_slice(&bytes))
}

impl ImportEraCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        let opts = &self.opts;
        let network = get_network(opts);
        let datadir = settled_datadir(opts, &network)?;
        if is_memory_datadir(&datadir) {
            return Err(eyre::eyre!("an era runs into a data directory on disk"));
        }
        if self.era1_dir.is_none()
            && self.erae_dir.is_none()
            && self.blocks_file.is_none()
            && self.source_datadir.is_none()
        {
            return Err(eyre::eyre!(
                "an era needs its blocks: give --era1-dir, --erae-dir, --blocks-file or --source-datadir"
            ));
        }
        if self.erae_dir.is_some() && self.expected_end_hash.is_none() {
            return Err(eyre::eyre!(
                "--erae-dir requires --expected-end-hash to anchor post-Merge history to a trusted canonical chain"
            ));
        }
        if std::env::var_os("ETHREX_EXIT_ON_STDIN_EOF").is_some() {
            // When launched by `import-parallel`, exit promptly if the parent orchestrator is
            // terminated (including SIGKILL), closing the inherited stdin pipe.
            std::thread::Builder::new()
                .name("ethrex-parent-watch".to_string())
                .spawn(|| {
                    use std::io::Read;
                    let mut stdin = std::io::stdin().lock();
                    let mut buf = [0u8; 16];
                    loop {
                        match stdin.read(&mut buf) {
                            Ok(0) | Err(_) => std::process::exit(130),
                            Ok(_) => {}
                        }
                    }
                })
                .map_err(|e| eyre::eyre!("failed to start parent-lifetime watcher: {e}"))?;
        }
        if let Some(source) = &self.source_datadir
            && (is_memory_datadir(source) || source == &datadir)
        {
            return Err(eyre::eyre!(
                "--source-datadir must be another node's data directory on disk"
            ));
        }
        // A finished era of these blocks has nothing left to run.
        if datadir.join(ERA_DONE_FILE).exists() {
            let done = EraDoneManifest::read(&datadir)
                .map_err(|error| eyre::eyre!("Failed to read the era's manifest: {error}"))?;
            if (done.start_block, done.end_block) != (self.from, self.to) {
                return Err(eyre::eyre!(
                    "{} holds the finished era of the blocks after {} to {}",
                    datadir.display(),
                    done.start_block,
                    done.end_block
                ));
            }
            if let Some(expected) = self.expected_end_hash
                && expected != done.end_block_hash
            {
                return Err(eyre::eyre!(
                    "the finished era's last block is {:#x}, not the expected {expected:#x}",
                    done.end_block_hash
                ));
            }
            println!(
                "the era after block {} through block {} is done already: state {:#x} at block \
                 {} ({:#x})",
                done.start_block,
                done.end_block,
                done.end_state_root,
                done.end_block,
                done.end_block_hash
            );
            return Ok(());
        }
        // An era that started records where; a database without that record is someone
        // else's, which an era from a checkpoint must not run into.
        let started = EraStartRecord::read(&datadir)
            .map_err(|error| eyre::eyre!("Failed to read the era's start: {error}"))?;
        if self.from > 0 && has_valid_db(&datadir) && started.is_none() {
            return Err(eyre::eyre!(
                "an era from a checkpoint runs into a new data directory, and {} holds one",
                datadir.display()
            ));
        }
        raise_fd_limit()?;
        init_datadir(&datadir);
        let expected_accumulators = self
            .accumulators
            .as_deref()
            .map(read_accumulators)
            .transpose()?;

        let (backend_override, requested_backend) = resolve_archive_backend(opts)?;
        check_backend_archive_mode(requested_backend, opts.archive_mode)?;

        let archive_path = archive_path(opts, &datadir)?;
        let archive = Arc::new(open_archive_store(opts, &archive_path)?);
        let disable_bulk = std::env::var("ETHREX_ARCHIVE_BULK_INGEST")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "0" | "false" | "FALSE" | "off" | "OFF"));
        archive.set_bulk_ingest(!disable_bulk);
        let store_config = store_config(opts, Some(archive.clone()));
        let genesis = network.get_genesis()?;
        let config = genesis.config;
        let mut store = if self.from == 0 {
            init_store_with_config_and_backend(&datadir, genesis, store_config, backend_override)
                .await
        } else {
            open_store_with_backend(&datadir, backend_override, store_config)
        }
        .map_err(|error| eyre::eyre!("Failed to open the database: {error}"))?;
        let done = async {
            // Whether a database with a chain is there to resume: its head is then anchored to
            // what is on disk, and the state of its blocks above the disk edge executed again.
            let mut resumed = false;
            if self.from == 0 {
                wait_for_flat_key_values(&store, true).await?;
                resumed = true;
            } else {
                // The checkpoint brings the state and the head: the database starts empty, with
                // only the network's chain configuration, unless a stopped run of this era left
                // its chain there.
                store.set_chain_config(&config).await?;
                if started.is_some() {
                    match store.load_initial_state().await {
                        Ok(()) => resumed = true,
                        Err(StoreError::MissingLatestBlockNumber) => {}
                        Err(error) => {
                            return Err(eyre::eyre!("Failed to load the era's database: {error}"));
                        }
                    }
                }
            }
            let blockchain = init_blockchain(
                store.clone(),
                BlockchainOptions {
                    r#type: BlockchainType::L1,
                    ..Default::default()
                },
            );
            if resumed {
                regenerate_head_state(&store, &blockchain).await?;
            }

            let (mut source, source_store) =
                self.block_source(&network, expected_accumulators).await?;
            let options = EraOptions {
                from: self.from,
                to: self.to,
                checkpoint: self.checkpoint.clone(),
                expected_end_block_hash: self.expected_end_hash,
            };
            info!(
                era1_dir = ?self.era1_dir,
                blocks_file = ?self.blocks_file,
                source_datadir = ?self.source_datadir,
                datadir = %datadir.display(),
                from = self.from,
                to = self.to,
                resuming = started.is_some(),
                mode = %archive.mode(),
                "Running an era"
            );
            let cancel = CancellationToken::new();
            let signal = cancel_on_shutdown_signal(
                &cancel,
                "Stopping the era after the current blocks; run it again to resume",
            )?;
            let result = import_era_from_source(
                &store,
                &blockchain,
                source.as_mut(),
                &options,
                Some(&archive),
                &datadir,
                &cancel,
            )
            .await;
            signal.abort();
            drop(source);
            let result = result.map_err(|error| eyre::eyre!("The era failed: {error}"));
            match source_store {
                Some(source_store) => with_shutdown(&source_store, result).await,
                None => result,
            }
        }
        .await;
        let manifest = with_shutdown(&store, done).await?;
        println!(
            "era after block {} through block {} done: state {:#x} at block {} ({:#x})",
            manifest.start_block,
            manifest.end_block,
            manifest.end_state_root,
            manifest.end_block,
            manifest.end_block_hash
        );
        Ok(())
    }

    /// The era's blocks: the era1 files, the block files or the other node's database, or the
    /// era1 files up to the last block they hold and the other source after it. With the other
    /// node's database, which the caller shuts down.
    async fn block_source(
        &self,
        network: &Network,
        expected_accumulators: Option<Vec<H256>>,
    ) -> eyre::Result<(Box<dyn BlockSource>, Option<Store>)> {
        let era1 = self
            .era1_dir
            .as_ref()
            .map(|dir| {
                Era1BlockSource::new(
                    dir,
                    Era1ImportOptions {
                        // Files of a public network carry its name; a custom genesis names its
                        // own.
                        network: matches!(network, Network::PublicNetwork(_))
                            .then(|| network.to_string()),
                        max_block: Some(self.to),
                        expected_accumulators,
                    },
                )
            })
            .transpose()
            .map_err(|error| eyre::eyre!("Failed to read the era1 files: {error}"))?;
        let mut source_store = None;
        let other: Option<Box<dyn BlockSource>> =
            match (&self.erae_dir, &self.blocks_file, &self.source_datadir) {
                (Some(dir), _, _) => {
                    let net =
                        matches!(network, Network::PublicNetwork(_)).then(|| network.to_string());
                    let src = EraEBlockSource::new(dir, net.as_deref()).map_err(|error| {
                        eyre::eyre!("Failed to read .erae files in {}: {error}", dir.display())
                    })?;
                    Some(Box::new(src))
                }
                (None, Some(path), _) => {
                    Some(Box::new(RlpBlockFileSource::new(path).map_err(
                        |error| eyre::eyre!("Failed to read {}: {error}", path.display()),
                    )?))
                }
                (None, None, Some(dir)) => {
                    let (backend_override, _) = resolve_archive_backend(&self.opts)?;
                    let source = load_store_with_config_and_backend(
                        dir,
                        other_store_config(&self.opts, None),
                        backend_override,
                    )
                    .await
                    .map_err(|error| {
                        eyre::eyre!(
                            "Failed to open the source database at {} (it must not be running): \
                         {error}",
                            dir.display()
                        )
                    })?;
                    source_store = Some(source.clone());
                    Some(Box::new(StoreBlockSource::new(source)))
                }
                (None, None, None) => None,
            };
        let source: eyre::Result<Box<dyn BlockSource>> = match (era1, other) {
            (Some(mut era1), Some(other)) => {
                // The era1 files end where history files end, at the Merge on a public
                // network: the other source gives the blocks after their last one.
                era1.last_block()
                    .map_err(|error| eyre::eyre!("Failed to read the era1 files: {error}"))
                    .map(|split| {
                        info!(
                            split,
                            "Blocks up to {split} from the era1 files, and after it from the other source"
                        );
                        Box::new(CompositeBlockSource::new(Box::new(era1), split, other))
                            as Box<dyn BlockSource>
                    })
            }
            (Some(era1), None) => Ok(Box::new(era1)),
            (None, Some(other)) => Ok(other),
            (None, None) => Err(eyre::eyre!(
                "an era needs its blocks: give --era1-dir, --erae-dir, --blocks-file or --source-datadir"
            )),
        };
        match (source, source_store) {
            (Ok(source), source_store) => Ok((source, source_store)),
            (Err(error), Some(source_store)) => with_shutdown(&source_store, Err(error)).await,
            (Err(error), None) => Err(error),
        }
    }
}

/// `ethrex archive merge-eras`.
#[derive(Parser)]
pub struct MergeErasCommand {
    /// The eras' data directories, oldest first: the first runs from genesis, and each next
    /// one from the block the one before it ends at (see `import-era`).
    #[arg(long = "eras", value_name = "DIR", num_args = 2.., required = true)]
    pub eras: Vec<PathBuf>,
    /// The data directory to assemble; must not exist yet.
    #[arg(long = "out-datadir", value_name = "DIR")]
    pub out_datadir: PathBuf,
    /// Low-disk-overhead consuming merge for EthrexDB v6 eras on the same filesystem: moves the
    /// newest era into a fenced staging directory (avoiding copying `ethrexdb.dat` and
    /// `ethrexdb.code`) and prepends older eras newest-to-oldest, deleting each source era only
    /// after its history and archive records are durably committed and verified.
    #[arg(long = "consume-eras", action = ArgAction::SetTrue)]
    pub consume_eras: bool,
    /// Logging and database options.
    #[command(flatten)]
    pub opts: Options,
}

impl MergeErasCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        raise_fd_limit()?;
        let eras: Vec<EraDirs> = self
            .eras
            .iter()
            .map(|dir| EraDirs::of_datadir(dir))
            .collect();
        let out = EraDirs::of_datadir(&self.out_datadir);
        let (backend_override, _) = resolve_archive_backend(&self.opts)?;
        let open = |path: &Path| {
            open_store_with_backend(path, backend_override, other_store_config(&self.opts, None))
        };
        let report = if self.consume_eras {
            merge_eras_consuming(&eras, &out, open).await
        } else {
            merge_eras(&eras, &out, open).await
        }
        .map_err(|error| eyre::eyre!("Failed to merge the eras: {error}"))?;
        println!(
            "{} eras merged into {}: blocks {}..={}, {} archive records and {} blocks, codes and \
             trie nodes copied",
            report.eras_merged,
            self.out_datadir.display(),
            report.lowest_block,
            report.highest_block,
            report.archive_entries_merged,
            report.main_entries_merged
        );
        Ok(())
    }
}

/// One era partition specification passed to `ethrex archive import-parallel --era`:
/// `<from>:<to>:<expected_end_hash>` (when `from == 0`) or
/// `<from>:<to>:<expected_end_hash>:<checkpoint_dir>` (when `from > 0`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EraSpec {
    pub from: u64,
    pub to: u64,
    pub expected_end_hash: H256,
    pub checkpoint: Option<PathBuf>,
}

fn parse_era_spec(text: &str) -> Result<EraSpec, String> {
    let mut parts = text.splitn(4, ':');
    let from_str = parts
        .next()
        .ok_or_else(|| "missing <from> in --era spec".to_string())?;
    let to_str = parts
        .next()
        .ok_or_else(|| "missing <to> in --era spec".to_string())?;
    let hash_str = parts
        .next()
        .ok_or_else(|| "missing <expected_end_hash> in --era spec".to_string())?;
    let checkpoint = parts.next().filter(|s| !s.is_empty()).map(PathBuf::from);
    let from = from_str
        .parse::<u64>()
        .map_err(|e| format!("invalid <from> block '{from_str}': {e}"))?;
    let to = to_str
        .parse::<u64>()
        .map_err(|e| format!("invalid <to> block '{to_str}': {e}"))?;
    if to <= from {
        return Err(format!("era end {to} must be greater than start {from}"));
    }
    let expected_end_hash = parse_block_hash(hash_str)?;
    if from == 0 && checkpoint.is_some() {
        return Err("genesis era (from=0) must not specify a checkpoint directory".to_string());
    }
    if from > 0 && checkpoint.is_none() {
        return Err(format!(
            "non-genesis era (from={from}) requires :<checkpoint_dir> in --era spec"
        ));
    }
    Ok(EraSpec {
        from,
        to,
        expected_end_hash,
        checkpoint,
    })
}

/// `ethrex archive import-parallel`.
///
/// Orchestrates multiple consecutive `ethrex archive import-era` workers on a single machine
/// with explicit per-worker CPU and RAM caps, then merges and cryptographically verifies the
/// resulting archive. Every era requires an independently trusted `--era ...:<expected_end_hash>`
/// anchor and (for non-genesis eras) a verified state checkpoint directory.
#[derive(Parser)]
pub struct ImportParallelCommand {
    /// Era specifications, oldest first: `<from>:<to>:<expected_end_hash>` for genesis (`from=0`)
    /// and `<from>:<to>:<expected_end_hash>:<checkpoint_dir>` for each subsequent era.
    #[arg(
        long = "era",
        value_name = "FROM:TO:END_HASH[:CHECKPOINT]",
        value_parser = parse_era_spec,
        required = true,
        action = ArgAction::Append,
        num_args = 1..
    )]
    pub eras: Vec<EraSpec>,
    /// Working directory holding isolated per-era datadirs (`era-0`, `era-1`, ...).
    #[arg(long = "work-dir", value_name = "DIR")]
    pub work_dir: PathBuf,
    /// Final merged node data directory (must not exist yet).
    #[arg(long = "out-datadir", value_name = "DIR")]
    pub out_datadir: PathBuf,
    /// Directory of `.era1` files.
    #[arg(long = "era1-dir", value_name = "DIR")]
    pub era1_dir: Option<PathBuf>,
    /// Directory of `.erae` files (pre-Merge and post-Merge).
    #[arg(
        long = "erae-dir",
        value_name = "DIR",
        conflicts_with_all = ["blocks_file", "source_datadir"]
    )]
    pub erae_dir: Option<PathBuf>,
    /// RLP block file or directory of `.rlp` files.
    #[arg(
        long = "blocks-file",
        value_name = "PATH",
        conflicts_with = "source_datadir"
    )]
    pub blocks_file: Option<PathBuf>,
    /// Another stopped node's data directory holding canonical blocks.
    #[arg(long = "source-datadir", value_name = "DIR")]
    pub source_datadir: Option<PathBuf>,
    /// Trusted era1 accumulator roots file.
    #[arg(long = "era1.accumulators", value_name = "FILE")]
    pub accumulators: Option<PathBuf>,
    /// Maximum concurrent era worker processes (defaults to 2 for single-machine safety).
    #[arg(long = "workers", value_name = "COUNT", default_value_t = 2)]
    pub workers: usize,
    /// Per-worker EthrexDB state cache budget in bytes (defaults to 4 GiB when workers >= 2).
    #[arg(long = "ethrexdb-cache-bytes", value_name = "BYTES")]
    pub ethrexdb_cache_bytes: Option<u64>,
    /// Per-worker Rayon & EthrexDB CPU worker thread cap.
    #[arg(long = "cpu-workers", value_name = "THREADS")]
    pub cpu_workers: Option<usize>,
    /// Blocks per import pipeline batch (defaults to 1024 to amortize EthrexDB v6 checkpoints).
    #[arg(long = "batch-size", value_name = "BLOCKS", default_value_t = 1024)]
    pub batch_size: usize,
    /// Use low-disk-overhead consuming merge (`--consume-eras`) on EthrexDB v6.
    #[arg(long = "consume-eras", action = ArgAction::SetTrue)]
    pub consume_eras: bool,
    /// Number of sampled blocks to cryptographically verify after merge (0 = every block).
    #[arg(long = "verify-sample", value_name = "COUNT", default_value_t = DEFAULT_VERIFY_SAMPLE)]
    pub verify_sample: u64,
    /// Skip post-merge `archive verify`.
    #[arg(long = "skip-verify", action = ArgAction::SetTrue)]
    pub skip_verify: bool,
    /// Network, storage backend, archive mode, stride, cache, and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl ImportParallelCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        if self.era1_dir.is_none()
            && self.erae_dir.is_none()
            && self.blocks_file.is_none()
            && self.source_datadir.is_none()
        {
            return Err(eyre::eyre!(
                "import-parallel needs a block source: give --era1-dir, --erae-dir, --blocks-file or --source-datadir"
            ));
        }
        if self.eras.len() < 2 {
            return Err(eyre::eyre!(
                "import-parallel requires at least 2 contiguous --era specifications"
            ));
        }
        let network = get_network(&self.opts);
        let (backend_override, requested_backend) = resolve_archive_backend(&self.opts)?;
        check_backend_archive_mode(requested_backend, self.opts.archive_mode)?;
        // The workers get some of these settings replaced: a malformed one would only show in the
        // merge, once they are done.
        ethrex_storage::validate_ethrexdb_io_config(&self.opts.ethrexdb_config)?;
        let final_effective_out =
            compute_effective_datadir(&self.out_datadir, &network, self.opts.dev);
        let resuming_post_publish =
            self.consume_eras && final_effective_out.join(CONSUME_MERGE_STATE_FILE).exists();
        if final_effective_out.exists() && !resuming_post_publish {
            return Err(eyre::eyre!(
                "output datadir {} already exists",
                final_effective_out.display()
            ));
        }

        // Validate contiguous era partition, stride alignment, and checkpoint manifests BEFORE
        // spawning any worker.
        if self.eras[0].from != 0 {
            return Err(eyre::eyre!(
                "first --era must start at block 0 (genesis), got {}",
                self.eras[0].from
            ));
        }
        let stride = (self.opts.archive_mode == ArchiveMode::Sparse).then_some(
            self.opts
                .archive_trie_stride
                .unwrap_or(ethrex_archive::DEFAULT_TRIE_CHECKPOINT_STRIDE),
        );
        for (idx, era) in self.eras.iter().enumerate() {
            if idx > 0 {
                let prev = &self.eras[idx - 1];
                if era.from != prev.to {
                    return Err(eyre::eyre!(
                        "era {idx} starts at {}, expected previous era end {}",
                        era.from,
                        prev.to
                    ));
                }
                if let Some(s) = stride
                    && s > 0
                    && !era.from.is_multiple_of(s)
                {
                    return Err(eyre::eyre!(
                        "sparse archive era {idx} start {} must be a multiple of trie stride {s}",
                        era.from
                    ));
                }
                let ckpt_dir = era.checkpoint.as_ref().ok_or_else(|| {
                    eyre::eyre!("non-genesis era {idx} requires a checkpoint directory")
                })?;
                let ckpt_manifest = ethrex_archive::era_parallel::CheckpointManifest::read(
                    ckpt_dir,
                )
                .map_err(|e| {
                    eyre::eyre!(
                        "failed to read checkpoint manifest in {}: {e}",
                        ckpt_dir.display()
                    )
                })?;
                if ckpt_manifest.block_number != era.from
                    || ckpt_manifest.block_hash != prev.expected_end_hash
                {
                    return Err(eyre::eyre!(
                        "checkpoint in {} is for block {} ({:#x}), expected block {} ({:#x})",
                        ckpt_dir.display(),
                        ckpt_manifest.block_number,
                        ckpt_manifest.block_hash,
                        era.from,
                        prev.expected_end_hash
                    ));
                }
            }
        }

        std::fs::create_dir_all(&self.work_dir).map_err(|e| {
            eyre::eyre!(
                "failed to create work directory {}: {e}",
                self.work_dir.display()
            )
        })?;

        let concurrency = self.workers.clamp(1, self.eras.len());
        if self.source_datadir.is_some() && concurrency > 1 {
            return Err(eyre::eyre!(
                "--source-datadir opens a writable database handle and cannot be shared across \
                 {concurrency} concurrent workers; pass --workers 1 or use --era1-dir/--erae-dir/--blocks-file"
            ));
        }
        let avail_cpus = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(4);
        let worker_threads = self
            .cpu_workers
            .unwrap_or_else(|| (avail_cpus / concurrency).clamp(2, 4));
        let worker_ethrexdb_cache = self.ethrexdb_cache_bytes.unwrap_or_else(|| {
            let share: u64 = if concurrency >= 2 { 4 << 30 } else { 8 << 30 };
            self.opts
                .ethrexdb_config
                .cache_bytes
                .map_or(share, |configured| share.min(configured as u64))
        });
        let worker_code_cache = self
            .opts
            .code_cache_size
            .unwrap_or(512 * 1024 * 1024)
            .min(512 * 1024 * 1024);
        let worker_rocks_cache = self
            .opts
            .rocksdb_block_cache_size
            .unwrap_or(512 * 1024 * 1024);

        let exe = std::env::current_exe()
            .map_err(|e| eyre::eyre!("failed to locate current ethrex executable: {e}"))?;
        let total_start = Instant::now();
        let exec_start = Instant::now();
        info!(
            eras = self.eras.len(),
            workers = concurrency,
            worker_threads,
            worker_ethrexdb_cache_mib = worker_ethrexdb_cache / (1024 * 1024),
            backend = requested_backend,
            mode = %self.opts.archive_mode,
            consume_eras = self.consume_eras,
            "Starting parallel era archive import"
        );

        let worker_batch_size = self.batch_size.clamp(64, 4096);
        let bootstrap_lock_path = self.work_dir.join(".bootstrap.lock");
        let resuming_consume_merge =
            self.consume_eras && has_pending_consume_merge(&final_effective_out);
        let mut worker_times = Vec::with_capacity(self.eras.len());
        // Answered until the end: once there is a handler, `SIGTERM` and Ctrl-C do nothing else.
        let cancel = CancellationToken::new();
        let _signal = AbortOnDropHandle::new(cancel_on_shutdown_signal(
            &cancel,
            "Asked to stop: ending the era workers, or the merge before its next era",
        )?);
        let exec_elapsed = if resuming_consume_merge {
            info!(
                out = %final_effective_out.display(),
                "Detected interrupted consuming merge staging journal; skipping era workers and resuming merge"
            );
            Duration::ZERO
        } else {
            let cpu_masks = detect_disjoint_cpu_masks(concurrency);
            let (slot_tx, slot_rx) = tokio::sync::mpsc::channel::<usize>(concurrency);
            for slot in 0..concurrency {
                let _ = slot_tx.try_send(slot);
            }
            let slot_rx = Arc::new(tokio::sync::Mutex::new(slot_rx));
            let settings = Arc::new(EraWorkerSettings::new(
                &self.opts.ethrexdb_config,
                &self.work_dir,
                worker_ethrexdb_cache,
                requested_backend,
            )?);
            let mut join_set = tokio::task::JoinSet::new();
            let network_arg: std::ffi::OsString = match &network {
                ethrex_config::networks::Network::GenesisPath(path) => {
                    path.as_os_str().to_os_string()
                }
                other => std::ffi::OsString::from(other.to_string()),
            };
            let is_dev = self.opts.dev;
            let explicit_network = self.opts.network.is_some();
            let archive_mode_str = self.opts.archive_mode.to_string();
            let log_level_str = self.opts.log_level.to_string();
            for (idx, era) in self.eras.iter().cloned().enumerate() {
                let slot_tx = slot_tx.clone();
                let slot_rx = Arc::clone(&slot_rx);
                let cpu_masks = cpu_masks.clone();
                let bootstrap_lock_path = bootstrap_lock_path.clone();
                let cancel = cancel.clone();
                let exe = exe.clone();
                let era_datadir = self.work_dir.join(format!("era-{idx}"));
                let era1_dir = self.era1_dir.clone();
                let erae_dir = self.erae_dir.clone();
                let blocks_file = self.blocks_file.clone();
                let source_datadir = self.source_datadir.clone();
                let accumulators = self.accumulators.clone();
                let network_arg = network_arg.clone();
                let archive_mode_str = archive_mode_str.clone();
                let log_level_str = log_level_str.clone();
                let stride = self.opts.archive_trie_stride;
                let requested_backend = requested_backend.to_string();
                let settings = Arc::clone(&settings);

                join_set.spawn(async move {
                    let worker_slot = tokio::select! {
                        s = async { slot_rx.lock().await.recv().await } => {
                            s.ok_or_else(|| eyre::eyre!("worker slot pool closed"))?
                        }
                        _ = cancel.cancelled() => return Err(eyre::eyre!("era {idx} cancelled before start")),
                    };
                    struct SlotGuard {
                        slot: usize,
                        tx: tokio::sync::mpsc::Sender<usize>,
                    }
                    impl Drop for SlotGuard {
                        fn drop(&mut self) {
                            let _ = self.tx.try_send(self.slot);
                        }
                    }
                    let _slot_guard = SlotGuard {
                        slot: worker_slot,
                        tx: slot_tx,
                    };
                    let cpu_mask = cpu_masks.get(worker_slot).cloned();
                    let started = Instant::now();
                    info!(
                        era = idx,
                        slot = worker_slot,
                        cpu_mask = ?cpu_mask,
                        from = era.from,
                        to = era.to,
                        datadir = %era_datadir.display(),
                        "Launching era worker"
                    );
                    let mut cmd = if let Some(ref mask) = cpu_mask {
                        let mut c = tokio::process::Command::new("taskset");
                        c.arg("-c").arg(mask).arg(&exe);
                        c
                    } else {
                        tokio::process::Command::new(&exe)
                    };
                    cmd.kill_on_drop(true);
                    cmd.stdin(std::process::Stdio::piped());
                    cmd.env("ETHREX_EXIT_ON_STDIN_EOF", "1");
                    settings.apply(&mut cmd);
                    cmd.arg("archive").arg("import-era");
                    if explicit_network || !is_dev {
                        cmd.arg("--network").arg(&network_arg);
                    }
                    if is_dev {
                        cmd.arg("--dev");
                    }
                    cmd.arg("--datadir")
                        .arg(&era_datadir)
                        .arg("--storage-backend")
                        .arg(&requested_backend)
                        .arg("--archive.mode")
                        .arg(&archive_mode_str)
                        .arg("--from")
                        .arg(era.from.to_string())
                        .arg("--to")
                        .arg(era.to.to_string())
                        .arg("--expected-end-hash")
                        .arg(format!("{:#x}", era.expected_end_hash))
                        .arg("--code-cache-size")
                        .arg(worker_code_cache.to_string())
                        .arg("--rocksdb.block-cache-size")
                        .arg(worker_rocks_cache.to_string())
                        .arg("--log.level")
                        .arg(&log_level_str);
                    if let Some(s) = stride {
                        cmd.arg("--archive.trie-stride").arg(s.to_string());
                    }
                    if let Some(ref ckpt) = era.checkpoint {
                        cmd.arg("--checkpoint").arg(ckpt);
                    }
                    if let Some(ref d) = era1_dir {
                        cmd.arg("--era1-dir").arg(d);
                    }
                    if let Some(ref d) = erae_dir {
                        cmd.arg("--erae-dir").arg(d);
                    }
                    if let Some(ref f) = blocks_file {
                        cmd.arg("--blocks-file").arg(f);
                    }
                    if let Some(ref d) = source_datadir {
                        cmd.arg("--source-datadir").arg(d);
                    }
                    if let Some(ref a) = accumulators {
                        cmd.arg("--era1.accumulators").arg(a);
                    }

                    // Explicit per-worker resource caps so parallel processes do not oversubscribe
                    // CPU cores or OOM host RAM, plus machine-wide bootstrap lock serialization.
                    cmd.env("RAYON_NUM_THREADS", worker_threads.to_string())
                        .env("TOKIO_WORKER_THREADS", "2")
                        .env("ETHREXDB_CPU_WORKERS", worker_threads.to_string())
                        .env("ETHREX_IMPORT_BATCH_SIZE", worker_batch_size.to_string())
                        .env("ETHREX_BOOTSTRAP_LOCK_PATH", &bootstrap_lock_path);

                    let mut child = cmd
                        .spawn()
                        .map_err(|e| eyre::eyre!("failed to spawn era {idx} worker: {e}"))?;
                    // Keep the write end of the child's stdin pipe alive for the entire duration of
                    // this worker; if the orchestrator dies or cancels, EOF terminates the worker.
                    let _stdin_guard = child.stdin.take();
                    let status = tokio::select! {
                        res = child.wait() => res.map_err(|e| eyre::eyre!("era {idx} wait failed: {e}"))?,
                        _ = cancel.cancelled() => {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            return Err(eyre::eyre!("era {idx} cancelled"));
                        }
                    };
                    if !status.success() {
                        return Err(eyre::eyre!(
                            "era {idx} ({}..={}) exited with status {status}",
                            era.from,
                            era.to
                        ));
                    }
                    let elapsed = started.elapsed();
                    info!(
                        era = idx,
                        from = era.from,
                        to = era.to,
                        elapsed_s = format!("{:.2}", elapsed.as_secs_f64()),
                        "Era worker completed"
                    );
                    Ok::<(usize, Duration), eyre::Error>((idx, elapsed))
                });
            }

            while let Some(res) = join_set.join_next().await {
                match res {
                    Ok(Ok(done)) => worker_times.push(done),
                    Ok(Err(err)) => {
                        cancel.cancel();
                        while join_set.join_next().await.is_some() {}
                        return Err(err);
                    }
                    Err(join_err) => {
                        cancel.cancel();
                        while join_set.join_next().await.is_some() {}
                        return Err(eyre::eyre!("era worker task panicked: {join_err}"));
                    }
                }
            }
            worker_times.sort_by_key(|(idx, _)| *idx);
            exec_start.elapsed()
        };
        if cancel.is_cancelled() {
            return Err(eyre::eyre!(
                "asked to stop before the merge; the eras that are done are in {}",
                self.work_dir.display()
            ));
        }

        // Merge all completed eras into the final datadir.
        let merge_start = Instant::now();
        raise_fd_limit()?;
        let era_dirs: Vec<EraDirs> = (0..self.eras.len())
            .map(|idx| {
                let raw = self.work_dir.join(format!("era-{idx}"));
                let eff = compute_effective_datadir(&raw, &network, self.opts.dev);
                EraDirs::of_datadir(&eff)
            })
            .collect();
        let out_dirs = EraDirs::of_datadir(&final_effective_out);
        let report = self
            .merge(&cancel, &era_dirs, &out_dirs, backend_override)
            .await?;
        if self.consume_eras {
            for idx in 0..self.eras.len() {
                let raw = self.work_dir.join(format!("era-{idx}"));
                let _ = std::fs::remove_dir(&raw);
            }
            let _ = std::fs::remove_file(&bootstrap_lock_path);
        }
        let merge_elapsed = merge_start.elapsed();

        // Post-merge cryptographic verification.
        let verify_start = Instant::now();
        if !self.skip_verify {
            self.verify_merged(&cancel, report.highest_block).await?;
        }
        let verify_elapsed = verify_start.elapsed();
        let total_elapsed = total_start.elapsed();

        println!(
            "parallel archive complete in {}: blocks {}..={} ({} eras, workers={}) | \
             exec={:.2}s merge={:.2}s verify={:.2}s total={:.2}s | {} archive records, {} main entries",
            final_effective_out.display(),
            report.lowest_block,
            report.highest_block,
            report.eras_merged,
            concurrency,
            exec_elapsed.as_secs_f64(),
            merge_elapsed.as_secs_f64(),
            verify_elapsed.as_secs_f64(),
            total_elapsed.as_secs_f64(),
            report.archive_entries_merged,
            report.main_entries_merged
        );
        Ok(())
    }

    /// Merges the eras in `era_dirs`, which are done, into `out_dirs`. Once `cancel` is cancelled it
    /// opens no other of them, and ends as with any other error: the databases that are open are
    /// shut down, and a consuming merge goes on from there when it is run again.
    async fn merge(
        &self,
        cancel: &CancellationToken,
        era_dirs: &[EraDirs],
        out_dirs: &EraDirs,
        backend_override: Option<&'static str>,
    ) -> eyre::Result<MergeReport> {
        let open = |path: &Path| {
            if cancel.is_cancelled() && era_dirs.iter().any(|era| era.db == path) {
                return Err(StoreError::Custom(format!(
                    "asked to stop before the era in {}",
                    path.display()
                )));
            }
            open_store_with_backend(path, backend_override, other_store_config(&self.opts, None))
        };
        let expected_eras: Vec<(u64, u64, H256)> = self
            .eras
            .iter()
            .map(|e| (e.from, e.to, e.expected_end_hash))
            .collect();
        if self.consume_eras {
            merge_eras_consuming_checked(era_dirs, out_dirs, Some(&expected_eras), open).await
        } else {
            merge_eras(era_dirs, out_dirs, open).await
        }
        .map_err(|error| eyre::eyre!("Failed to merge parallel eras: {error}"))
    }

    /// Checks a sample of the blocks up to `highest_block` in the merged archive, until `cancel` is
    /// cancelled, which is an error too.
    async fn verify_merged(
        &self,
        cancel: &CancellationToken,
        highest_block: u64,
    ) -> eyre::Result<()> {
        let mut verify_opts = self.opts.clone();
        verify_opts.datadir = self.out_datadir.clone();
        verify_opts.ethrexdb_config.own_code_slab = true;
        let (store, _archive, _) = open_settled_for_inspection(&verify_opts).await?;
        let options = VerifyOptions {
            from: 0,
            to: highest_block,
            sample: self.verify_sample,
            full_trie: false,
        };
        let verified = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(eyre::eyre!(
                "asked to stop before the end of the verification: the eras are merged, and \
                 `ethrex archive verify` checks the result"
            )),
            report = verify_archive(&store, &options) => report.map_err(Into::into),
        };
        let vreport = with_shutdown(&store, verified).await?;
        if !vreport.is_ok() {
            return Err(eyre::eyre!(
                "post-merge archive verification failed on {} of {} checked blocks",
                vreport.failures.len(),
                vreport.blocks.len()
            ));
        }
        info!(
            checked = vreport.blocks.len(),
            proofs = vreport.proofs_checked,
            "Post-merge archive verification passed"
        );
        Ok(())
    }
}

/// What the era workers of `import-parallel` take from the `[storage.ethrexdb]` settings.
struct EraWorkerSettings {
    /// A configuration file with those settings, but for the node's bytecode file. The environment
    /// goes on winning over them in a worker, which inherits it.
    config: PathBuf,
    /// The share of the host each worker gets. The settings may lower it, but not raise it: they
    /// size one node, and the workers run at once.
    env: Vec<(&'static str, String)>,
}

impl EraWorkerSettings {
    fn new(
        ethrexdb: &EthrexDbConfig,
        work_dir: &Path,
        cache_bytes: u64,
        requested_backend: &str,
    ) -> eyre::Result<Self> {
        let config = work_dir.join("era-worker.toml");
        std::fs::write(&config, ethrexdb_toml_for_another_database(ethrexdb)?)
            .map_err(|e| eyre::eyre!("failed to write {}: {e}", config.display()))?;
        let at_most =
            |configured: Option<usize>, share: usize| configured.unwrap_or(share).min(share);
        let mut env = vec![
            ("ETHREXDB_WORKERS", at_most(ethrexdb.workers, 2).to_string()),
            ("ETHREXDB_CACHE_BYTES", cache_bytes.to_string()),
            (
                "ETHREXDB_FLAT_CACHE_MIB",
                at_most(ethrexdb.flat_cache_mib, 1024).to_string(),
            ),
        ];
        // Eras keep their bytecode in a file of their own unless told otherwise.
        if requested_backend == "ethrexdb"
            && ethrexdb.code_slab.is_none()
            && std::env::var_os("ETHREXDB_CODE_SLAB").is_none()
        {
            env.push(("ETHREXDB_CODE_SLAB", "1".to_string()));
        }
        Ok(Self { config, env })
    }

    /// Adds the settings to `cmd`, the worker's program with no argument yet.
    fn apply(&self, cmd: &mut tokio::process::Command) {
        cmd.arg("--config")
            .arg(&self.config)
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .env_remove("ETHREXDB_CODE_SLAB_PATH");
    }
}

/// Partitions physical CPU cores (keeping SMT siblings together) into `workers` disjoint Linux
/// `taskset -c` masks so parallel era workers do not contend for the same physical execution cores.
/// Returns an empty vector on non-Linux hosts, when `workers < 2`, when `taskset` is absent, or
/// when fewer than `workers` physical cores are detected.
fn detect_disjoint_cpu_masks(workers: usize) -> Vec<String> {
    if workers < 2 || !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let taskset_ok = std::process::Command::new("taskset")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !taskset_ok {
        return Vec::new();
    }
    // If `/proc/self/status` cannot be read or parsed (restricted cpuset/container), disable
    // explicit `taskset` pinning cleanly rather than generating masks with disallowed CPUs.
    let Some(allowed_cpus) = parse_linux_cpus_allowed() else {
        return Vec::new();
    };
    let mut by_core: std::collections::BTreeMap<(u32, u32), Vec<u32>> =
        std::collections::BTreeMap::new();
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(cpu_str) = name_str.strip_prefix("cpu") else {
            continue;
        };
        let Ok(cpu_id) = cpu_str.parse::<u32>() else {
            continue;
        };
        if !allowed_cpus.contains(&cpu_id) {
            continue;
        }
        let topo = entry.path().join("topology");
        let Ok(core_str) = std::fs::read_to_string(topo.join("core_id")) else {
            continue;
        };
        let Ok(core_id) = core_str.trim().parse::<u32>() else {
            continue;
        };
        let pkg_id = std::fs::read_to_string(topo.join("physical_package_id"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        by_core.entry((pkg_id, core_id)).or_default().push(cpu_id);
    }
    let mut cores: Vec<Vec<u32>> = by_core
        .into_values()
        .map(|mut cpus| {
            cpus.sort_unstable();
            cpus
        })
        .collect();
    cores.sort_by_key(|cpus| cpus.first().copied().unwrap_or(u32::MAX));
    partition_physical_cores_to_masks(&cores, workers)
}

fn parse_linux_cpus_allowed() -> Option<std::collections::HashSet<u32>> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status
        .lines()
        .find(|l| l.starts_with("Cpus_allowed_list:"))?;
    let list = line.split_once(':')?.1.trim();
    parse_cpu_list(list)
}

fn parse_cpu_list(list: &str) -> Option<std::collections::HashSet<u32>> {
    let mut allowed = std::collections::HashSet::new();
    for part in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some((a, b)) = part.split_once('-') {
            let lo: u32 = a.trim().parse().ok()?;
            let hi: u32 = b.trim().parse().ok()?;
            if lo > hi {
                return None;
            }
            for cpu in lo..=hi {
                allowed.insert(cpu);
            }
        } else {
            allowed.insert(part.parse().ok()?);
        }
    }
    (!allowed.is_empty()).then_some(allowed)
}

fn partition_physical_cores_to_masks(cores: &[Vec<u32>], workers: usize) -> Vec<String> {
    if workers < 2 || cores.len() < workers {
        return Vec::new();
    }
    let base = cores.len() / workers;
    let extra = cores.len() % workers;
    let mut masks = Vec::with_capacity(workers);
    let mut start = 0usize;
    for w in 0..workers {
        let len = base + usize::from(w < extra);
        let mut cpus: Vec<u32> = cores[start..start + len]
            .iter()
            .flat_map(|c| c.iter().copied())
            .collect();
        cpus.sort_unstable();
        let mask = cpus
            .into_iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(",");
        masks.push(mask);
        start += len;
    }
    masks
}

/// `ethrex archive backfill-join`.
#[derive(Parser)]
pub struct BackfillJoinCommand {
    /// Data directory holding the verified backfill database and archive covering `0..=pivot`.
    #[arg(long = "backfill-datadir", value_name = "DIR")]
    pub backfill_datadir: PathBuf,
    /// Path to the backfill archive directory if it does not live at `<backfill-datadir>/archive`.
    #[arg(long = "backfill-archive-dir", value_name = "DIR")]
    pub backfill_archive_dir: Option<PathBuf>,
    /// Target SnapSynced node's network, data directory, archive and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl BackfillJoinCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        let (target_store, target_archive, target_archive_path) =
            open_settled_for_inspection(&self.opts).await?;
        let joined = self
            .join(&target_store, &target_archive, &target_archive_path)
            .await;
        with_shutdown(&target_store, joined).await
    }

    /// Joins the history to `target_archive` and its database `target_store`, which the caller
    /// shuts down.
    async fn join(
        &self,
        target_store: &Store,
        target_archive: &Arc<RocksDbArchiveStore>,
        target_archive_path: &Path,
    ) -> eyre::Result<()> {
        let pivot_base = match target_archive.pivot_base()? {
            Some(base) => base,
            None => {
                if target_archive.oldest_archived_block()? == Some(0) {
                    // Recover ONLY when both markers agree on the same completed join identity:
                    // - Identity-bound archive marker + matching main-store marker: publish
                    //   `(earliest=0, tx_index_floor=0)` and clear both markers.
                    // - Legacy 1-byte `[1u8]` archive marker + main-store marker: independently
                    //   verify `0..=pivot` history in `target_store` before lowering floors.
                    // - Single-sided marker (archive-only OR store-only): NEVER lower floors;
                    //   allow cleanup ONLY if `earliest == 0 && tx_index_floor == Some(0)` are
                    //   already durably published.
                    let archive_pending = target_archive.pending_earliest_floor_state()?;
                    let store_pending = target_store.pending_backfill_join()?;
                    if archive_pending.is_some() || store_pending.is_some() {
                        let finish = async {
                            match (archive_pending, store_pending) {
                                (
                                    Some(ethrex_archive::store::PendingEarliestFloor::Bound(
                                        arch_id,
                                    )),
                                    Some(store_id),
                                ) => {
                                    if (
                                        arch_id.block_number,
                                        arch_id.block_hash,
                                        arch_id.state_root,
                                    ) != store_id
                                    {
                                        return Err(eyre::eyre!(
                                            "pending backfill-join identity mismatch: archive \
                                             recorded pivot ({}, {:#x}, {:#x}) but main database \
                                             recorded ({}, {:#x}, {:#x}); refusing to publish floors",
                                            arch_id.block_number,
                                            arch_id.block_hash,
                                            arch_id.state_root,
                                            store_id.0,
                                            store_id.1,
                                            store_id.2,
                                        ));
                                    }
                                    if target_store.get_block_header(0)?.is_none() {
                                        return Err(eyre::eyre!(
                                            "pending backfill-join earliest-floor repair failed: genesis header missing in main database"
                                        ));
                                    }
                                    target_store.publish_backfill_history_bounds(0, 0).await?;
                                    target_store.flush_all_cfs()?;
                                    target_archive.clear_pending_earliest_floor()?;
                                    target_store.clear_pending_backfill_join()?;
                                }
                                (
                                    Some(ethrex_archive::store::PendingEarliestFloor::Legacy),
                                    Some((pivot_num, pivot_hash, _pivot_root)),
                                ) => {
                                    // Independently verify all historical headers, bodies, receipts,
                                    // and tx locations across `0..=pivot_num` before lowering floors
                                    // for a legacy 1-byte archive marker.
                                    target_store
                                        .verify_history_range_checked(
                                            0,
                                            pivot_num,
                                            pivot_hash,
                                            None,
                                            Some(0),
                                        )
                                        .await?;
                                    target_store.publish_backfill_history_bounds(0, 0).await?;
                                    target_store.flush_all_cfs()?;
                                    target_archive.clear_pending_earliest_floor()?;
                                    target_store.clear_pending_backfill_join()?;
                                }
                                (Some(_arch_only), None) => {
                                    let earliest = target_store.get_earliest_block_number().await?;
                                    let tx_floor = target_store.get_tx_index_floor().await?;
                                    if earliest != 0 || tx_floor != Some(0) {
                                        return Err(eyre::eyre!(
                                            "archive has pending earliest-floor marker without a \
                                             matching main-database backfill-join fence and floors \
                                             are not published (earliest={earliest}, tx_index_floor={tx_floor:?}); \
                                             refusing to lower main-store floors"
                                        ));
                                    }
                                    target_archive.clear_pending_earliest_floor()?;
                                }
                                (None, Some(_store_only)) => {
                                    let earliest = target_store.get_earliest_block_number().await?;
                                    let tx_floor = target_store.get_tx_index_floor().await?;
                                    if earliest != 0 || tx_floor != Some(0) {
                                        return Err(eyre::eyre!(
                                            "main database has pending backfill-join fence without \
                                             a matching archive completion record and floors are \
                                             not published (earliest={earliest}, tx_index_floor={tx_floor:?}); \
                                             refusing to lower floors for uncopied history"
                                        ));
                                    }
                                    target_store.clear_pending_backfill_join()?;
                                }
                                (None, None) => unreachable!(),
                            }
                            println!(
                                "completed pending backfill-join finalization (earliest_block_number=0, tx_index_floor=0) for archive at {}",
                                target_archive_path.display()
                            );
                            Ok(())
                        };
                        return finish.await;
                    }
                    return Err(eyre::eyre!(
                        "archive at {} already covers from genesis (block 0)",
                        target_archive_path.display()
                    ));
                }
                return Err(eyre::eyre!(
                    "archive at {} has no SnapSync pivot base recorded",
                    target_archive_path.display()
                ));
            }
        };

        // Before anything is written, the fence that keeps nodes off the database included.
        target_archive.require_no_segments()?;
        let bf_archive_path = self
            .backfill_archive_dir
            .clone()
            .unwrap_or_else(|| self.backfill_datadir.join("archive"));
        if !has_valid_db(&self.backfill_datadir) {
            return Err(eyre::eyre!(
                "no backfill database at {}",
                self.backfill_datadir.display()
            ));
        }
        if !bf_archive_path.is_dir() {
            return Err(eyre::eyre!(
                "no backfill archive at {}",
                bf_archive_path.display()
            ));
        }
        let bf_archive = Arc::new(
            RocksDbArchiveStore::open_existing(&bf_archive_path).map_err(|error| {
                eyre::eyre!(
                    "Failed to open backfill archive at {}: {error}",
                    bf_archive_path.display()
                )
            })?,
        );
        let (backend_override, _) = resolve_archive_backend(&self.opts)?;
        let genesis = get_network(&self.opts).get_genesis()?;
        let bf_store_config = other_store_config(&self.opts, Some(bf_archive.clone()));
        let mut bf_store =
            open_store_with_backend(&self.backfill_datadir, backend_override, bf_store_config)
                .map_err(|error| {
                    eyre::eyre!(
                        "Failed to open backfill database at {}: {error}",
                        self.backfill_datadir.display()
                    )
                })?;
        let joined = async {
            bf_store
                .add_initial_state(genesis)
                .await
                .map_err(|error| eyre::eyre!("Failed to load backfill database: {error}"))?;

            // Cryptographically verify the backfill store's durable state matches the live
            // archive's recorded SnapSync pivot `(block_number, block_hash, state_root)`.
            let bf_end_state_root = if let Some((bf_num, bf_hash, bf_root)) =
                bf_store.inline_merkle_v2_durable_head_block()
            {
                if bf_num != pivot_base.block_number || bf_hash != pivot_base.block_hash {
                    return Err(eyre::eyre!(
                        "backfill durable head is block {bf_num} ({bf_hash:#x}), expected pivot \
                         block {} ({:#x})",
                        pivot_base.block_number,
                        pivot_base.block_hash
                    ));
                }
                bf_root
            } else {
                let snap = bf_store.disk_snapshot()?;
                if snap.edge_block != Some(pivot_base.block_number)
                    || snap.edge_hash != Some(pivot_base.block_hash)
                {
                    return Err(eyre::eyre!(
                        "backfill disk edge is ({:?}, {:?}), expected pivot block {} ({:#x})",
                        snap.edge_block,
                        snap.edge_hash,
                        pivot_base.block_number,
                        pivot_base.block_hash
                    ));
                }
                snap.view
                    .state_root()
                    .or_else(|| {
                        bf_store
                            .get_block_header(pivot_base.block_number)
                            .ok()
                            .flatten()
                            .map(|h| h.state_root)
                    })
                    .ok_or_else(|| {
                        eyre::eyre!(
                            "backfill database has no header or state_root at pivot block {}",
                            pivot_base.block_number
                        )
                    })?
            };
            if bf_end_state_root != pivot_base.state_root {
                return Err(eyre::eyre!(
                    "backfill state_root {bf_end_state_root:#x} at pivot block {} does not match \
                     target pivot state_root {:#x}",
                    pivot_base.block_number,
                    pivot_base.state_root
                ));
            }
            // Validate archive compatibility and genesis-through-pivot bounds BEFORE mutating
            // the target main database.
            bf_archive.require_no_segments()?;
            if bf_archive.schema() != target_archive.schema()
                || bf_archive.mode() != target_archive.mode()
                || bf_archive.trie_stride() != target_archive.trie_stride()
            {
                return Err(eyre::eyre!(
                    "backfill archive ({}, layout v{}, stride {:?}) does not match target archive \
                     ({}, layout v{}, stride {:?})",
                    bf_archive.mode(),
                    bf_archive.schema().version(),
                    bf_archive.trie_stride(),
                    target_archive.mode(),
                    target_archive.schema().version(),
                    target_archive.trie_stride(),
                ));
            }
            if bf_archive.oldest_archived_block()? != Some(0)
                || bf_archive.highest_archived_block()? != Some(pivot_base.block_number)
            {
                return Err(eyre::eyre!(
                    "backfill archive coverage ({:?}..={:?}) must be exactly 0..={}",
                    bf_archive.oldest_archived_block()?,
                    bf_archive.highest_archived_block()?,
                    pivot_base.block_number
                ));
            }

            // Cryptographically verify every historical header, parent link, body commitment,
            // receipt completeness/root, and transaction index entry across `0..=P` BEFORE
            // writing a single row to the target store or archive.
            bf_store
                .verify_history_range(0, pivot_base.block_number, pivot_base.block_hash)
                .await?;

            // Durably fence live node startup BEFORE mutating the target store or archive so an
            // interrupted join can never expose partial history or confuse frontier reconciliation.
            target_store.set_pending_backfill_join(
                pivot_base.block_number,
                pivot_base.block_hash,
                pivot_base.state_root,
            )?;

            // Import pre-pivot historical blocks, receipts, tx locations, and contract bytecodes
            // (including EthrexDB CodeSlab entries) BEFORE publishing expanded archive bounds,
            // then atomically publish `earliest_block_number=0` + `tx_index_floor=0` once the
            // verified archive join is durable, and clear the outer join fence LAST.
            let main_entries = target_store
                .import_history_from(&bf_store, 0, pivot_base.block_number)
                .await?;
            target_store.flush_code_slab()?;
            target_store.flush_all_cfs()?;

            let archive_entries = target_archive.prepend_verified_backfill(
                &bf_archive,
                bf_end_state_root,
                pivot_base.block_hash,
                pivot_base.state_root,
            )?;
            target_store.publish_backfill_history_bounds(0, 0).await?;
            target_store.flush_all_cfs()?;
            target_archive.clear_pending_earliest_floor()?;
            target_store.clear_pending_backfill_join()?;
            Ok((archive_entries, main_entries))
        }
        .await;
        let (archive_entries, main_entries) = with_shutdown(&bf_store, joined).await?;

        let highest = target_archive.highest_archived_block()?;
        println!(
            "verified backfill 0..={} joined into {}: {} archive records and {} history/code \
             entries imported; archive now serves 0..={}",
            pivot_base.block_number,
            target_archive_path.display(),
            archive_entries,
            main_entries,
            highest.map_or_else(|| pivot_base.block_number.to_string(), |h| h.to_string())
        );
        Ok(())
    }
}

/// `ethrex archive anchor-pivot`.
#[derive(Parser)]
pub struct AnchorPivotCommand {
    /// Network, data directory, archive mode/stride and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl AnchorPivotCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        let opts = &self.opts;
        let network = get_network(opts);
        let datadir = settled_datadir(opts, &network)?;
        if is_memory_datadir(&datadir) || !has_valid_db(&datadir) {
            return Err(eyre::eyre!("no database at {}", datadir.display()));
        }
        let (backend_override, requested_backend) = resolve_archive_backend(opts)?;
        if requested_backend != "ethrexdb" {
            return Err(eyre::eyre!(
                "anchor-pivot requires --storage-backend ethrexdb (got {requested_backend})"
            ));
        }
        check_backend_archive_mode(requested_backend, opts.archive_mode)?;
        let archive_dir = archive_path(opts, &datadir)?;
        if archive_dir.exists()
            && std::fs::read_dir(&archive_dir)
                .map_err(|e| eyre::eyre!("failed to inspect {}: {e}", archive_dir.display()))?
                .next()
                .is_some()
        {
            return Err(eyre::eyre!(
                "refusing to anchor into non-empty archive directory {}; move or back it up first",
                archive_dir.display()
            ));
        }
        raise_fd_limit()?;
        let mut store =
            open_store_with_backend(&datadir, backend_override, store_config(opts, None))
                .map_err(|error| eyre::eyre!("Failed to open the database: {error}"))?;
        let body = async {
            store
                .set_chain_config(&network.get_genesis()?.config)
                .await?;
            store.load_initial_state().await?;
            let archive = open_archive_store(opts, &archive_dir)?;
            crate::labs_self_heal::record_archive_attached(&datadir)?;
            let (block_number, block_hash, state_root) =
                store.anchor_archive_at_current_head(&archive)?;
            println!(
                "anchored {} archive at {} to block {} ({:#x}, state {:#x})",
                archive.mode(),
                archive_dir.display(),
                block_number,
                block_hash,
                state_root
            );
            Ok(())
        }
        .await;
        with_shutdown(&store, body).await
    }
}

/// `ethrex archive export-bootstrap`.
#[derive(Parser)]
pub struct ExportBootstrapCommand {
    /// Destination directory where the compact bootstrap RocksDB sidecar is written (must be empty).
    #[arg(long = "output", value_name = "DIR")]
    pub output: PathBuf,
    /// Exact durable block height `D` to export headers (`0..=D`) and chain metadata for.
    #[arg(long = "block", value_name = "NUMBER")]
    pub block: u64,
    /// Optional expected canonical block hash at `--block` (fail-closed check).
    #[arg(long = "expected-hash", value_name = "HASH", value_parser = parse_block_hash)]
    pub expected_hash: Option<H256>,
    /// Optional expected canonical state root at `--block` (fail-closed check).
    #[arg(long = "expected-state-root", value_name = "HASH", value_parser = parse_block_hash)]
    pub expected_state_root: Option<H256>,
    /// Network, source datadir, and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl ExportBootstrapCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        let opts = &self.opts;
        let network = get_network(opts);
        let genesis = network.get_genesis()?;
        let genesis_hash = genesis.get_block().hash();
        let datadir = settled_datadir(opts, &network)?;
        if is_memory_datadir(&datadir) || !has_valid_db(&datadir) {
            return Err(eyre::eyre!("no database at {}", datadir.display()));
        }
        raise_fd_limit()?;
        let net_name = network.to_string();
        let out = self.output.clone();
        let blk = self.block;
        let exp_hash = self.expected_hash;
        let exp_root = self.expected_state_root;
        let cfg = genesis.config;
        let meta = tokio::task::spawn_blocking(move || {
            ethrex_archive::snapshot_sync::export_bootstrap_sidecar(
                &datadir,
                &out,
                &net_name,
                &cfg,
                genesis_hash,
                blk,
                exp_hash,
                exp_root,
            )
        })
        .await??;
        println!(
            "exported verified bootstrap at {} (blocks {}..={}, hash {:#x}, state {:#x}, \
             headers={}, bodies={}, receipts={}, legacy_codes={})",
            self.output.display(),
            meta.from_block,
            meta.to_block,
            meta.block_hash,
            meta.state_root,
            meta.headers_exported,
            meta.bodies_exported,
            meta.receipts_exported,
            meta.legacy_codes_exported
        );
        Ok(())
    }
}

/// `ethrex archive snapshot-sync`.
#[derive(Parser)]
pub struct SnapshotSyncCommand {
    /// Remote HTTP(S) or `file://` URL of the snapshot `manifest.json`.
    #[arg(long = "manifest-url", value_name = "URL")]
    pub manifest_url: String,
    /// Optional pinned SHA-256 hex digest of `manifest.json` (fail-closed).
    #[arg(long = "manifest-sha256", value_name = "HEX")]
    pub manifest_sha256: Option<String>,
    /// Optional target durable block height in the manifest (defaults to latest complete snapshot).
    #[arg(long = "target-block", value_name = "NUMBER")]
    pub target_block: Option<u64>,
    /// Logical starting fork for historical archive segments (e.g. `genesis`, `merge`, `shanghai`,
    /// `cancun`, `pectra`, `osaka`). Mutually exclusive with `--from-block`.
    #[arg(long = "from-fork", value_name = "FORK", conflicts_with = "from_block")]
    pub from_fork: Option<String>,
    /// Explicit starting block for historical archive segments (defaults to `0`).
    #[arg(long = "from-block", value_name = "NUMBER")]
    pub from_block: Option<u64>,
    /// Restore live state + code + bootstrap only (anchoring a fresh archive at the snapshot tip
    /// without downloading historical archive segments).
    #[arg(long = "state-only", default_value_t = false)]
    pub state_only: bool,
    /// Chain-history download & verification profile (`none`, `cl-window`, `all`, `<N>epochs`,
    /// or `from-fork:<fork>`). Requires a v2 manifest with `chain_history_segments` when not
    /// `none`.
    #[arg(long = "history", value_name = "PROFILE", default_value = "none")]
    pub history: String,
    /// Optional expected block hash at the restored durable tip (fail-closed).
    #[arg(long = "expected-hash", value_name = "HASH", value_parser = parse_block_hash)]
    pub expected_hash: Option<H256>,
    /// Optional expected state root at the restored durable tip (fail-closed).
    #[arg(long = "expected-state-root", value_name = "HASH", value_parser = parse_block_hash)]
    pub expected_state_root: Option<H256>,
    /// Concurrent HTTP Range workers per artifact (default 8).
    #[arg(
        long = "concurrency",
        value_name = "N",
        default_value_t = ethrex_archive::snapshot_sync::DEFAULT_DOWNLOAD_CONCURRENCY
    )]
    pub concurrency: usize,
    /// HTTP Range chunk size in MiB, from 1 to 32 (default 16).
    #[arg(long = "chunk-mib", value_name = "MIB", default_value_t = 16)]
    pub chunk_mib: u64,
    /// Network, destination datadir, archive mode/stride and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl SnapshotSyncCommand {
    pub async fn run(self) -> eyre::Result<()> {
        use ethrex_archive::snapshot_sync::{
            DownloadConfig, ExpectedTip, SnapshotRestore, SnapshotSyncJournal, fetch_manifest,
            resolve_from_fork, resolve_snapshot_plan, snapshot_http_client,
        };

        let (_filter, _guard) = init_tracing(&self.opts);
        let started = std::time::Instant::now();
        let opts = &self.opts;
        let network = get_network(opts);
        let genesis = network.get_genesis()?;
        let datadir = compute_effective_datadir(&opts.datadir, &network, opts.dev);
        if is_memory_datadir(&datadir) {
            return Err(eyre::eyre!("snapshot-sync requires a persistent --datadir"));
        }
        let (backend_override, requested_backend) = resolve_archive_backend(opts)?;
        if requested_backend != "ethrexdb" {
            return Err(eyre::eyre!(
                "snapshot-sync requires --storage-backend ethrexdb (got {requested_backend})"
            ));
        }
        check_backend_archive_mode(requested_backend, opts.archive_mode)?;
        // Before anything is downloaded: the restored database could not be opened at the end.
        ethrex_storage::require_managed_code_slab(&opts.ethrexdb_config)?;
        raise_fd_limit()?;
        // Held to the end: no node may run on the datadir meanwhile, and one that does already
        // stops this here.
        let lock = crate::labs_self_heal::DatadirLock::try_acquire(&datadir)?;

        let client = snapshot_http_client(self.concurrency)?;
        let manifest =
            fetch_manifest(&client, &self.manifest_url, self.manifest_sha256.as_deref()).await?;
        // Before anything is downloaded, or the datadir marked as being restored.
        manifest.check_chain(genesis.config.chain_id, genesis.get_block().hash())?;

        let from_block = if let Some(ref fork) = self.from_fork {
            resolve_from_fork(fork, &genesis.config, &manifest.forks)?
        } else {
            self.from_block.unwrap_or(0)
        };
        let stride = opts
            .archive_trie_stride
            .unwrap_or(ethrex_archive::DEFAULT_TRIE_CHECKPOINT_STRIDE);
        // A restore that stopped goes on with its own block, not with one published since.
        let target_block = match self.target_block {
            Some(block) => Some(block),
            None => SnapshotSyncJournal::load_if_present(&datadir)?
                .filter(|journal| journal.manifest_url == self.manifest_url)
                .map(|journal| journal.target_block),
        };
        let plan = resolve_snapshot_plan(
            &manifest,
            target_block,
            from_block,
            opts.archive_mode,
            stride,
            !self.state_only,
        )?;
        let history_profile =
            ethrex_archive::history_sync::HistoryRetentionProfile::parse(&self.history)?;
        let history_plan = ethrex_archive::history_sync::resolve_history_plan(
            &manifest,
            plan.target_block,
            plan.target_hash,
            &history_profile,
            &genesis.config,
        )?;
        let archive_dir = archive_path(opts, &datadir)?;
        let restore = SnapshotRestore {
            client: &client,
            manifest_url: &self.manifest_url,
            plan: &plan,
            history: history_plan.as_ref(),
            expected: ExpectedTip {
                block_hash: self.expected_hash,
                state_root: self.expected_state_root,
            },
            download: DownloadConfig {
                concurrency: self.concurrency,
                chunk_bytes: self.chunk_mib.saturating_mul(1024 * 1024),
                ..Default::default()
            },
            datadir: &datadir,
            archive_dir: &archive_dir,
        };
        let mut journal = restore.begin(&lock)?;
        restore.download(&mut journal).await?;

        // Closed again before the check below opens everything the way a node does.
        let restored = {
            let mut store =
                open_restored_store(&datadir, backend_override, store_config(opts, None))
                    .map_err(|error| eyre::eyre!("Failed to open restored database: {error}"))?;
            let anchored = async {
                store.set_chain_config(&genesis.config).await?;
                store.load_initial_state().await?;
                let tip = open_archive_store(opts, &archive_dir)?;
                let genesis_hash = genesis.get_block().hash();
                let restored = restore
                    .anchor(&store, tip, genesis.config.chain_id, genesis_hash)
                    .await?;
                Ok(restored)
            }
            .await;
            with_shutdown(&store, anchored).await?
        };

        // 6. Fail-closed end-to-end reopen check across mounted segments + tip + mounted history!
        let (reopened_store, reopened_archive, _) = open_for_inspection(opts).await?;
        let mounted = reopened_archive.mounted_segments().len();
        let mounted_history_cov = reopened_store.mounted_history().map(|m| m.coverage());
        let range = || {
            if history_plan.is_some() && mounted_history_cov.is_none() {
                return Err(eyre::eyre!(
                    "chain history was published but failed to auto-mount on reopen inspection"
                ));
            }
            let lowest = reopened_archive.oldest_archived_block()?;
            Ok((lowest, reopened_archive.highest_archived_block()?))
        };
        let (lowest, highest) = with_shutdown(&reopened_store, range()).await?;
        drop(reopened_archive);
        drop(reopened_store);
        restore.finish()?;

        let tip = restored.block_number;
        println!(
            "verified: headers 0..={tip} by hash and parent, bodies {}..={tip} and receipts \
             {}..={tip} by their headers, artifacts by SHA-256, state root {}",
            restored.bodies_from,
            restored.receipts_from,
            if restored.state_root_recomputed {
                "recomputed from the subtree commitments of the restored database"
            } else {
                "NOT recomputed (--archive.mode plain keeps no trie): it is the one the database \
                 and the header of the block give"
            }
        );
        println!(
            "skipped: account and storage values were not hashed again; `ethrex archive verify \
             --full-trie` does that"
        );
        println!(
            "snapshot-sync complete in {:.1}s: datadir={}, block={}, hash={:#x}, state={:#x}, \
             archive_range={:?}..={:?}, mounted_segments={mounted}, mounted_history={:?}",
            started.elapsed().as_secs_f64(),
            datadir.display(),
            restored.block_number,
            restored.block_hash,
            restored.state_root,
            lowest,
            highest,
            mounted_history_cov.map(|c| (c.first_block, c.last_block, c.segment_count)),
        );
        Ok(())
    }
}

/// Opens an existing database, with its archive attached when it has one, to read it, and
/// returns the archive too. Unlike [`open_for_inspection`], accepts a database without a
/// genesis block, as an era started from a checkpoint holds.
async fn open_era_datadir(
    opts: &Options,
) -> eyre::Result<(Store, Option<Arc<RocksDbArchiveStore>>)> {
    let network = get_network(opts);
    let datadir = settled_datadir(opts, &network)?;
    if is_memory_datadir(&datadir) || !has_valid_db(&datadir) {
        return Err(eyre::eyre!("no database at {}", datadir.display()));
    }
    raise_fd_limit()?;
    let archive_path = archive_path(opts, &datadir)?;
    let archive = archive_path
        .is_dir()
        .then(|| RocksDbArchiveStore::open_existing(&archive_path))
        .transpose()
        .map_err(|error| {
            eyre::eyre!(
                "Failed to open the archive at {}: {error}",
                archive_path.display()
            )
        })?
        .map(Arc::new);
    let store_config = other_store_config(
        opts,
        archive
            .clone()
            .map(|archive| archive as Arc<dyn ArchiveBackend>),
    );
    let (backend_override, _) = resolve_archive_backend(opts)?;
    let genesis = network.get_genesis()?;
    let mut store = open_store_with_backend(&datadir, backend_override, store_config)
        .map_err(|error| eyre::eyre!("Failed to open the database: {error}"))?;
    let loaded = async {
        store.set_chain_config(&genesis.config).await?;
        Ok(store.load_initial_state().await?)
    }
    .await;
    if loaded.is_err() {
        with_shutdown(&store, loaded).await?;
    }
    Ok((store, archive))
}

/// [`open_for_inspection`], unless a snapshot restore into the data directory is not finished.
async fn open_settled_for_inspection(
    opts: &Options,
) -> eyre::Result<(Store, Arc<RocksDbArchiveStore>, PathBuf)> {
    settled_datadir(opts, &get_network(opts))?;
    open_for_inspection(opts).await
}

/// Opens an existing archive node's database for inspection, the way the node opens it at
/// start: the archive is attached (in the mode it was created in) and reconciled with the
/// database. Its bytecode is read where it has it: opening it to look at it never binds it to the
/// file of the node the options are for. A snapshot restore checks what it restored with this
/// before it is finished.
async fn open_for_inspection(
    opts: &Options,
) -> eyre::Result<(Store, Arc<RocksDbArchiveStore>, PathBuf)> {
    let network = get_network(opts);
    let datadir = compute_effective_datadir(&opts.datadir, &network, opts.dev);
    if is_memory_datadir(&datadir) || !has_valid_db(&datadir) {
        return Err(eyre::eyre!("no database at {}", datadir.display()));
    }
    let archive_path = archive_path(opts, &datadir)?;
    if !archive_path.is_dir() {
        return Err(eyre::eyre!("no archive at {}", archive_path.display()));
    }
    raise_fd_limit()?;
    let archive = Arc::new(
        RocksDbArchiveStore::open_existing(&archive_path).map_err(|error| {
            eyre::eyre!(
                "Failed to open the archive at {}: {error}",
                archive_path.display()
            )
        })?,
    );
    let store_config = other_store_config(opts, Some(archive.clone()));
    let (backend_override, _) = resolve_archive_backend(opts)?;
    let genesis = network.get_genesis()?;
    let genesis_hash = genesis.get_block().hash();
    let mut store = open_restored_store(&datadir, backend_override, store_config)
        .map_err(|error| eyre::eyre!("Failed to open the database: {error}"))?;
    // Inspection never writes a genesis into a database that has none, and never opens
    // another network's database: both are refused before `add_initial_state`, which
    // would create the first and refuses the second only once the store is loaded.
    let refusal = match store.stored_genesis_hash() {
        Ok(None) => Some(eyre::eyre!(
            "the database at {} holds no chain",
            datadir.display()
        )),
        Ok(Some(hash)) if hash != genesis_hash => Some(eyre::eyre!(
            "the database at {} belongs to another network: its genesis block is {hash:#x}, \
             {network}'s is {genesis_hash:#x}",
            datadir.display()
        )),
        Ok(Some(_)) => None,
        Err(error) => Some(eyre::eyre!("Failed to read the database: {error}")),
    };
    let loaded = match refusal {
        Some(error) => Err(error),
        None => store
            .add_initial_state(genesis)
            .await
            .map_err(|error| eyre::eyre!("Failed to open the database: {error}")),
    };
    if let Err(error) = loaded {
        if let Err(shutdown_error) = store.shutdown().await {
            warn!("Failed to flush the database: {shutdown_error}");
        }
        return Err(error);
    }
    Ok((store, archive, archive_path))
}

/// `ethrex archive stats`.
#[derive(Parser)]
pub struct StatsCommand {
    /// Network, data directory, archive and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl StatsCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        let (store, archive, archive_path) = open_settled_for_inspection(&self.opts).await?;
        let body = print_stats(&store, &archive, &archive_path);
        with_shutdown(&store, body).await
    }
}

/// Prints what `ethrex archive stats` reports.
fn print_stats(
    store: &Store,
    archive: &RocksDbArchiveStore,
    archive_path: &Path,
) -> eyre::Result<()> {
    let lowest = archive.oldest_archived_block()?;
    let highest = archive.highest_archived_block()?;
    let disk_edge = store.disk_edge_block()?;
    let head = store.get_latest_block_number()?;

    println!("archive          {}", archive_path.display());
    println!("mode             {}", archive.mode());
    println!("layout version   {}", archive.schema().version());
    if let Some(stride) = archive.trie_stride() {
        println!("trie stride      {stride} blocks");
    }
    match (lowest, highest) {
        (Some(lowest), Some(highest)) => {
            println!("archived blocks  {lowest}..={highest}")
        }
        (Some(lowest), None) => {
            println!("archived blocks  none yet; serves from block {lowest}")
        }
        _ => println!("archived blocks  none yet"),
    }
    if let Some(pivot) = archive.pivot_base()? {
        println!(
            "pivot base       {} ({:#x}, state {:#x})",
            pivot.block_number, pivot.block_hash, pivot.state_root
        );
    }
    let mounted = archive.mounted_segments();
    if !mounted.is_empty() {
        println!("mounted segments {}", mounted.len());
        for seg in mounted {
            println!(
                "  {:<24} blocks {}..={} (end {:#x})",
                seg.id, seg.start_block, seg.end_block, seg.end_hash
            );
        }
    }
    println!(
        "disk edge block  {}",
        disk_edge.map_or_else(|| "none".to_string(), |edge| edge.to_string())
    );
    println!(
        "head block       {head} (blocks above the disk edge are re-executed when the \
         node starts)"
    );
    println!("column families");
    let sizes = archive.column_family_sizes()?;
    for size in &sizes {
        println!(
            "  {:<22} {:>12}  ~{} keys{}",
            size.name,
            human_bytes(size.sst_bytes),
            size.estimated_keys,
            if size.memtable_bytes > 0 {
                format!(" (+{} in memory)", human_bytes(size.memtable_bytes))
            } else {
                String::new()
            }
        );
    }
    let on_disk: u64 = sizes.iter().map(|size| size.sst_bytes).sum();
    let in_memory: u64 = sizes.iter().map(|size| size.memtable_bytes).sum();
    println!(
        "  {:<22} {:>12}  ({} on disk + {} in memory)",
        "total",
        human_bytes(on_disk + in_memory),
        human_bytes(on_disk),
        human_bytes(in_memory)
    );
    Ok(())
}

/// `ethrex archive verify`.
#[derive(Parser)]
pub struct VerifyCommand {
    /// First block to check. Defaults to the archive's oldest block.
    #[arg(long = "from", value_name = "NUMBER")]
    pub from: Option<u64>,
    /// Last block to check. Defaults to the disk edge block, the newest block whose state is
    /// at hand without a running node.
    #[arg(long = "to", value_name = "NUMBER")]
    pub to: Option<u64>,
    /// How many blocks of the range to check, evenly spread with both ends included; 0
    /// checks every block.
    #[arg(long = "sample", value_name = "COUNT", default_value_t = DEFAULT_VERIFY_SAMPLE)]
    pub sample: u64,
    /// Also walk each checked block's whole state trie, and the storage tries of the
    /// accounts it touched, checking every node's hash. Slow on a large state. With
    /// --state-only, walks the state trie alone.
    #[arg(long = "full-trie", action = ArgAction::SetTrue)]
    pub full_trie: bool,
    /// Check each block's header and state without its body and receipts, for a database that
    /// no longer keeps them for every block (--history.chain postmerge with --syncmode full).
    /// The accounts and storage slots checked are drawn from the archive's own history and
    /// proven against the block's state root: a block whose trie the archive does not keep
    /// (a plain archive's historical blocks) fails.
    #[arg(long = "state-only", action = ArgAction::SetTrue)]
    pub state_only: bool,
    /// Network, data directory, archive and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl VerifyCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let (_filter, _guard) = init_tracing(&self.opts);
        let (store, archive, _) = open_settled_for_inspection(&self.opts).await?;
        let body = self.verify(&store, &archive).await;
        with_shutdown(&store, body).await
    }

    async fn verify(&self, store: &Store, archive: &RocksDbArchiveStore) -> eyre::Result<()> {
        let edge = store.disk_edge_block()?.unwrap_or_default();
        let lowest = archive.oldest_archived_block()?.unwrap_or(edge);
        let mut from = self.from.unwrap_or(lowest);
        let mut to = self.to.unwrap_or(edge);
        if from < lowest {
            warn!(
                from,
                lowest, "The archive starts later; checking from its oldest block"
            );
            from = lowest;
        }
        if to > edge {
            warn!(
                to,
                edge,
                "Blocks above the disk edge have state only while a node runs; checking up to \
                 the disk edge"
            );
            to = edge;
        }
        if from > to {
            return Err(eyre::eyre!(
                "nothing to verify: the requested range ends before it starts once limited to \
                 the blocks the archive serves offline, {lowest}..={edge}"
            ));
        }
        if self.full_trie && archive.mode() == ArchiveMode::Plain {
            println!(
                "note: a plain archive keeps no trie nodes, so proofs and trie walks run only \
                 at the disk edge block, whose state is on disk; historical blocks are \
                 checked through their flat values"
            );
        }
        let options = VerifyOptions {
            from,
            to,
            sample: self.sample,
            full_trie: self.full_trie,
        };
        let report = if self.state_only {
            verify_archive_state(store, archive, &options).await?
        } else {
            // Block 0 keeps its body whatever the database retains.
            let earliest = store.get_earliest_block_number().await?;
            if from.max(1) < earliest {
                println!(
                    "note: the database keeps bodies and receipts only from block {earliest} on; \
                     blocks before it fail these checks, and --state-only checks them without"
                );
            }
            verify_archive(store, &options).await?
        };
        if report.blocks.is_empty() {
            return Err(eyre::eyre!("no block of {from}..={to} was checked"));
        }
        println!(
            "checked {} blocks in {from}..={to}: {} accounts read, {} proofs checked, {} tries \
             walked",
            report.blocks.len(),
            report.accounts_read,
            report.proofs_checked,
            report.tries_walked
        );
        if self.state_only {
            println!(
                "state only: {} storage slots read, {} slot proofs checked; bodies and receipts \
                 not checked for {} blocks",
                report.slots_read, report.slot_proofs_checked, report.payload_checks_skipped
            );
            if report.proofs_skipped > 0 {
                println!(
                    "{} values were read but cannot be proven against a state root: a plain \
                     archive keeps no trie nodes for historical blocks, whose checks fail",
                    report.proofs_skipped
                );
            }
        }
        for (block, reason) in &report.failures {
            println!("block {block}: {reason}");
        }
        if !report.is_ok() {
            return Err(eyre::eyre!(
                "{} of {} blocks failed verification",
                report.failures.len(),
                report.blocks.len()
            ));
        }
        println!("all checked blocks are consistent");
        Ok(())
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `ethrex archive hypersync-plan`.
#[derive(Parser)]
pub struct HyperSyncPlanCommand {
    /// Snapshot manifest URL (`http://`, `https://`, or `file:///path/to/manifest.json`).
    #[arg(long = "manifest-url", value_name = "URL")]
    pub manifest_url: String,
    /// HyperSync modular history profile: `remote`, `state-local`, or `full-local`.
    #[arg(
        long = "profile",
        default_value = "state-local",
        value_name = "PROFILE"
    )]
    pub profile: String,
    /// Optional existing archive directory to read promoted shard state (`hypersync_shards.json`).
    #[arg(long = "archive-dir", value_name = "DIR")]
    pub archive_dir: Option<PathBuf>,
    /// The network the catalog has to be for.
    #[command(flatten)]
    pub opts: Options,
}

impl HyperSyncPlanCommand {
    pub async fn run(self) -> eyre::Result<()> {
        use ethrex_archive::{
            hypersync::{
                ArchiveHistoryProfile, ShardPromotionState,
                scheduler::{QosConfig, QosScheduler, plan_reverse_time_materialization},
            },
            snapshot_sync::fetch_manifest_default,
        };
        let profile = match self.profile.to_ascii_lowercase().as_str() {
            "remote" => ArchiveHistoryProfile::Remote,
            "state-local" | "state_local" => ArchiveHistoryProfile::StateLocal,
            "full-local" | "full_local" => ArchiveHistoryProfile::FullLocal,
            other => {
                return Err(eyre::eyre!(
                    "invalid --profile {other:?} (expected remote, state-local, or full-local)"
                ));
            }
        };
        let genesis = get_network(&self.opts).get_genesis()?;
        let manifest = fetch_manifest_default(&self.manifest_url).await?;
        manifest.check_chain(genesis.config.chain_id, genesis.get_block().hash())?;
        let verified_mask = match &self.archive_dir {
            Some(dir) => {
                ShardPromotionState::load_if_present(dir)?.map_or(0u16, |s| s.verified_shards_mask)
            }
            None => 0u16,
        };
        let tasks = plan_reverse_time_materialization(&manifest, profile, verified_mask)?;
        let mut scheduler = QosScheduler::new(QosConfig::default());
        for (qos, prio_blk, work) in &tasks {
            scheduler.enqueue(*qos, *prio_blk, work.clone());
        }
        let tip_block = manifest
            .state_snapshots
            .iter()
            .map(|s| s.to_block)
            .max()
            .unwrap_or(0);
        println!("HyperSync Materialization Plan");
        println!("  network          {}", manifest.network);
        println!("  durable block    {tip_block}");
        println!("  profile          {profile:?}");
        println!(
            "  verified shards  {}/16 (mask 0x{:04x})",
            verified_mask.count_ones(),
            verified_mask
        );
        println!("  scheduled tasks  {}", tasks.len());
        let mut order = 0usize;
        while let Some(task) = scheduler.pop_next() {
            order += 1;
            println!(
                "  [{order:>2}] qos={:?} prio_block={} work={:?}",
                task.qos, task.priority_block, task.work
            );
            scheduler.mark_completed(task.qos);
        }
        Ok(())
    }
}

/// `ethrex archive build-tx-locator`.
#[derive(Parser)]
pub struct BuildTxLocatorCommand {
    /// First canonical block to index (default: 0).
    #[arg(long = "from", default_value_t = 0)]
    pub from: u64,
    /// Last canonical block to index (default: latest block in store).
    #[arg(long = "to")]
    pub to: Option<u64>,
    /// Output directory for the 256-bucket compact transaction locator (default: `<datadir>/tx_locator`).
    #[arg(long = "output", value_name = "DIR")]
    pub output: Option<PathBuf>,
    /// Network, data directory, and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl BuildTxLocatorCommand {
    pub async fn run(self) -> eyre::Result<()> {
        use ethrex_storage::tx_locator_v2::CompactTxLocatorV2Builder;
        let (_filter, _guard) = init_tracing(&self.opts);
        let network = get_network(&self.opts);
        let datadir = settled_datadir(&self.opts, &network)?;
        let (backend_override, _) = resolve_archive_backend(&self.opts)?;
        let genesis = network.get_genesis()?;
        let out_dir = self.output.unwrap_or_else(|| datadir.join("tx_locator"));
        let config = other_store_config(&self.opts, None);
        let mut store = open_store_with_backend(&datadir, backend_override, config)
            .map_err(|e| eyre::eyre!("Failed to open store: {e}"))?;
        let built = async {
            store.set_chain_config(&genesis.config).await?;
            store.load_initial_state().await?;
            let head = store.get_latest_block_number()?;
            let to = self.to.unwrap_or(head).min(head);
            if self.from > to {
                return Err(eyre::eyre!("empty block range {}..={to}", self.from));
            }
            let spill_dir = out_dir.with_extension(format!("spill.{}", std::process::id()));
            let mut builder = CompactTxLocatorV2Builder::new(&spill_dir)?;
            for blk in self.from..=to {
                let body = store.get_block_body(blk).await?.ok_or_else(|| {
                    eyre::eyre!(
                        "missing canonical block body at height {blk} (refusing incomplete tx locator over {}..={to})",
                        self.from
                    )
                })?;
                let hashes: Vec<H256> = body
                    .transactions
                    .iter()
                    .map(|tx| tx.hash(&ethrex_crypto::NativeCrypto))
                    .collect();
                builder.push_block(blk, &hashes)?;
            }
            Ok(builder.finish(&out_dir)?)
        }
        .await;
        let manifest = with_shutdown(&store, built).await?;
        println!(
            "built compact tx locator V2 at {} for blocks {}..={}: {} txs in {} ({:.1} B/tx)",
            out_dir.display(),
            manifest.first_block,
            manifest.last_block,
            manifest.total_transactions,
            human_bytes(manifest.total_bytes_on_disk),
            if manifest.total_transactions > 0 {
                manifest.total_bytes_on_disk as f64 / manifest.total_transactions as f64
            } else {
                0.0
            }
        );
        Ok(())
    }
}

/// `ethrex archive export-history`.
#[derive(Parser)]
pub struct ExportHistoryCommand {
    /// Source directory containing verified `.ere`/`.erae` files (mutually exclusive with reading
    /// from local `--datadir`).
    #[arg(long = "ere-dir", value_name = "DIR")]
    pub ere_dir: Option<PathBuf>,
    /// Starting `.ere` epoch when exporting from `--ere-dir`.
    #[arg(long = "from-epoch", value_name = "EPOCH")]
    pub from_epoch: Option<u64>,
    /// Ending `.ere` epoch (inclusive) when exporting from `--ere-dir`.
    #[arg(long = "to-epoch", value_name = "EPOCH")]
    pub to_epoch: Option<u64>,
    /// Consecutive epochs packed into each immutable `HistoryFileV1` segment (default: 4, ~2-3 GiB).
    #[arg(long = "epochs-per-segment", value_name = "N", default_value_t = 4)]
    pub epochs_per_segment: usize,
    /// Starting block height when exporting directly from `--datadir`.
    #[arg(long = "from-block", value_name = "NUMBER")]
    pub from_block: Option<u64>,
    /// Ending block height (inclusive) when exporting directly from `--datadir`.
    #[arg(long = "to-block", value_name = "NUMBER")]
    pub to_block: Option<u64>,
    /// Output directory where `<sha256>.bodies` and `<sha256>.receipts` objects are written.
    #[arg(long = "output", value_name = "DIR")]
    pub output: PathBuf,
    /// Optional JSON output path for the emitted `Vec<SnapshotHistorySegment>` manifest entries.
    #[arg(long = "manifest-out", value_name = "FILE")]
    pub manifest_out: Option<PathBuf>,
    /// Object key prefix in the emitted manifest entries (default: `mainnet/v1/history/objects`).
    #[arg(
        long = "key-prefix",
        value_name = "PREFIX",
        default_value = "mainnet/v1/history/objects"
    )]
    pub key_prefix: String,
    /// Logical fork label for segment IDs (default: `osaka`).
    #[arg(long = "fork-label", value_name = "FORK", default_value = "osaka")]
    pub fork_label: String,
    /// Zstd compression level (default: 9).
    #[arg(
        long = "zstd-level",
        value_name = "LEVEL",
        default_value_t = ethrex_archive::history_sync::DEFAULT_HISTORY_ZSTD_LEVEL
    )]
    pub zstd_level: i32,
    /// Network, data directory, and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl ExportHistoryCommand {
    pub async fn run(self) -> eyre::Result<()> {
        use ethrex_archive::history_sync::{
            HistoryExportConfig, export_history_segment_from_store,
            export_history_segments_from_ere_dir,
        };
        let (_filter, _guard) = init_tracing(&self.opts);
        let network = get_network(&self.opts);
        let genesis = network.get_genesis()?;
        let cfg = HistoryExportConfig {
            chain_id: genesis.config.chain_id,
            genesis_hash: genesis.get_block().hash(),
            network: network.to_string(),
            key_prefix: self.key_prefix,
            fork_label: self.fork_label,
            chunk_blocks: ethrex_storage::history_file::DEFAULT_HISTORY_CHUNK_BLOCKS,
            zstd_level: self.zstd_level,
        };

        let segments = if let Some(ref ere_dir) = self.ere_dir {
            let from_ep = self
                .from_epoch
                .ok_or_else(|| eyre::eyre!("--from-epoch is required with --ere-dir"))?;
            let to_ep = self
                .to_epoch
                .ok_or_else(|| eyre::eyre!("--to-epoch is required with --ere-dir"))?;
            export_history_segments_from_ere_dir(
                ere_dir,
                from_ep,
                to_ep,
                self.epochs_per_segment,
                &self.output,
                &cfg,
            )?
        } else {
            let from_blk = self
                .from_block
                .ok_or_else(|| eyre::eyre!("--from-block is required without --ere-dir"))?;
            let to_blk = self
                .to_block
                .ok_or_else(|| eyre::eyre!("--to-block is required without --ere-dir"))?;
            let datadir = settled_datadir(&self.opts, &network)?;
            let (backend_override, _) = resolve_archive_backend(&self.opts)?;
            let mut store = open_store_with_backend(
                &datadir,
                backend_override,
                other_store_config(&self.opts, None),
            )
            .map_err(|e| eyre::eyre!("Failed to open store: {e}"))?;
            let exported = async {
                store.set_chain_config(&genesis.config).await?;
                store.load_initial_state().await?;
                let segment = export_history_segment_from_store(
                    &store,
                    from_blk,
                    to_blk,
                    &self.output,
                    &cfg,
                )?;
                Ok(vec![segment])
            }
            .await;
            with_shutdown(&store, exported).await?
        };

        let json = serde_json::to_string_pretty(&segments)?;
        if let Some(ref out_file) = self.manifest_out {
            let (Some(dir), Some(name)) = (
                out_file.parent(),
                out_file.file_name().and_then(|name| name.to_str()),
            ) else {
                return Err(eyre::eyre!(
                    "--manifest-out {} is no file",
                    out_file.display()
                ));
            };
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            ethrex_archive::era_parallel::write_durably(dir, name, json.as_bytes())?;
        }
        println!(
            "exported {} verified HistoryFileV1 segment(s) into {}",
            segments.len(),
            self.output.display()
        );
        Ok(())
    }
}

/// `ethrex archive prune-history`.
#[derive(Parser)]
pub struct PruneHistoryCommand {
    /// Retention policy (`cl-window`, `all`, `<N>epochs`, or `from-fork:<fork>`).
    #[arg(long = "retention", value_name = "POLICY", default_value = "cl-window")]
    pub retention: String,
    /// Explicit opt-in required to prune shorter than `cl-window` (33,024 consensus epochs).
    #[arg(long = "below-cl-window", default_value_t = false)]
    pub below_cl_window: bool,
    /// Preview which immutable history segments and bytes would be reclaimed without mutating disk.
    #[arg(long = "dry-run", default_value_t = false)]
    pub dry_run: bool,
    /// Network, data directory, and logging options.
    #[command(flatten)]
    pub opts: Options,
}

impl PruneHistoryCommand {
    pub async fn run(self) -> eyre::Result<()> {
        use ethrex_archive::history_sync::{HistoryRetentionProfile, resolve_prune_barrier};
        let (_filter, _guard) = init_tracing(&self.opts);
        let network = get_network(&self.opts);
        let genesis = network.get_genesis()?;
        let datadir = settled_datadir(&self.opts, &network)?;
        let (backend_override, _) = resolve_archive_backend(&self.opts)?;
        let mut store =
            open_store_with_backend(&datadir, backend_override, store_config(&self.opts, None))
                .map_err(|e| eyre::eyre!("Failed to open store: {e}"))?;
        let pruned = async {
            store.set_chain_config(&genesis.config).await?;
            store.load_initial_state().await?;
            let head = store.get_latest_block_number()?;
            let profile = HistoryRetentionProfile::parse(&self.retention)?;
            let Some(barrier) = resolve_prune_barrier(
                &profile,
                head,
                self.below_cl_window,
                &genesis.config,
                &std::collections::BTreeMap::new(),
            )?
            else {
                return Ok(None);
            };
            let report = store
                .prune_mounted_history(&datadir, barrier, self.dry_run)
                .await?;
            Ok(Some(report))
        }
        .await;
        let Some(report) = with_shutdown(&store, pruned).await? else {
            println!("retention policy `all` keeps all history; nothing to prune");
            return Ok(());
        };
        match report {
            None => {
                println!(
                    "no mounted chain_history generation found under {}",
                    datadir.display()
                );
            }
            Some(rep) => {
                println!(
                    "prune-history (dry_run={}): barrier={}, pruned_segments={}, reclaimed={}, new_gen={:?}, retained_first={}",
                    rep.dry_run,
                    rep.barrier_block,
                    rep.pruned_segments.len(),
                    human_bytes(rep.reclaimed_bytes),
                    rep.new_generation,
                    rep.retained_first_block
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verify_command(args: &[&str]) -> VerifyCommand {
        let command = ArchiveCommand::parse_from(["archive", "verify"].iter().chain(args));
        match command.command {
            ArchiveSubcommand::Verify(command) => command,
            _ => panic!("`archive verify` parses as another subcommand"),
        }
    }

    /// `archive verify` SHALL check bodies and receipts unless `--state-only` leaves them out,
    /// with or without the trie walk.
    #[test]
    fn verify_checks_payloads_unless_state_only() {
        let command = verify_command(&[]);
        assert!(!command.state_only && !command.full_trie);
        let command = verify_command(&["--state-only", "--from", "7", "--sample", "0"]);
        assert!(command.state_only && !command.full_trie);
        assert_eq!((command.from, command.sample), (Some(7), 0));
        let command = verify_command(&["--state-only", "--full-trie"]);
        assert!(command.state_only && command.full_trie);
    }

    /// Every subcommand that opens a database SHALL open it with the `[storage.ethrexdb]`
    /// settings of the configuration file, as the node does.
    #[test]
    fn subcommands_take_the_ethrexdb_settings_of_the_configuration_file() {
        use crate::cli::{CLI, Subcommand};

        let config = tempfile::NamedTempFile::new().expect("create");
        std::fs::write(
            config.path(),
            "[storage.ethrexdb]\ncache_bytes = 1073741824\nflat_cache_mib = 64\n",
        )
        .expect("write");
        let config = config.path().to_str().expect("a UTF-8 path");
        let hash = format!("{:#x}", H256::zero());
        let era = format!("0:1:{hash}");
        for command in [
            &["import-era1", "dir"][..],
            &["stats"],
            &["verify"],
            &["export-checkpoint", "--block", "1", "--out", "dir"],
            &["import-era", "--from", "0", "--to", "1"],
            &["merge-eras", "--eras", "a", "b", "--out-datadir", "dir"],
            &[
                "import-parallel",
                "--era",
                &era,
                "--work-dir",
                "dir",
                "--out-datadir",
                "out",
            ],
            &["backfill-join", "--backfill-datadir", "dir"],
            &["anchor-pivot"],
            &["export-bootstrap", "--output", "dir", "--block", "1"],
            &["snapshot-sync", "--manifest-url", "file:///manifest.json"],
            &["hypersync-plan", "--manifest-url", "file:///manifest.json"],
            &["build-tx-locator"],
            &["export-history", "--output", "dir"],
            &["prune-history"],
        ] {
            let parse = |config: &[&str]| {
                let args = [&["ethrex"], config, &["archive"], command].concat();
                let (cli, _) = CLI::try_parse_from_with_config(args).expect("parse");
                let Some(Subcommand::Archive(mut archive)) = cli.command else {
                    panic!("{command:?} is not an archive command");
                };
                store_config(archive.command.options_mut().expect("options"), None)
            };
            let configured = parse(&["--config", config]);
            assert_eq!(
                configured.ethrexdb.cache_bytes,
                Some(1 << 30),
                "{command:?}"
            );
            assert_eq!(configured.ethrexdb.flat_cache_mib, Some(64), "{command:?}");
            assert_eq!(configured.missing_archive, MissingArchive::Allow);
            assert_eq!(parse(&[]).ethrexdb, Default::default(), "{command:?}");
        }
    }

    /// An era worker SHALL run with the `[storage.ethrexdb]` settings of the configuration file,
    /// within its share of the host, but SHALL never be given the node's bytecode file.
    #[test]
    fn era_workers_take_the_ethrexdb_settings_but_not_the_bytecode_file() {
        use crate::cli::{CLI, Subcommand};

        let parse = |args: Vec<std::ffi::OsString>| {
            let (cli, _) = CLI::try_parse_from_with_config(args).expect("parse");
            let Some(Subcommand::Archive(mut archive)) = cli.command else {
                panic!("not an archive command");
            };
            let options = archive.command.options_mut().expect("options");
            options.ethrexdb_config.clone()
        };
        let worker = |config: &str| {
            let dir = tempfile::tempdir().expect("temp dir");
            let file = dir.path().join("node.toml");
            std::fs::write(&file, config).expect("write");
            let node = ["ethrex", "--config", file.to_str().expect("UTF-8")];
            let node = [&node[..], &["archive", "stats"]].concat();
            let node = parse(node.into_iter().map(Into::into).collect());
            let settings = EraWorkerSettings::new(&node, dir.path(), 1 << 32, "ethrexdb");
            let mut cmd = tokio::process::Command::new("ethrex");
            settings.expect("settings").apply(&mut cmd);
            cmd.args(["archive", "import-era", "--from", "0", "--to", "1"]);
            let cmd = cmd.as_std();
            let args = [cmd.get_program()].into_iter().chain(cmd.get_args());
            let taken = parse(args.map(Into::into).collect());
            let env: std::collections::HashMap<String, Option<String>> = cmd
                .get_envs()
                .map(|(name, value)| {
                    let text = |text: &std::ffi::OsStr| text.to_str().expect("UTF-8").to_string();
                    (text(name), value.map(text))
                })
                .collect();
            assert_eq!(env["ETHREXDB_CODE_SLAB_PATH"], None, "inherited");
            (node, taken, env)
        };
        let set = |value: &str| Some(value.to_string());

        let (node, taken, env) = worker(
            "[storage.ethrexdb]\ndirect_io = false\ncode_slab = false\n\
             code_slab_path = \"/mnt/code/node.slab\"\nio_backend = \"posix\"\nlidx = false\n\
             auto_sflt = false\nsflt_path = \"/mnt/a.sflt\"\npin_base_snapshot = true\n\
             tight_stream = true\nira_arena = false\nworkers = 1\nflat_cache_mib = 64\n\
             cache_bytes = 1073741824\n",
        );
        assert_eq!(
            (taken.direct_io, taken.code_slab),
            (Some(false), Some(false))
        );
        assert!(node.code_slab_path.is_some());
        let expected = EthrexDbConfig {
            code_slab_path: None,
            ..node
        };
        assert_eq!(taken, expected);
        assert!(!env.contains_key("ETHREXDB_CODE_SLAB"), "{env:?}");
        assert_eq!(env["ETHREXDB_WORKERS"], set("1"));
        assert_eq!(env["ETHREXDB_FLAT_CACHE_MIB"], set("64"));

        // Settings that size a whole host do not raise what a worker gets.
        let (_, _, env) =
            worker("[storage.ethrexdb]\ncode_slab = true\nworkers = 64\nflat_cache_mib = 8192\n");
        assert!(!env.contains_key("ETHREXDB_CODE_SLAB"), "{env:?}");
        assert_eq!(env["ETHREXDB_WORKERS"], set("2"));
        assert_eq!(env["ETHREXDB_FLAT_CACHE_MIB"], set("1024"));
        assert_eq!(env["ETHREXDB_CACHE_BYTES"], set("4294967296"));

        let (_, taken, env) = worker("");
        assert_eq!(taken, EthrexDbConfig::default());
        assert_eq!(env["ETHREXDB_CODE_SLAB"], set("1"));
    }

    /// Runs the era of the blocks after `from` up to `to` of the chain in the file `blocks` into
    /// `datadir`, and writes the checkpoint of its last block into `next`.
    #[cfg(feature = "ethrexdb")]
    async fn run_era(
        opts: &Options,
        blocks: &Path,
        datadir: &Path,
        (from, to): (u64, u64),
        checkpoint: Option<PathBuf>,
        next: &Path,
    ) -> EraDoneManifest {
        let genesis = get_network(opts).get_genesis().expect("genesis");
        let backend = resolve_archive_backend(opts).expect("backend").0;
        std::fs::create_dir_all(datadir).expect("create");
        let archive = open_archive_store(opts, &datadir.join("archive")).expect("archive");
        let archive = Arc::new(archive);
        let config = store_config(opts, Some(archive.clone()));
        let store = if from == 0 {
            let store = init_store_with_config_and_backend(datadir, genesis, config, backend).await;
            store.expect("store")
        } else {
            let mut store = open_store_with_backend(datadir, backend, config).expect("store");
            let config = store.set_chain_config(&genesis.config).await;
            config.expect("chain config");
            store
        };
        let done = import_era_from_source(
            &store,
            &init_blockchain(store.clone(), BlockchainOptions::default()),
            &mut RlpBlockFileSource::new(blocks).expect("blocks"),
            &EraOptions {
                from,
                to,
                checkpoint,
                expected_end_block_hash: None,
            },
            Some(&archive),
            datadir,
            &CancellationToken::new(),
        )
        .await
        .expect("era");
        export_checkpoint_with_archive(&store, Some(&archive), to, next).expect("checkpoint");
        store.shutdown().await.expect("shut down");
        done
    }

    /// Asked to stop, `import-parallel` SHALL not merge another era nor go on with the verification,
    /// and SHALL fail. The eras SHALL be left as they were, so that merging them again works.
    #[cfg(feature = "ethrexdb")]
    async fn assert_import_parallel_stops_when_asked(consume: bool) {
        use crate::cli::{CLI, Subcommand};
        use ethrex_rlp::encode::RLPEncode as _;

        const SPLIT: u64 = 4;
        const TIP: u64 = 6;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = |name: &str| dir.path().join(name).to_str().expect("UTF-8").to_string();
        let network = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/perf-ci.json"
        );
        let command = |eras: [String; 2]| {
            let stride = SPLIT.to_string();
            let mut args: Vec<String> = ["ethrex", "archive", "import-parallel"]
                .map(str::to_string)
                .into();
            for (name, value) in [
                ("--era", eras[0].as_str()),
                ("--era", &eras[1]),
                ("--work-dir", &path("work")),
                ("--out-datadir", &path("out")),
                ("--network", network),
                ("--storage-backend", "ethrexdb"),
                ("--archive.mode", "sparse"),
                ("--archive.trie-stride", &stride),
            ] {
                args.extend([name.to_string(), value.to_string()]);
            }
            args.extend(consume.then(|| "--consume-eras".to_string()));
            let (cli, _) = CLI::try_parse_from_with_config(args).expect("parse");
            match cli.command {
                Some(Subcommand::Archive(ArchiveCommand {
                    command: ArchiveSubcommand::ImportParallel(command),
                })) => command,
                _ => panic!("not `import-parallel`"),
            }
        };
        let specs = |hashes: [H256; 2]| {
            let checkpoint = path("checkpoint");
            [
                format!("0:{SPLIT}:{:#x}", hashes[0]),
                format!("{SPLIT}:{TIP}:{:#x}:{checkpoint}", hashes[1]),
            ]
        };
        let opts = command(specs([H256::zero(); 2])).opts;
        let datadir =
            |raw: String| compute_effective_datadir(Path::new(&raw), &get_network(&opts), opts.dev);
        let eras = ["work/era-0", "work/era-1"].map(|era| datadir(path(era)));
        let out = datadir(path("out"));

        // The second era reads the ancestors of its first block too, down to genesis.
        let genesis = get_network(&opts).get_genesis().expect("genesis");
        let mut chain = genesis.get_block().encode_to_vec();
        let rest = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/blockchain/l2-loadtest.rlp"
        );
        chain.extend(std::fs::read(rest).expect("read"));
        let blocks = PathBuf::from(path("blocks.rlp"));
        std::fs::write(&blocks, chain).expect("write");

        let checkpoint = PathBuf::from(path("checkpoint"));
        let first = run_era(&opts, &blocks, &eras[0], (0, SPLIT), None, &checkpoint).await;
        let (span, start, last) = ((SPLIT, TIP), Some(checkpoint), path("last"));
        let second = run_era(&opts, &blocks, &eras[1], span, start, Path::new(&last)).await;
        let command = command(specs([first.end_block_hash, second.end_block_hash]));
        let backend = resolve_archive_backend(&command.opts).expect("backend").0;
        let era_dirs = eras.each_ref().map(|era| EraDirs::of_datadir(era));
        let out_dirs = EraDirs::of_datadir(&out);
        let (asked, not_asked) = (CancellationToken::new(), CancellationToken::new());
        asked.cancel();

        let error = command
            .merge(&asked, &era_dirs, &out_dirs, backend)
            .await
            .map(|_| ())
            .expect_err("merged");
        assert!(
            error.to_string().contains("asked to stop before the era"),
            "{error}"
        );
        assert!(!out.exists() && !has_pending_consume_merge(&out));
        assert!(eras.iter().all(|era| era.join(ERA_DONE_FILE).exists()));

        let merged = command.merge(&not_asked, &era_dirs, &out_dirs, backend);
        let merged = merged.await.expect("merge");
        assert_eq!((merged.lowest_block, merged.highest_block), (0, TIP));

        let error = command.verify_merged(&asked, TIP).await;
        let error = error.expect_err("verified").to_string();
        assert!(
            error.contains("before the end of the verification"),
            "{error}"
        );
        // Which opens the database again, so that it was shut down.
        let verified = command.verify_merged(&not_asked, TIP).await;
        verified.expect("verify");
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread")]
    async fn import_parallel_stops_when_asked() {
        assert_import_parallel_stops_when_asked(false).await;
    }

    /// The same with the merge that consumes its eras.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread")]
    async fn import_parallel_stops_consuming_eras_when_asked() {
        assert_import_parallel_stops_when_asked(true).await;
    }

    #[test]
    fn parse_era_spec_enforces_pinned_hash_and_checkpoint_rules() {
        let h = "0x1111111111111111111111111111111111111111111111111111111111111111";
        let g = parse_era_spec(&format!("0:131072:{h}")).expect("valid genesis era");
        assert_eq!((g.from, g.to), (0, 131072));
        assert!(g.checkpoint.is_none());

        let r = parse_era_spec(&format!("131072:262144:{h}:/tmp/ckpt")).expect("valid era");
        assert_eq!((r.from, r.to), (131072, 262144));
        assert_eq!(r.checkpoint, Some(PathBuf::from("/tmp/ckpt")));

        assert!(parse_era_spec(&format!("0:131072:{h}:/tmp/ckpt")).is_err());
        assert!(parse_era_spec(&format!("131072:262144:{h}")).is_err());
        assert!(parse_era_spec(&format!("131072:131072:{h}:/tmp/ckpt")).is_err());
        assert!(parse_era_spec("0:131072:notahash").is_err());
    }

    #[test]
    fn partition_physical_cores_keeps_smt_siblings_together() {
        let epyc_8c16t: Vec<Vec<u32>> = (0..8).map(|c| vec![c, c + 8]).collect();
        let masks = partition_physical_cores_to_masks(&epyc_8c16t, 2);
        assert_eq!(masks, vec!["0,1,2,3,8,9,10,11", "4,5,6,7,12,13,14,15"]);
        let masks3 = partition_physical_cores_to_masks(&epyc_8c16t, 3);
        assert_eq!(masks3, vec!["0,1,2,8,9,10", "3,4,5,11,12,13", "6,7,14,15"]);
    }

    #[test]
    fn parse_cpu_list_handles_ranges_singles_and_rejects_inverted() {
        let parsed = parse_cpu_list("0-3,8,10-11").expect("valid cpuset");
        let expected: std::collections::HashSet<u32> =
            [0, 1, 2, 3, 8, 10, 11].into_iter().collect();
        assert_eq!(parsed, expected);
        assert!(parse_cpu_list("5-2").is_none());
        assert!(parse_cpu_list("").is_none());
    }
}
