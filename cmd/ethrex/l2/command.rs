use crate::{
    cli::remove_db_l2_guarded,
    initializers::{init_l1, init_tracing},
    l2::{
        self,
        deployer::{DeployerOptions, deploy_l1_contracts},
        initializers::{ROLLUP_STORE_ENGINE, check_rollup_store_outlives_a_restart},
        options::{Options, ProverClientOptions, parse_signer},
    },
    utils::{self, default_datadir, init_datadir, parse_private_key},
};
use bytes::Bytes;
use clap::{Parser, Subcommand};
use ethrex_blockchain::{
    Blockchain, BlockchainOptions, BlockchainType, L2Config, fork_choice::apply_fork_choice,
};
use ethrex_common::{
    Address, H256, U256,
    types::{
        BYTES_PER_BLOB, Block, BlockHeader, blobs_bundle, bytes_from_blob, fee_config::FeeConfig,
        normalize_legacy_withdrawals,
    },
};
use ethrex_common::{types::BlobsBundle, utils::keccak};
use ethrex_config::networks::Network;
use ethrex_l2::utils::state_reconstruct::get_batch;
use ethrex_l2_common::calldata::Value;
use ethrex_l2_sdk::call_contract;
use ethrex_rlp::decode::RLPDecode as _;
use ethrex_rpc::{
    EthClient, clients::beacon::BeaconClient, types::block_identifier::BlockIdentifier,
};
use ethrex_storage::{EngineType, Store};
use ethrex_storage_rollup::StoreRollup;
use eyre::{OptionExt, WrapErr as _};
use itertools::Itertools;
use reqwest::Url;
use secp256k1::{PublicKey, SecretKey};
use std::{
    fs::{create_dir_all, read_dir},
    path::{Path, PathBuf},
    time::Duration,
};
use tracing::info;

// Compile-time check to ensure that at least one of the database features is enabled.
#[cfg(not(feature = "ethrexdb"))]
const _: () = {
    compile_error!("Database feature must be enabled (Available: `ethrexdb`).");
};

const PAUSE_CONTRACT_SELECTOR: &str = "pause()";
const UNPAUSE_CONTRACT_SELECTOR: &str = "unpause()";
const REVERT_BATCH_SELECTOR: &str = "revertBatch(uint256)";
#[derive(Parser)]
#[clap(args_conflicts_with_subcommands = true)]
pub struct L2Command {
    #[clap(subcommand)]
    pub command: Option<Command>,
    #[clap(flatten)]
    pub opts: Option<Options>,
}

impl L2Command {
    pub async fn run(
        self,
        root_backend: Option<crate::cli::StorageBackendArg>,
    ) -> eyre::Result<()> {
        if let Some(cmd) = self.command {
            return cmd.run(root_backend).await;
        }
        let mut l2_options = self.opts.unwrap_or_default();
        // Dev mode deletes databases below, and that must not be the one to verify.
        eyre::ensure!(
            !l2_options.node_opts.verify_database,
            "--verify-database is for L1 nodes"
        );
        crate::config::validate_effective_options(&l2_options.node_opts)?;
        // `CLI::parse_with_config` already resolved nested-CLI > root-CLI > env precedence into
        // `l2_options.node_opts.storage_backend`; fall back to `root_backend` for direct callers.
        let effective_cli_backend = l2_options.node_opts.storage_backend.or(root_backend);
        l2_options.node_opts.storage_backend = effective_cli_backend;

        // Validate L2 backend compatibility (with strict CLI > env precedence and datadir layout
        // inspection) BEFORE tracing/log-dir creation or dev-mode `remove_db` so unsupported
        // `ethrexdb`/`ethrexdb-pure` selections always fail cleanly with zero side effects.
        crate::l2::initializers::validate_l2_storage_backend_and_datadir(
            effective_cli_backend,
            Some(&l2_options.node_opts.datadir),
            "L2",
        )?;
        let (log_filter_handler, _guard) = l2::init_tracing(&l2_options);

        // The same goes for an L2 that would lose its rollup store in a restart. The node checks this
        // too, but dev mode removes databases and starts an L1 before that. Its L2 has the datadir of
        // its default options, and not the one of the arguments.
        if l2_options.node_opts.dev {
            let datadir = crate::cli::Options::default_l2().datadir;
            check_rollup_store_outlives_a_restart(&datadir, ROLLUP_STORE_ENGINE)
                .wrap_err("Dev mode always stores the L2 chain on disk")?;
        } else {
            let datadir = &l2_options.node_opts.datadir;
            check_rollup_store_outlives_a_restart(datadir, ROLLUP_STORE_ENGINE)?;
        }

        // Keep any embedded L1 handle (including its `DatadirLock`) alive for the entire L2
        // process lifetime rather than dropping it at the end of the dev-mode block.
        let mut _embedded_l1_handle = None;
        if l2_options.node_opts.dev {
            let mut l1_default_opts = crate::cli::Options::default_l1();
            // Propagate the resolved CLI backend override into the embedded L1 node so an
            // explicit `--storage-backend rocksdb` overriding `ETHREX_STORAGE_BACKEND=ethrexdb`
            // is honored consistently on non-`ethrexdb` builds too!
            l1_default_opts.storage_backend = effective_cli_backend;
            let l2_default_opts = crate::cli::Options::default_l2();
            let l1_effective_datadir = crate::cli::compute_effective_datadir(
                &l1_default_opts.datadir,
                &crate::initializers::get_network(&l1_default_opts),
                l1_default_opts.dev,
            );
            let l2_effective_datadir = crate::cli::compute_effective_datadir(
                &l2_default_opts.datadir,
                &crate::initializers::get_network(&l2_default_opts),
                l2_default_opts.dev,
            );
            // Deduplicate and sort ALL dev-mode cleanup targets deterministically, acquire
            // exclusive datadir locks across ALL existing targets first, validate every target
            // under ownership (refusing any EthrexDB / pure-Rust / interrupted-marker datadir),
            // and ONLY THEN wipe them.
            let unique_targets: std::collections::BTreeSet<PathBuf> = [
                l1_default_opts.datadir.clone(),
                l1_effective_datadir.clone(),
                l2_default_opts.datadir.clone(),
                l2_effective_datadir.clone(),
            ]
            .into_iter()
            .collect();
            let mut held_guards = Vec::new();
            for target_dir in &unique_targets {
                if !crate::utils::is_memory_datadir(target_dir)
                    && ethrex_storage::verify_dir_path_no_symlink(target_dir)?
                {
                    let lock = crate::labs_self_heal::DatadirLock::try_acquire(target_dir)?;
                    eyre::ensure!(
                        !ethrex_storage::verification::Verification::protects(target_dir)?,
                        "the database in {} waits for the verification that --verify-database asked for, or failed it. Dev mode does not delete it, `ethrex removedb` does",
                        target_dir.display()
                    );
                    crate::l2::initializers::validate_l2_storage_backend_and_datadir(
                        effective_cli_backend,
                        Some(target_dir),
                        "L2",
                    )?;
                    let native_lock = crate::labs_self_heal::preflight_explicit_removedb(&lock)?;
                    held_guards.push((lock, native_lock));
                }
            }
            println!("Removing L1 and L2 databases...");
            for (lock, guards) in held_guards {
                crate::labs_self_heal::wipe_db_state_for_explicit_removedb_with_guards(
                    &lock, guards,
                )
                .map_err(|e| {
                    eyre::eyre!(
                        "Failed to remove database state at {}: {e}",
                        lock.datadir().display()
                    )
                })?;
            }
            println!("Initializing L1");
            _embedded_l1_handle = Some(init_l1(l1_default_opts, log_filter_handler.clone()).await?);
            println!("Deploying contracts...");
            let contract_addresses =
                l2::deployer::deploy_l1_contracts(l2::deployer::DeployerOptions::default()).await?;

            l2_options.node_opts = l2_default_opts;
            l2_options.node_opts.storage_backend = effective_cli_backend;
            l2_options.populate_with_defaults();
            l2_options
                .sequencer_opts
                .committer_opts
                .on_chain_proposer_address = Some(contract_addresses.on_chain_proposer_address);
            l2_options.sequencer_opts.committer_opts.timelock_address =
                contract_addresses.timelock_address;
            l2_options.sequencer_opts.watcher_opts.bridge_address =
                Some(contract_addresses.bridge_address);
            println!("Initializing L2");
        }
        if l2_options.sequencer_opts.native_rollups {
            l2::init_native_rollup_l2(l2_options, log_filter_handler).await?;
            return Ok(());
        }
        l2::init_l2(l2_options, log_filter_handler).await?;
        Ok(())
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
#[clap(group = clap::ArgGroup::new("owner_signing").required(false))]
#[clap(group = clap::ArgGroup::new("sequencer_signing").required(false))]
pub enum Command {
    #[command(about = "Initialize an ethrex prover", visible_alias = "p")]
    Prover {
        #[command(flatten)]
        prover_client_options: ProverClientOptions,
    },
    #[command(name = "removedb", about = "Remove the database", visible_aliases = ["rm", "clean"])]
    RemoveDB {
        #[arg(long = "datadir", value_name = "DATABASE_DIRECTORY", default_value = default_datadir().into_os_string(), required = false)]
        datadir: PathBuf,
        #[arg(long = "force", required = false, action = clap::ArgAction::SetTrue)]
        force: bool,
    },
    #[command(about = "Launch a server that listens for Blobs submissions and saves them offline.")]
    BlobsSaver {
        #[arg(
            short = 'c',
            long = "contract",
            help = "The contract address to listen to."
        )]
        contract_address: Address,
        #[arg(short = 'd', long, help = "The directory to save the blobs.")]
        datadir: PathBuf,
        #[arg(short = 'e', long)]
        l1_eth_rpc: Url,
        #[arg(short = 'b', long)]
        l1_beacon_rpc: Url,
    },
    #[command(about = "Reconstructs the L2 state from L1 blobs.")]
    Reconstruct {
        #[arg(short = 'g', long, help = "The genesis file for the L2 network.")]
        genesis: PathBuf,
        #[arg(short = 'b', long, help = "The directory to read the blobs from.")]
        blobs_dir: PathBuf,
        #[arg(short = 's', long, help = "The path to the store.")]
        store_path: PathBuf,
        #[arg(
            short = 'o',
            long,
            help = "Whether Osaka fork is activated or not. If None, it assumes it is active."
        )]
        osaka_activated: Option<bool>,
    },
    #[command(about = "Reverts unverified batches.")]
    RevertBatch {
        #[arg(
            help = "ID of a batch of the rollup store. The ones after it are removed from there, and it is kept. If a sequencer signer is given, it and all the following ones are reverted on L1."
        )]
        batch: u64,
        #[arg(
            long = "local-only",
            default_value_t = false,
            help = "Only revert the databases of this node. Nothing is sent to L1, even if there is a signer in the options or in the environment.",
            conflicts_with = "pause_contracts"
        )]
        local_only: bool,
        #[arg(
            long = "datadir",
            value_name = "DATABASE_DIRECTORY",
            default_value = default_datadir().into_os_string(),
            help = "Receives the name of the directory where the Database is located.",
            env = "ETHREX_DATADIR"
        )]
        datadir: PathBuf,
        #[arg(
            long = "pause",
            default_value_t = false,
            help = "Pause contracts before trying to revert the batch",
            requires = "owner_signing"
        )]
        pause_contracts: bool,
        #[arg(
            long,
            default_value = "http://localhost:8545",
            env = "RPC_URL",
            help = "URL of the L1 RPC"
        )]
        rpc_url: Url,
        #[arg(
            help = "The address of the OnChainProposer contract",
            required_unless_present = "local_only"
        )]
        contract_address: Option<Address>,
        #[arg(
            long,
            value_parser = parse_private_key,
            env = "OWNER_PRIVATE_KEY",
            help = "The private key of the owner",
            help_heading  = "Contract owner account options",
            group = "owner_signing",
        )]
        owner_private_key: Option<SecretKey>,
        #[arg(
            long = "owner-remote-signer-url",
            value_name = "URL",
            env = "OWNER_REMOTE_SIGNER_URL",
            help = "URL of a Web3Signer-compatible server to remote sign instead of a local private key.",
            help_heading = "Contract owner account options",
            conflicts_with = "owner_private_key",
            requires = "owner_remote_signer_public_key"
        )]
        owner_remote_signer_url: Option<Url>,
        #[arg(
            long = "owner-remote-signer-public-key",
            value_name = "OWNER_PUBLIC_KEY",
            value_parser = utils::parse_public_key,
            env = "ETHREX_REMOTE_SIGNER_PUBLIC_KEY",
            help = "Public key to request the remote signature from.",
            group = "owner_signing",
            requires = "owner_remote_signer_url",
            help_heading  = "Contract owner account options"
        )]
        owner_remote_signer_public_key: Option<PublicKey>,
        #[arg(
            long,
            value_parser = parse_private_key,
            env = "SEQUENCER_PRIVATE_KEY",
            help = "The private key of the sequencer",
            help_heading  = "Sequencer account options",
            group = "sequencer_signing",
        )]
        sequencer_private_key: Option<SecretKey>,
        #[arg(
            long = "sequencer-remote-signer-url",
            value_name = "URL",
            env = "SEQUENCER_REMOTE_SIGNER_URL",
            help = "URL of a Web3Signer-compatible server to remote sign instead of a local private key.",
            help_heading = "Sequencer account options",
            conflicts_with = "sequencer_private_key",
            requires = "sequencer_remote_signer_public_key"
        )]
        sequencer_remote_signer_url: Option<Url>,
        #[arg(
            long = "sequencer-remote-signer-public-key",
            value_name = "SEQUENCER_PUBLIC_KEY",
            value_parser = utils::parse_public_key,
            env = "SEQUENCER_REMOTE_SIGNER_PUBLIC_KEY",
            help = "Public key to request the remote signature from.",
            group = "sequencer_signing",
            requires = "sequencer_remote_signer_url",
            help_heading  = "Sequencer account options"
        )]
        sequencer_remote_signer_public_key: Option<PublicKey>,
        #[arg(
            default_value_t = false,
            help = "If enabled the command will also delete the blocks after the batch from the Blockchain database. The rollup store has to have the hash of the last block of the batch, which it doesn't for the batches that came from peers or were sealed by old releases. If the command is interrupted, run it again: with --local-only if the batches were already reverted on L1.",
            long = "delete-blocks",
            requires = "network"
        )]
        delete_blocks: bool,
        #[arg(
            long = "network",
            value_name = "GENESIS_FILE_PATH",
            help = "Receives a `Genesis` struct in json format. Only required if using --delete-blocks",
            env = "ETHREX_NETWORK",
            value_parser = clap::value_parser!(Network),
        )]
        network: Option<Network>,
    },
    #[command(about = "Pause L1 contracts")]
    Pause {
        #[command(flatten)]
        contract_call_options: ContractCallOptions,
    },
    #[command(about = "Unpause L1 contracts")]
    Unpause {
        #[command(flatten)]
        contract_call_options: ContractCallOptions,
    },
    #[command(about = "Deploy in L1 all contracts needed by an L2.")]
    Deploy {
        #[command(flatten)]
        options: DeployerOptions,
    },
}

impl Command {
    #[allow(unknown_lints, clippy::large_unopt_stack_frames)]
    pub async fn run(
        self,
        root_backend: Option<crate::cli::StorageBackendArg>,
    ) -> eyre::Result<()> {
        // Validate L2 backend & datadir layout BEFORE initializing tracing or touching disk.
        match &self {
            Self::RemoveDB { datadir, .. } => {
                crate::l2::initializers::validate_l2_storage_backend_and_datadir(
                    root_backend,
                    Some(datadir),
                    "L2",
                )?;
            }
            Command::Reconstruct { store_path, .. } => {
                crate::l2::initializers::validate_l2_storage_backend_and_datadir(
                    root_backend,
                    Some(store_path),
                    "L2",
                )?;
            }
            Command::RevertBatch { .. } => {
                crate::l2::initializers::validate_l2_storage_backend_and_datadir(
                    root_backend,
                    None,
                    "L2",
                )?;
            }
            _ => {}
        }

        match &self {
            Command::Prover {
                prover_client_options,
            } => init_tracing(&crate::cli::Options {
                log_level: prover_client_options.log_level,
                ..Default::default()
            }),
            _ => init_tracing(&crate::cli::Options::default()),
        };

        match self {
            Command::Prover {
                prover_client_options,
            } => ethrex_l2_prover::init_client(prover_client_options.into()).await,
            Self::RemoveDB { datadir, force } => {
                remove_db_l2_guarded(&datadir, force, root_backend)?;
            }
            Command::BlobsSaver {
                l1_eth_rpc,
                l1_beacon_rpc,
                contract_address,
                datadir,
            } => {
                create_dir_all(datadir.clone())?;

                let eth_client = EthClient::new(l1_eth_rpc)?;
                let beacon_client = BeaconClient::new(l1_beacon_rpc);

                // Keep delay for finality
                let mut current_block = 0u64;
                while current_block < 64 {
                    current_block = eth_client.get_block_number().await?;
                    tokio::time::sleep(Duration::from_secs(12)).await;
                }
                current_block = current_block
                    .checked_sub(64)
                    .ok_or_eyre("Cannot get finalized block")?;

                let event_signature = keccak("BatchCommitted(bytes32)");

                loop {
                    // Wait for a block
                    tokio::time::sleep(Duration::from_secs(12)).await;

                    let logs = eth_client
                        .get_logs(
                            U256::from(current_block),
                            U256::from(current_block),
                            contract_address,
                            vec![event_signature],
                        )
                        .await?;

                    if !logs.is_empty() {
                        // Get parent beacon block root hash from block
                        let block = eth_client
                            .get_block_by_number(BlockIdentifier::Number(current_block), false)
                            .await?;
                        let parent_beacon_hash = block
                            .header
                            .parent_beacon_block_root
                            .ok_or_eyre("Unknown parent beacon root")?;

                        // Get block slot from parent beacon block
                        let parent_beacon_block =
                            beacon_client.get_block_by_hash(parent_beacon_hash).await?;
                        let target_slot = parent_beacon_block.message.slot + 1;

                        // Get versioned hashes from transactions
                        let mut l2_blob_hashes = vec![];
                        for log in logs {
                            let tx = eth_client
                                .get_transaction_by_hash(log.transaction_hash)
                                .await?
                                .ok_or_eyre(format!(
                                    "Transaction {:#x} not found",
                                    log.transaction_hash
                                ))?;
                            l2_blob_hashes.extend(tx.tx.blob_versioned_hashes());
                        }

                        // Get blobs from block's slot and only keep L2 commitment's blobs
                        for blob in beacon_client
                            .get_blobs_by_slot(target_slot)
                            .await?
                            .into_iter()
                            .filter(|blob| l2_blob_hashes.contains(&blob.versioned_hash()))
                        {
                            let blob_path =
                                datadir.join(format!("{target_slot}-{}.blob", blob.index));
                            std::fs::write(blob_path, blob.blob)?;
                        }

                        println!("Saved blobs for slot {target_slot}");
                    }

                    current_block += 1;
                }
            }
            Command::Reconstruct {
                genesis,
                blobs_dir,
                store_path,
                osaka_activated,
            } => {
                crate::l2::initializers::validate_l2_storage_backend_and_datadir(
                    root_backend,
                    Some(&store_path),
                    "L2",
                )?;
                #[cfg(feature = "ethrexdb")]
                let store_type = EngineType::EthrexDbPureRust;

                #[cfg(feature = "l2-sql")]
                let rollup_store_type = ethrex_storage_rollup::EngineTypeRollup::SQL;
                #[cfg(not(feature = "l2-sql"))]
                let rollup_store_type = ethrex_storage_rollup::EngineTypeRollup::InMemory;

                // Acquire exclusive datadir lock whenever any selected store is persistent
                // (RocksDB or SQL rollup store, or any non-memory path).
                let _datadir_lock = if cfg!(feature = "ethrexdb")
                    || cfg!(feature = "l2-sql")
                    || !crate::utils::is_memory_datadir(&store_path)
                {
                    init_datadir(&store_path);
                    Some(crate::labs_self_heal::DatadirLock::try_acquire(
                        &store_path,
                    )?)
                } else {
                    None
                };

                // Init stores
                let store = Store::new_from_genesis(
                    &store_path,
                    store_type,
                    genesis.to_str().expect("Invalid genesis path"),
                )
                .await?;

                let chain_id = store.get_chain_config().chain_id;

                let rollup_store =
                    StoreRollup::new(&store_path.join("rollup_store"), rollup_store_type)?;
                rollup_store
                    .init()
                    .await
                    .wrap_err("Failed to init rollup store")?;

                let checkpoint_staging = checkpoint_staging_dir(&store_path)?;

                // Iterate over each blob
                let files: Vec<std::fs::DirEntry> = read_dir(blobs_dir)?.try_collect()?;
                for (file_number, file) in files
                    .into_iter()
                    .sorted_by_key(|f| f.file_name())
                    .enumerate()
                {
                    let batch_number = file_number as u64 + 1;
                    let blob = std::fs::read(file.path())?;

                    if blob.len() != BYTES_PER_BLOB {
                        eyre::bail!(
                            "{} has {} bytes, and a blob has {BYTES_PER_BLOB}",
                            file.path().display(),
                            blob.len()
                        );
                    }

                    let blob = bytes_from_blob(blob.into());

                    // Decode blocks
                    let blocks_count = u64::from_be_bytes(
                        blob[0..8].try_into().expect("Failed to get blob length"),
                    );

                    let mut buf = &blob[8..];
                    let mut blocks = Vec::new();
                    for _ in 0..blocks_count {
                        let (mut item, rest) = Block::decode_unfinished(buf)?;
                        // Batch blobs published by older ethrex versions carry the
                        // legacy omitted-withdrawals body shape, which block
                        // validation now rejects. The published history is
                        // immutable, so normalize on read.
                        normalize_legacy_withdrawals(&item.header, &mut item.body);
                        blocks.push(item);
                        buf = rest;
                    }

                    // Decode fee configs
                    let mut fee_configs = Vec::new();

                    for _ in 0..blocks_count {
                        let (consumed, fee_config) = FeeConfig::decode(buf)?;
                        fee_configs.push(fee_config);
                        buf = &buf[consumed..];
                    }

                    // Create blockchain to execute blocks
                    let blockchain_type =
                        ethrex_blockchain::BlockchainType::L2(L2Config::default());
                    let opts = BlockchainOptions {
                        r#type: blockchain_type,
                        ..Default::default()
                    };
                    let blockchain = Blockchain::new(store.clone(), opts);

                    if blocks.is_empty() {
                        eyre::bail!("Batch is empty");
                    }
                    for (i, block) in blocks.iter().enumerate() {
                        let fee_config = *fee_configs
                            .get(i)
                            .ok_or_eyre("Fee config not found for block")?;
                        let hash = block.hash();
                        blockchain.add_l2_block(block.clone(), fee_config)?;

                        // Add fee config to rollup store
                        rollup_store
                            .store_fee_config_by_block(hash, fee_config)
                            .await?;

                        // Before the next block, not at the end of the batch: only the states of
                        // canonical blocks can leave memory, which has room for a limited number.
                        apply_fork_choice(&store, hash, hash, hash, None).await?;

                        info!("Added block {} with hash {hash:#x}", block.header.number);
                    }

                    // Prepare batch sealing
                    let blob = blobs_bundle::blob_from_bytes(Bytes::copy_from_slice(&blob))
                        .expect("Failed to create blob from bytes; blob was just read from file");

                    let wrapper_version = if let Some(activated) = osaka_activated
                        && !activated
                    {
                        None
                    } else {
                        Some(1)
                    };

                    let blobs_bundle =
                        BlobsBundle::create_from_blobs(&vec![blob], wrapper_version)?;

                    let batch = get_batch(
                        &store,
                        &blocks,
                        U256::from(batch_number),
                        None,
                        blobs_bundle,
                        chain_id,
                    )
                    .await?;

                    // Seal batch
                    rollup_store.seal_batch(batch).await?;

                    // Create checkpoint
                    let name = format!("checkpoint_batch_{batch_number}");
                    let staged = checkpoint_staging.path().join(&name);
                    store.create_checkpoint(&staged)?;
                    std::fs::rename(&staged, store_path.join(&name))
                        .wrap_err_with(|| format!("Failed to move {name} into the store"))?;

                    info!("Sealed batch {batch_number}.");
                }
                store.shutdown().await?;
            }
            Command::RevertBatch {
                batch,
                local_only,
                datadir,
                network,
                contract_address,
                owner_private_key,
                owner_remote_signer_public_key,
                owner_remote_signer_url,
                sequencer_private_key,
                sequencer_remote_signer_public_key,
                sequencer_remote_signer_url,
                rpc_url,
                delete_blocks,
                pause_contracts,
            } => {
                // Validate L2 backend and datadir layout BEFORE creating directories, calling L1
                // contracts, or mutating rollup_store.
                crate::l2::initializers::validate_l2_storage_backend_and_datadir(
                    root_backend,
                    Some(&datadir),
                    "L2",
                )?;
                init_datadir(&datadir);
                let _datadir_lock =
                    if cfg!(feature = "l2-sql") || !crate::utils::is_memory_datadir(&datadir) {
                        Some(crate::labs_self_heal::DatadirLock::try_acquire(&datadir)?)
                    } else {
                        None
                    };
                if Store::has_pending_l2_rewind_on_disk(&datadir)? {
                    return Err(eyre::eyre!(
                        "unfinished L2 rewind: restart the node to complete recovery before revert-batch"
                    ));
                }
                // Everything that can be wrong is found out before changing anything, here or on L1.
                let rollup_store = l2::init_rollup_store(&datadir.join("rollup_store")).await?;
                let last_kept_block = last_block_of_batch(&rollup_store, batch).await?;
                let store = if delete_blocks {
                    let sealed_hash = rollup_store.get_last_block_hash_by_batch(batch).await?;
                    if sealed_hash.is_none() && batch != 0 {
                        return Err(eyre::eyre!(
                            "There is no record of the hash of block {last_kept_block}, the last one of batch {batch}, so the blocks after it can't be told from the ones of another chain. The command works without `--delete-blocks`. Nothing was changed"
                        ));
                    }
                    Some(
                        open_store_with_block(
                            &datadir,
                            network,
                            last_kept_block,
                            sealed_hash,
                            &rollup_store,
                        )
                        .await?,
                    )
                } else {
                    None
                };
                // Without a contract there is nothing to call, whatever signers there are: they can
                // come from the environment without the user knowing.
                let contract_address = contract_address.filter(|_| !local_only);
                let owner_contract_options =
                    contract_address
                        .filter(|_| pause_contracts)
                        .map(|contract_address| ContractCallOptions {
                            contract_address,
                            private_key: owner_private_key,
                            remote_signer_public_key: owner_remote_signer_public_key,
                            remote_signer_url: owner_remote_signer_url,
                            rpc_url: rpc_url.clone(),
                        });
                let sequencer_contract_options = contract_address
                    .filter(|_| {
                        sequencer_private_key.is_some()
                            || sequencer_remote_signer_public_key.is_some()
                    })
                    .map(|contract_address| ContractCallOptions {
                        contract_address,
                        private_key: sequencer_private_key,
                        remote_signer_public_key: sequencer_remote_signer_public_key,
                        remote_signer_url: sequencer_remote_signer_url,
                        rpc_url,
                    });
                if let Some(contract_opts) = owner_contract_options.as_ref() {
                    info!("Pausing OnChainProposer contract");
                    contract_opts
                        .call_contract(PAUSE_CONTRACT_SELECTOR, vec![])
                        .await?;
                    info!("Paused OnChainProposer contract");
                }
                if let Some(contract_opts) = sequencer_contract_options.as_ref() {
                    info!("Doing revert on OnChainProposer...");
                    contract_opts
                        .call_contract(REVERT_BATCH_SELECTOR, vec![Value::Uint(batch.into())])
                        .await?;
                    info!("Reverted batch {batch} on OnChainProposer")
                } else if local_only {
                    info!("Only reverting this node's databases, not updating contract.");
                } else {
                    info!("Private key not given, not updating contract.");
                }

                info!("Deleting the batches after {batch} from rollup store...");
                rollup_store.revert_to_batch(batch).await?;
                info!("Succesfully deleted the batches after {batch} from rollup store");

                if let Some((store, last_kept_header)) = store {
                    delete_blocks_after(&store, &last_kept_header).await?;
                }

                if let Some(contract_opts) = owner_contract_options {
                    info!("Unpausing OnChainProposer contract");
                    contract_opts
                        .call_contract(UNPAUSE_CONTRACT_SELECTOR, vec![])
                        .await?;
                    info!("Unpaused OnChainProposer contract");
                }
            }
            Command::Pause {
                contract_call_options: opts,
            } => {
                info!("Pausing contract {}", opts.contract_address);
                opts.call_contract(PAUSE_CONTRACT_SELECTOR, vec![])
                    .await
                    .inspect(|_| info!("Succesfully paused contract"))?;
            }
            Command::Unpause {
                contract_call_options: opts,
            } => {
                info!("Unpausing contract {}", opts.contract_address);
                opts.call_contract(UNPAUSE_CONTRACT_SELECTOR, vec![])
                    .await
                    .inspect(|_| info!("Succesfully unpaused contract"))?;
            }
            Command::Deploy { options } => {
                if options.native_rollups {
                    l2::deployer::deploy_native_rollup_contracts(options).await?;
                    return Ok(());
                }
                deploy_l1_contracts(options).await?;
            }
        }
        Ok(())
    }
}

#[derive(Parser)]
pub struct ContractCallOptions {
    #[arg(help = "The address of the target contract")]
    contract_address: Address,
    #[arg(long, value_parser = parse_private_key, env = "PRIVATE_KEY", help = "The private key of the owner. Assumed to have sequencing permission.")]
    private_key: Option<SecretKey>,
    #[arg(
        long,
        default_value = "http://localhost:8545",
        env = "RPC_URL",
        help = "URL of the L1 RPC"
    )]
    rpc_url: Url,
    #[arg(
        long = "remote-signer-url",
        value_name = "URL",
        env = "ETHREX_REMOTE_SIGNER_URL",
        help = "URL of a Web3Signer-compatible server to remote sign instead of a local private key.",
        requires = "remote_signer_public_key",
        conflicts_with = "private_key"
    )]
    remote_signer_url: Option<Url>,
    #[arg(
            long = "remote-signer-public-key",
            value_name = "PUBLIC_KEY",
            value_parser = utils::parse_public_key,
            env = "ETHREX_REMOTE_SIGNER_PUBLIC_KEY",
            help = "Public key to request the remote signature from.",
            requires = "remote_signer_url",
            conflicts_with = "private_key"
        )]
    remote_signer_public_key: Option<PublicKey>,
}

impl ContractCallOptions {
    async fn call_contract(&self, selector: &str, params: Vec<Value>) -> eyre::Result<()> {
        let client = EthClient::new(self.rpc_url.clone())?;
        let signer = parse_signer(
            self.private_key,
            self.remote_signer_url.clone(),
            self.remote_signer_public_key,
        )?;

        call_contract(&client, &signer, self.contract_address, selector, params).await?;
        Ok(())
    }
}

/// Creates a temporary directory next to `store_path` for its checkpoints. A node has them in the
/// directory of the store, but EthrexDB doesn't copy a database into its own, so they are moved.
///
/// Fails if they can't be, which is only the case if the directory is the root of a filesystem.
fn checkpoint_staging_dir(store_path: &Path) -> eyre::Result<tempfile::TempDir> {
    let store_path = store_path.canonicalize()?;
    let parent = store_path.parent().unwrap_or(&store_path);
    let error = || {
        format!(
            "The checkpoints are created in {} and moved to {}, and it isn't possible. The store has to be a directory inside of a volume, not the volume itself",
            parent.display(),
            store_path.display()
        )
    };
    let staging = tempfile::Builder::new()
        .prefix(".ethrex_reconstruct_")
        .tempdir_in(parent)
        .wrap_err_with(error)?;
    let probe = staging.path().join("probe");
    let moved = store_path.join(".ethrex_reconstruct_probe");
    std::fs::create_dir(&probe).wrap_err_with(error)?;
    std::fs::rename(&probe, &moved).wrap_err_with(error)?;
    std::fs::remove_dir(&moved)?;
    Ok(staging)
}

/// Returns the last block of a batch. Without it there is no telling which blocks come after the
/// batch, so it is an error if the batch or its blocks aren't in the rollup store.
async fn last_block_of_batch(rollup_store: &StoreRollup, batch: u64) -> eyre::Result<u64> {
    let is_sealed = rollup_store.get_state_root_by_batch(batch).await?.is_some();
    let blocks = rollup_store.get_block_numbers_by_batch(batch).await?;
    let last_block = blocks.and_then(|blocks| blocks.last().copied());
    match last_block {
        Some(last_block) if is_sealed => Ok(last_block),
        _ => {
            let last_batch = rollup_store.get_batch_number().await?.unwrap_or_default();
            Err(eyre::eyre!(
                "Batch {batch} isn't in the rollup store with its blocks, and the last one there is {last_batch}. Nothing was changed"
            ))
        }
    }
}

/// Opens the blockchain store, and returns it along with the header of this block, the last one to
/// keep. It is an error if the store doesn't have the block, or if the batch was sealed with another
/// one, whose hash is `sealed_hash`.
///
/// Batch 0 has no hash. Its block is the genesis one, which the store is opened with.
async fn open_store_with_block(
    datadir: &Path,
    network: Option<Network>,
    block_number: u64,
    sealed_hash: Option<H256>,
    rollup_store: &ethrex_storage_rollup::StoreRollup,
) -> eyre::Result<(Store, BlockHeader)> {
    let Some(network) = network else {
        return Err(eyre::eyre!("Network not provided"));
    };
    let store = crate::initializers::init_store_with_config_and_backend(
        datadir,
        network.get_genesis()?,
        ethrex_storage::StoreConfig::default(),
        Some("ethrexdb-pure"),
    )
    .await?;
    let Some(header) = store.get_block_header(block_number)? else {
        return Err(eyre::eyre!(
            "Block {block_number}, the last one of the batch, isn't in the blockchain store. Nothing was changed"
        ));
    };
    let hash = header.hash();
    if let Some(sealed_hash) = sealed_hash
        && sealed_hash != hash
    {
        return Err(eyre::eyre!(
            "Block {block_number} is {hash:#x} in the blockchain store, and the batch was sealed with {sealed_hash:#x}. Nothing was changed"
        ));
    }
    // Do this before any L1 transaction or rollup deletion. A journal must
    // never resurrect a block explicitly deleted by the operator. After a crash
    // it can have a block that the chain doesn't.
    let journal = datadir.join("ethrexdb.journal");
    if journal.try_exists()? {
        let last_block = store
            .last_block_in_l2_journal(&journal)?
            .unwrap_or_default()
            .max(store.get_latest_block_number()?);
        if last_block > block_number {
            return Err(eyre::eyre!(
                "cannot delete blocks while a sequencer journal is present: the blocks up to {last_block} may be in it. Nothing was changed"
            ));
        }
    }
    if !store.has_block_state(&header)? {
        if store
            .inline_merkle_v2_rollback_floor()
            .is_some_and(|floor| block_number < floor)
        {
            return Err(eyre::eyre!(
                "block {block_number} is below the durable EthrexDB rollback floor"
            ));
        }
        let blockchain = std::sync::Arc::new(Blockchain::new(
            store.clone(),
            BlockchainOptions {
                r#type: BlockchainType::L2(L2Config::default()),
                ..Default::default()
            },
        ));
        ethrex_l2::sequencer::l1_committer::regenerate_state(
            &store,
            rollup_store,
            &blockchain,
            block_number.checked_add(1),
        )
        .await?;
        if !store.has_block_state(&header)? {
            return Err(eyre::eyre!(
                "could not recover the state of block {block_number}"
            ));
        }
    }
    Ok((store, header))
}

/// Makes `last_kept` the head and then deletes the blocks after it.
///
/// If it is interrupted, the head is a block that is there, and doing it again deletes the rest.
async fn delete_blocks_after(store: &Store, last_kept: &BlockHeader) -> eyre::Result<()> {
    info!("Deleting blocks from blockchain store...");
    store
        .forkchoice_update(vec![], last_kept.number, last_kept.hash(), None, None)
        .await?;
    store.remove_blocks_after(last_kept.number).await?;
    Ok(())
}
