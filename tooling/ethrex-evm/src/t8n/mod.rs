//! Geth-compatible t8n (state transition) tool backed by LEVM.
//!
//! Reads a pre-state alloc, block environment, and transaction list; builds
//! the block through the same payload-building pipeline the node uses
//! (`Blockchain::build_payload_t8n`) on an in-memory store; and writes the
//! post-state alloc and execution result in geth's `evm t8n` output formats.

pub mod fork;

mod error;
mod output;
mod tx;
mod types;

use std::path::PathBuf;

use bytes::Bytes;
use clap::Args;
use ethrex_blockchain::{Blockchain, BlockchainOptions, BlockchainType};
use ethrex_common::constants::DEFAULT_OMMERS_HASH;
use ethrex_common::types::{
    BlobSchedule, Block, BlockBody, BlockHeader, ELASTICITY_MULTIPLIER, ForkBlobSchedule, Genesis,
    Transaction, calc_excess_blob_gas, calculate_base_fee_per_gas, compute_receipts_root,
    compute_transactions_root, compute_withdrawals_root,
};
use ethrex_common::{Bloom, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{EngineType, Store};

use error::T8nError;
use output::Rejection;

#[derive(Args)]
pub struct T8nArgs {
    /// Pre-state alloc JSON: a file path, or `stdin` to read it from the
    /// stdin input bundle.
    #[arg(long = "input.alloc", default_value = "alloc.json")]
    pub input_alloc: String,
    /// Block environment JSON: a file path or `stdin`.
    #[arg(long = "input.env", default_value = "env.json")]
    pub input_env: String,
    /// Transactions JSON array: a file path or `stdin`.
    #[arg(long = "input.txs", default_value = "txs.json")]
    pub input_txs: String,
    /// Blob parameters JSON file for the block's fork; when omitted, the
    /// stdin bundle's `blobParams` key or the fork's canonical values apply.
    #[arg(long = "input.blobParams")]
    pub input_blob_params: Option<String>,
    /// Base directory for relative output paths.
    #[arg(long = "output.basedir", default_value = "")]
    pub output_basedir: PathBuf,
    /// Where to write the execution result JSON.
    #[arg(long = "output.result", default_value = "result.json")]
    pub output_result: String,
    /// Where to write the post-state alloc JSON.
    #[arg(long = "output.alloc", default_value = "alloc.json")]
    pub output_alloc: String,
    /// Where to write the RLP of the included transactions.
    #[arg(long = "output.body", default_value = "txs.rlp")]
    pub output_body: String,
    /// Fork to execute under; see the supported list below.
    #[arg(long = "state.fork")]
    pub fork: String,
    /// Chain id.
    #[arg(long = "state.chainid", default_value_t = 1)]
    pub chain_id: u64,
    /// Mining reward. Only `0` and `-1` (no reward) are accepted: pre-merge
    /// forks are not supported.
    #[arg(long = "state.reward", default_value_t = 0, allow_hyphen_values = true)]
    pub reward: i64,
    /// State-test semantics: apply only the transactions, with no system
    /// operations (no beacon-root/history calls, requests, or withdrawals).
    #[arg(long = "state-test", default_value_t = false)]
    pub state_test: bool,
}

pub fn run(args: T8nArgs) -> Result<(), T8nError> {
    if args.reward > 0 {
        return Err(T8nError::Unsupported(
            "positive block rewards (pre-merge forks) are not supported".to_string(),
        ));
    }
    let inputs = types::read_inputs(&args)?;
    let fork = fork::parse_fork(&args.fork)?;
    let mut config = fork::chain_config_for(fork, args.chain_id);
    // Filler-provided blob parameters override the canonical schedule for
    // whichever fork resolves at the block's timestamp.
    if let Some(params) = &inputs.blob_params {
        let to_u64 = |value: U256, field: &str| -> Result<u64, T8nError> {
            u64::try_from(value)
                .map_err(|_| T8nError::Parse("blobParams".to_string(), field.to_string()))
        };
        let schedule = ForkBlobSchedule {
            target: to_u64(params.target, "target")? as u32,
            max: to_u64(params.max, "max")? as u32,
            base_fee_update_fraction: to_u64(
                params.base_fee_update_fraction,
                "baseFeeUpdateFraction",
            )?,
        };
        config.blob_schedule = BlobSchedule {
            cancun: schedule,
            prague: schedule,
            osaka: schedule,
            bpo1: schedule,
            bpo2: schedule,
            bpo3: Some(schedule),
            bpo4: Some(schedule),
            bpo5: Some(schedule),
            amsterdam: Some(schedule),
            hegota: Some(schedule),
        };
    }
    let env = &inputs.env;
    let timestamp = env.current_timestamp;
    let block_hash_cache = env.parsed_block_hashes()?;

    // Parse and convert transactions individually: a malformed transaction
    // becomes a `rejected` entry, not a tool failure.
    let mut rejections: Vec<Rejection> = Vec::new();
    let mut transactions: Vec<Transaction> = Vec::new();
    let mut input_indices: Vec<usize> = Vec::new();
    for (index, value) in inputs.txs.iter().enumerate() {
        let converted = serde_json::from_value::<tx::TxJson>(value.clone())
            .map_err(|e| e.to_string())
            .and_then(|tx_json| tx::to_ethrex_transaction(&tx_json));
        match converted {
            Ok(transaction) => {
                transactions.push(transaction);
                input_indices.push(index);
            }
            Err(error) => rejections.push(Rejection { index, error }),
        }
    }

    // The pre-state alloc becomes the genesis of an in-memory store; the
    // genesis block acts as the parent the payload executes on top of.
    let genesis = Genesis {
        config,
        alloc: inputs.alloc.clone(),
        coinbase: Default::default(),
        difficulty: U256::zero(),
        extra_data: Bytes::new(),
        gas_limit: env.parent_gas_limit.unwrap_or(env.current_gas_limit),
        nonce: 0,
        mix_hash: H256::zero(),
        timestamp: env
            .parent_timestamp
            .unwrap_or_else(|| timestamp.saturating_sub(12)),
        base_fee_per_gas: env.parent_base_fee,
        blob_gas_used: env.parent_blob_gas_used,
        excess_blob_gas: env.parent_excess_blob_gas,
        requests_hash: None,
        block_access_list_hash: None,
        slot_number: env.parent_slot_number,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| T8nError::Store(e.to_string()))?;
    let mut store = Store::new("ethrex-evm-t8n", EngineType::InMemory)
        .map_err(|e| T8nError::Store(e.to_string()))?;
    runtime
        .block_on(store.add_initial_state(genesis.clone()))
        .map_err(|e| T8nError::Store(e.to_string()))?;
    let parent_header = genesis.get_block().header;
    // Prefer the environment's real parent hash (`blockHashes[number-1]`)
    // over the fabricated genesis hash: the EIP-2935 system call writes the
    // payload's parent hash into the history contract, so it must match the
    // test's chain. The genesis-state header is aliased under that hash so
    // parent lookups still resolve.
    let genesis_hash = parent_header.hash();
    let parent_hash = block_hash_cache
        .get(&env.current_number.wrapping_sub(1))
        .copied()
        .unwrap_or(genesis_hash);
    if parent_hash != genesis_hash {
        runtime
            .block_on(store.add_block_header(parent_hash, parent_header.clone()))
            .map_err(|e| T8nError::Store(e.to_string()))?;
    }

    let base_fee_per_gas = env.current_base_fee.or_else(|| {
        calculate_base_fee_per_gas(
            env.current_gas_limit,
            env.parent_gas_limit.unwrap_or(env.current_gas_limit),
            env.parent_gas_used.unwrap_or_default(),
            env.parent_base_fee.unwrap_or_default(),
            ELASTICITY_MULTIPLIER,
        )
    });
    let schedule = config.get_fork_blob_schedule(timestamp);
    let excess_blob_gas = match (env.current_excess_blob_gas, schedule) {
        (None, Some(schedule)) => Some(
            calc_excess_blob_gas(&parent_header, schedule, config.fork(timestamp)).ok_or_else(
                || T8nError::Build("the parent has no valid excess blob gas".to_string()),
            )?,
        ),
        (given, _) => given,
    };
    let withdrawals = config
        .is_shanghai_activated(timestamp)
        .then(|| env.withdrawals.clone().unwrap_or_default());

    // The header is pinned to the environment's values rather than derived
    // from the parent; execution-derived fields (roots, gas used, bloom,
    // BAL hash) are placeholders that `finalize_payload` overwrites.
    let header = BlockHeader {
        parent_hash,
        ommers_hash: *DEFAULT_OMMERS_HASH,
        coinbase: env.current_coinbase,
        state_root: parent_header.state_root,
        transactions_root: compute_transactions_root(&[], &NativeCrypto),
        receipts_root: compute_receipts_root(&[], &NativeCrypto),
        logs_bloom: Bloom::default(),
        difficulty: U256::zero(),
        number: env.current_number,
        gas_limit: env.current_gas_limit,
        gas_used: 0,
        timestamp,
        extra_data: Bytes::new(),
        prev_randao: H256::from(env.current_random.unwrap_or_default().to_big_endian()),
        nonce: 0,
        base_fee_per_gas,
        withdrawals_root: withdrawals
            .as_ref()
            .map(|withdrawals| compute_withdrawals_root(withdrawals, &NativeCrypto)),
        blob_gas_used: config.is_cancun_activated(timestamp).then_some(0),
        excess_blob_gas,
        parent_beacon_block_root: env.parent_beacon_block_root,
        slot_number: config
            .is_amsterdam_activated(timestamp)
            .then(|| env.slot_number.unwrap_or(0)),
        ..Default::default()
    };
    let body = BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        withdrawals,
    };

    let blockchain = Blockchain::new(
        store.clone(),
        BlockchainOptions {
            r#type: BlockchainType::L1,
            ..Default::default()
        },
    );
    // Block-level validity that only shows post-build, as an access list past the EIP-7928
    // item cap: reported as `blockException` so fillers can match expected-invalid blocks.
    // State tests omit it.
    let (result, build_rejections, block_exception) = blockchain
        .build_payload_t8n(
            Block::new(header, body),
            transactions,
            block_hash_cache,
            args.state_test,
        )
        .map_err(|e| T8nError::Build(e.to_string()))?;

    // Map build-time rejection indices (into the converted list) back to
    // input positions and merge with the conversion-time rejections.
    for rejection in build_rejections {
        rejections.push(Rejection {
            index: input_indices[rejection.index],
            error: rejection.error,
        });
    }
    rejections.sort_by_key(|rejection| rejection.index);

    output::write_outputs(&args, &inputs.alloc, &result, &rejections, block_exception)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::Address;
    use ethrex_common::types::GenesisAccount;
    use ethrex_common::types::block_access_list::BlockAccessList;
    use ethrex_rlp::decode::RLPDecode;
    use serde_json::{Value, json};
    use std::path::Path;

    /// Runs the t8n on an Amsterdam block whose gas limit, 30_000, allows 15 access list items,
    /// and whose transaction reads the balance of every precompile: precompiles are warm, so
    /// its 18 reads cost 100 gas each, and the block goes past the limit with the transaction
    /// alone. Returns the result JSON.
    fn run_block_past_the_access_list_limit(state_test: bool) -> Value {
        let dir = std::env::temp_dir().join(format!(
            "ethrex-evm-t8n-{}-{state_test}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let contract = Address::from_low_u64_be(0xbead);
        let mut code = Vec::new();
        for precompile in (0x01..=0x11).chain([0x100u16]) {
            let [high, low] = precompile.to_be_bytes();
            // PUSH2 precompile BALANCE POP
            code.extend([0x61, high, low, 0x31, 0x50]);
        }
        code.push(0x00); // STOP
        let tx = json!({
            "type": "0x2",
            "chainId": "0x1",
            "nonce": "0x0",
            "maxPriorityFeePerGas": "0x1",
            "maxFeePerGas": "0x3b9aca00",
            "gas": "0x7530",
            "to": contract,
            "value": "0x0",
            "input": "0x",
            "accessList": [],
            "v": "0x0",
            "r": "0x1",
            "s": "0x1",
        });
        let sender = serde_json::from_value::<tx::TxJson>(tx.clone())
            .map_err(|e| e.to_string())
            .and_then(|tx| tx::to_ethrex_transaction(&tx))
            .unwrap()
            .sender(&NativeCrypto)
            .unwrap();

        // The system contracts, so that the block's system calls succeed.
        let genesis = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        );
        let mut alloc = Genesis::try_from(Path::new(genesis)).unwrap().alloc;
        let account = |code: Vec<u8>, balance| GenesisAccount {
            code: Bytes::from(code),
            storage: Default::default(),
            balance,
            nonce: 0,
        };
        alloc.insert(contract, account(code, U256::zero()));
        alloc.insert(
            sender,
            account(Vec::new(), U256::from(10u64).pow(18.into())),
        );
        let env = json!({
            "currentCoinbase": Address::from_low_u64_be(0xfeed),
            "currentGasLimit": "0x7530",
            "currentNumber": "0x1",
            "currentTimestamp": "0xc",
            "currentBaseFee": "0x7",
            "currentExcessBlobGas": "0x0",
            "parentBeaconBlockRoot": H256::zero(),
            "slotNumber": "0x1",
            "withdrawals": [],
        });
        let write = |name: &str, value: &Value| {
            let path = dir.join(name);
            std::fs::write(&path, value.to_string()).unwrap();
            path.display().to_string()
        };
        let args = T8nArgs {
            input_alloc: write("alloc.json", &serde_json::to_value(&alloc).unwrap()),
            input_env: write("env.json", &env),
            input_txs: write("txs.json", &json!([tx])),
            input_blob_params: None,
            output_basedir: dir.join("out"),
            output_result: "result.json".to_string(),
            output_alloc: "alloc.json".to_string(),
            output_body: "txs.rlp".to_string(),
            fork: "Amsterdam".to_string(),
            chain_id: 1,
            reward: 0,
            state_test,
        };
        run(args).unwrap();
        let result = std::fs::read_to_string(dir.join("out/result.json")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        serde_json::from_str(&result).unwrap()
    }

    /// The access list of the block in `result`, and its number of items.
    fn access_list_items(result: &Value) -> u64 {
        let encoded = result["blockAccessList"].as_str().unwrap();
        let encoded = hex::decode(encoded.trim_start_matches("0x")).unwrap();
        BlockAccessList::decode(&encoded).unwrap().item_count()
    }

    /// A block past the EIP-7928 item cap has the error of the access list validation as its
    /// `blockException`, and in a state test, none.
    #[test]
    fn block_past_the_access_list_limit_has_a_block_exception_outside_state_tests() {
        let result = run_block_past_the_access_list_limit(false);
        assert_eq!(result["receipts"].as_array().unwrap().len(), 1);
        let items = access_list_items(&result);
        let expected =
            format!("Block access list exceeds gas limit, {items} items exceeds limit of 15");
        assert_eq!(result["blockException"], json!(expected));

        let result = run_block_past_the_access_list_limit(true);
        assert_eq!(result["receipts"].as_array().unwrap().len(), 1);
        assert!(access_list_items(&result) > 15);
        let result = result.as_object().unwrap();
        assert!(!result.contains_key("blockException"), "{result:?}");
    }
}
