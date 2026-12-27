use aligned_sdk::types::Network;
use ethrex_common::types::batch::Batch;
use ethrex_common::types::fee_config::FeeConfig;
use ethrex_common::types::normalize_legacy_withdrawals;
use ethrex_common::types::{Block, BlockHash, BlockNumber};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, types::TxType};
use ethrex_l2_common::prover::{ProverType, verifier_getter};
use ethrex_l2_rpc::signer::Signer;
use ethrex_l2_sdk::{
    build_generic_tx, get_l2_gas_limit as sdk_get_l2_gas_limit, get_last_committed_batch,
    send_tx_bump_gas_exponential_backoff,
};
use ethrex_rpc::{
    EthClient,
    clients::{EthClientError, Overrides},
};
use ethrex_storage::Store;
use ethrex_storage::error::StoreError;
use ethrex_storage_rollup::{RollupStoreError, StoreRollup};
use rand::Rng;
use reqwest::Url;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::sleep;
use tracing::{info, warn};

/// 4-byte ABI selectors for OnChainProposer custom errors.
/// These are the first 4 bytes of keccak256 of the error signature.
/// Used to detect specific revert reasons from the `data` field of RPC error responses.
pub const INVALID_RISC0_PROOF_SELECTOR: &str = "0x14add973";
pub const INVALID_SP1_PROOF_SELECTOR: &str = "0x7ff849b5";
pub const INVALID_TDX_PROOF_SELECTOR: &str = "0x62013a95";
pub const ALIGNED_PROOF_VERIFICATION_FAILED_SELECTOR: &str = "0x44602025";

pub async fn sleep_random(sleep_amount: u64) {
    sleep(random_duration(sleep_amount)).await;
}

pub fn random_duration(sleep_amount: u64) -> Duration {
    let random_noise: u64 = {
        let mut rng = rand::thread_rng();
        rng.gen_range(0..400)
    };
    Duration::from_millis(sleep_amount + random_noise)
}

pub fn system_now_ms() -> Option<u128> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis())
}

pub async fn send_verify_tx(
    encoded_calldata: Vec<u8>,
    eth_client: &EthClient,
    on_chain_proposer_address: Address,
    l1_signer: &Signer,
) -> Result<H256, EthClientError> {
    let gas_price = eth_client.get_gas_price_with_extra(20).await?;

    let verify_tx = build_generic_tx(
        eth_client,
        TxType::EIP1559,
        on_chain_proposer_address,
        l1_signer.address(),
        encoded_calldata.into(),
        Overrides {
            max_fee_per_gas: Some(gas_price),
            max_priority_fee_per_gas: Some(gas_price),
            ..Default::default()
        },
    )
    .await?;

    let verify_tx_hash =
        send_tx_bump_gas_exponential_backoff(eth_client, verify_tx, l1_signer).await?;

    Ok(verify_tx_hash)
}

pub async fn get_needed_proof_types(
    rpc_urls: Vec<Url>,
    on_chain_proposer_address: Address,
) -> Result<Vec<ProverType>, EthClientError> {
    let eth_client = EthClient::new_with_multiple_urls(rpc_urls)?;

    let mut needed_proof_types = vec![];
    for prover_type in ProverType::all() {
        let Some(getter) = verifier_getter(prover_type) else {
            continue;
        };
        let calldata = keccak(getter)[..4].to_vec();

        // response is a boolean 0x00..01 or 0x00..00
        let response = eth_client
            .call(
                on_chain_proposer_address,
                calldata.into(),
                Overrides::default(),
            )
            .await?;

        let required_proof_type = response
            .chars()
            .last()
            .ok_or(EthClientError::InternalError("empty response".to_string()))?
            == '1';
        if required_proof_type {
            info!("{prover_type} proof needed");
            needed_proof_types.push(prover_type);
        }
    }
    if needed_proof_types.is_empty() {
        needed_proof_types.push(ProverType::Exec);
    }

    Ok(needed_proof_types)
}

const DEFAULT_L2_GAS_LIMIT: u64 = 30_000_000;

pub async fn get_l2_gas_limit(
    rpc_urls: Vec<Url>,
    bridge_address: Address,
) -> Result<u64, EthClientError> {
    if bridge_address == Address::zero() {
        warn!("Bridge address is zero, using default L2 gas limit: {DEFAULT_L2_GAS_LIMIT}");
        return Ok(DEFAULT_L2_GAS_LIMIT);
    }
    let eth_client = EthClient::new_with_multiple_urls(rpc_urls)?;
    let gas_limit = sdk_get_l2_gas_limit(&eth_client, bridge_address).await?;
    if gas_limit == 0 {
        return Err(EthClientError::Custom(
            "L2 gas limit fetched from bridge is 0 — is the contract initialized? \
             See docs/l2/deployment/upgrades.md for upgrade instructions."
                .to_string(),
        ));
    }
    info!("Fetched L2 gas limit from bridge contract: {gas_limit}");
    Ok(gas_limit)
}

pub fn resolve_aligned_network(network: &str) -> Network {
    match network {
        "devnet" => Network::Devnet,
        "hoodi" => Network::Hoodi,
        "mainnet" => Network::Mainnet,
        unknown => {
            warn!(
                "Unknown Aligned network '{}', defaulting to devnet. Valid options: devnet, hoodi, mainnet",
                unknown
            );
            Network::Devnet
        }
    }
}

/// A peer batch may have no recorded hash, and even a matching state root
/// does not identify its branch. Check the canonical header against L1.
pub(crate) async fn matches_commitment<E>(
    store: &Store,
    sql: &StoreRollup,
    commitment: ethrex_l2_sdk::LastCommittedBatch,
) -> Result<bool, E>
where
    E: From<StoreError> + From<RollupStoreError>,
{
    let n = commitment.number;
    let Some(number) = sql
        .get_block_numbers_by_batch(n)
        .await?
        .and_then(|v| v.last().copied())
    else {
        return Ok(false);
    };
    let Some(header) = store.get_block_header(number)? else {
        return Ok(false);
    };
    if n == 0 {
        return Ok(number == 0 && header.state_root == commitment.state_root);
    }
    Ok(header.hash() == commitment.last_block_hash
        && header.state_root == commitment.state_root
        && sql.get_state_root_by_batch(n).await? == Some(commitment.state_root)
        && sql
            .get_last_block_hash_by_batch(n)
            .await?
            .is_none_or(|h| h == commitment.last_block_hash))
}

pub async fn node_is_up_to_date<E>(
    eth_client: &EthClient,
    on_chain_proposer_address: Address,
    rollup_storage: &StoreRollup,
) -> Result<bool, E>
where
    E: From<EthClientError> + From<RollupStoreError>,
{
    let last_committed_batch_number =
        get_last_committed_batch(eth_client, on_chain_proposer_address).await?;

    let is_up_to_date = rollup_storage
        .contains_batch(&last_committed_batch_number)
        .await?;

    Ok(is_up_to_date)
}

/// Reads a block from immutable local history, normalizing the legacy
/// omitted-withdrawals body shape that older ethrex versions stored (see
/// [`normalize_legacy_withdrawals`]).
///
/// Every read of a stored block that can end up in a batch has to go through
/// here, and the reason is byte-equality rather than canonicality: the guest
/// re-encodes the blocks it is handed and KZG-checks the result against the
/// committed blob, while `BlockBody`'s RLP omits an absent `withdrawals` field
/// and writes `0xc0` for an empty one. A block read with normalization on the
/// path that builds the blob and without it on the path that builds the prover
/// input therefore differs by one byte, and the mismatch surfaces inside the
/// zkVM as `InvalidBlobProof`.
///
/// Returns `Ok(None)` when the body is absent, which callers walking forward
/// through the chain read as "no further block yet" rather than as an error.
/// Never use this for blocks received from the network.
pub async fn read_trusted_block(
    store: &Store,
    block_number: BlockNumber,
) -> Result<Option<Block>, StoreError> {
    let Some(hash) = store.get_canonical_block_hash(block_number).await? else {
        return Ok(None);
    };
    read_trusted_block_by_hash(store, hash).await
}

/// Same as [`read_trusted_block`] for the block with the given hash, canonical or not.
///
/// The header and the body are both looked up by the hash. Another block can become the one at
/// its height in between two reads by number.
pub async fn read_trusted_block_by_hash(
    store: &Store,
    hash: BlockHash,
) -> Result<Option<Block>, StoreError> {
    let Some(body) = store.get_block_body_by_hash(hash).await? else {
        return Ok(None);
    };
    let header = store.get_block_header_by_hash(hash)?.ok_or_else(|| {
        StoreError::Custom(format!(
            "found a body but no header for block {hash:#x} in storage"
        ))
    })?;

    let mut block = Block::new(header, body);
    normalize_legacy_withdrawals(&block.header, &mut block.body);

    Ok(Some(block))
}

/// Returns the hashes of a batch's blocks, in order: the chain that ends at `last_block_hash`,
/// whatever the canonical one is.
pub fn batch_block_hashes(
    batch: &Batch,
    last_block_hash: BlockHash,
    store: &Store,
) -> Result<Vec<BlockHash>, StoreError> {
    let mut hashes = Vec::new();
    let mut hash = last_block_hash;
    for block_number in (batch.first_block..=batch.last_block).rev() {
        let header = store.get_block_header_by_hash(hash)?.ok_or_else(|| {
            StoreError::Custom(format!(
                "header of block {block_number}, {hash:#x}, not found in storage"
            ))
        })?;
        if header.number != block_number {
            return Err(StoreError::Custom(format!(
                "expected block {block_number}, {hash:#x} is block {}",
                header.number
            )));
        }
        hashes.push(hash);
        hash = header.parent_hash;
    }
    hashes.reverse();
    Ok(hashes)
}

/// Reads a batch's blocks, the ones up to `last_block_hash`, and their respective fee configs
/// from the local stores, through [`read_trusted_block_by_hash`].
pub async fn fetch_blocks_with_respective_fee_configs<E>(
    batch: &Batch,
    last_block_hash: BlockHash,
    store: &Store,
    rollup_store: &StoreRollup,
) -> Result<(Vec<Block>, Vec<FeeConfig>), E>
where
    E: From<StoreError> + From<RollupStoreError>,
{
    let mut blocks = Vec::new();
    let mut fee_configs = vec![];

    for hash in batch_block_hashes(batch, last_block_hash, store)? {
        let (block, fee_config) =
            fetch_block_with_fee_config::<E>(hash, store, rollup_store).await?;
        blocks.push(block);
        fee_configs.push(fee_config);
    }

    Ok((blocks, fee_configs))
}

/// Reads a block and its fee config from the local stores, through
/// [`read_trusted_block_by_hash`].
pub async fn fetch_block_with_fee_config<E>(
    block_hash: BlockHash,
    store: &Store,
    rollup_store: &StoreRollup,
) -> Result<(Block, FeeConfig), E>
where
    E: From<StoreError> + From<RollupStoreError>,
{
    let block = read_trusted_block_by_hash(store, block_hash)
        .await?
        .ok_or(StoreError::Custom(
            "failed to retrieve block body from storage".to_string(),
        ))?;

    let fee_config = rollup_store
        .get_fee_config_by_block(block_hash)
        .await?
        .ok_or(RollupStoreError::Custom("Fee config not found".to_string()))?;

    Ok((block, fee_config))
}

/// Returns the git commit hash of the current build.
pub fn get_git_commit_hash() -> String {
    env!("VERGEN_GIT_SHA").to_string()
}

const BATCH_CHECKPOINT_PREFIX: &str = "checkpoint_batch_";

pub fn batch_checkpoint_name(batch_number: u64) -> String {
    format!("{BATCH_CHECKPOINT_PREFIX}{batch_number}")
}

/// Returns the numbers of the batches that have a checkpoint directory, in no order.
pub fn batches_with_checkpoint(checkpoints_dir: &std::path::Path) -> std::io::Result<Vec<u64>> {
    let mut batches = Vec::new();
    let entries = match std::fs::read_dir(checkpoints_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(batches),
        entries => entries?,
    };
    for entry in entries {
        let name = entry?.file_name();
        let number = name
            .to_str()
            .and_then(|name| name.strip_prefix(BATCH_CHECKPOINT_PREFIX))
            .and_then(|number| number.parse().ok());
        // Other names can be read as a number too, like the ones with zeros before it.
        batches.extend(number.filter(|number| name == *batch_checkpoint_name(*number)));
    }
    Ok(batches)
}

/// Removes the checkpoint directory for the previous batch (`checkpoint_batch_{batch_number - 1}`).
/// No-op when `batch_number` is 0.
pub fn remove_batch_checkpoint(checkpoints_dir: &std::path::Path, batch_number: u64) {
    let Some(prev) = batch_number.checked_sub(1) else {
        return;
    };
    let cp = checkpoints_dir.join(batch_checkpoint_name(prev));
    if cp.exists() {
        let _ = std::fs::remove_dir_all(&cp).inspect_err(|e| {
            tracing::error!("Failed to remove checkpoint {cp:?}: {e}");
        });
    }
}
