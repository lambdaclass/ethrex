use std::{
    fs::{File, OpenOptions, read_to_string},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
};

use bytes::Bytes;
use clap::Parser;
use ethrex_common::H256;
use ethrex_common::constants::TX_MAX_GAS_LIMIT_AMSTERDAM;
use ethrex_common::utils::keccak;
use ethrex_common::{
    Address, U256,
    types::{Genesis, GenesisError, TxType, child_gas_limits},
};
use ethrex_l2::sequencer::native_rollup::settlement::{
    BLOCK_INPUT_RESERVE, MIN_L2_GAS_LIMIT, can_settle, check_l2_rules,
};
use ethrex_l2::sequencer::utils::get_git_commit_hash;
use ethrex_l2_common::{calldata::Value, prover::ProverType, utils::get_address_from_secret_key};
use ethrex_l2_rpc::signer::{LocalSigner, Signer};
use ethrex_l2_sdk::{
    build_generic_tx, calldata::encode_calldata, create2_deploy_from_bytecode_no_wait,
    initialize_contract_no_wait, send_generic_transaction, wait_for_transaction_receipt,
};
use ethrex_l2_sdk::{deploy_with_proxy_from_bytecode_no_wait, register_fee_token_no_wait};
use ethrex_rpc::{
    EthClient,
    clients::Overrides,
    types::block_identifier::{BlockIdentifier, BlockTag},
};
use tracing::{debug, error, info, trace, warn};

use ethrex_l2_sdk::DeployError;
use ethrex_rpc::clients::{EthClientError, eth::errors::CalldataEncodeError};

use clap::ArgAction;
use ethrex_common::H160;
use hex::FromHexError;
use secp256k1::SecretKey;
use url::Url;

use ethrex_config::networks::{
    LOCAL_DEVNET_GENESIS_CONTENTS, LOCAL_DEVNET_PRIVATE_KEYS, LOCAL_DEVNETL2_GENESIS_CONTENTS,
};

use ethrex_common::types::GenesisAccount;

#[derive(Parser)]
pub struct DeployerOptions {
    #[arg(
        long = "eth-rpc-url",
        value_name = "RPC_URL",
        env = "ETHREX_ETH_RPC_URL",
        help_heading = "Eth options"
    )]
    pub rpc_url: Url,
    #[arg(
        long,
        default_value = "10000000000",
        value_name = "UINT64",
        env = "ETHREX_MAXIMUM_ALLOWED_MAX_FEE_PER_GAS",
        help_heading = "Eth options"
    )]
    pub maximum_allowed_max_fee_per_gas: u64,
    #[arg(
        long,
        default_value = "10000000000",
        value_name = "UINT64",
        env = "ETHREX_MAXIMUM_ALLOWED_MAX_FEE_PER_BLOB_GAS",
        help_heading = "Eth options"
    )]
    pub maximum_allowed_max_fee_per_blob_gas: u64,
    #[arg(
        long,
        value_name = "PRIVATE_KEY",
        value_parser = parse_private_key,
        env = "ETHREX_DEPLOYER_L1_PRIVATE_KEY",
        help_heading = "Deployer options",
        help = "Private key corresponding of a funded account that will be used for L1 contract deployment.",
    )]
    pub private_key: SecretKey,
    #[arg(
        long,
        default_value = "10",
        value_name = "UINT64",
        env = "ETHREX_ETH_MAX_NUMBER_OF_RETRIES",
        help_heading = "Eth options"
    )]
    pub max_number_of_retries: u64,
    #[arg(
        long,
        default_value = "2",
        value_name = "UINT64",
        env = "ETHREX_ETH_BACKOFF_FACTOR",
        help_heading = "Eth options"
    )]
    pub backoff_factor: u64,
    #[arg(
        long,
        default_value = "96",
        value_name = "UINT64",
        env = "ETHREX_ETH_MIN_RETRY_DELAY",
        help_heading = "Eth options"
    )]
    pub min_retry_delay: u64,
    #[arg(
        long,
        default_value = "1800",
        value_name = "UINT64",
        env = "ETHREX_ETH_MAX_RETRY_DELAY",
        help_heading = "Eth options"
    )]
    pub max_retry_delay: u64,
    #[arg(
        long,
        value_name = "PATH",
        env = "ETHREX_DEPLOYER_ENV_FILE_PATH",
        help_heading = "Deployer options",
        help = "Path to the .env file."
    )]
    pub env_file_path: Option<PathBuf>,
    #[arg(
        long,
        default_value = "false",
        value_name = "BOOLEAN",
        env = "ETHREX_DEPLOYER_DEPLOY_RICH",
        action = ArgAction::SetTrue,
        help_heading = "Deployer options",
        help = "If set to true, it will deposit ETH from L1 rich wallets to L2 accounts."
    )]
    pub deposit_rich: bool,
    #[arg(
        long,
        value_name = "PATH",
        env = "ETHREX_DEPLOYER_PRIVATE_KEYS_FILE_PATH",
        required_if_eq("deposit_rich", "true"),
        help_heading = "Deployer options",
        help = "Path to the file containing the private keys of the rich accounts. The default is ../../fixtures/keys/private_keys_l1.txt"
    )]
    pub private_keys_file_path: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        env = "ETHREX_DEPLOYER_GENESIS_L1_PATH",
        required_if_eq("deposit_rich", "true"),
        help_heading = "Deployer options",
        help = "Path to the genesis file. The default is ../../fixtures/genesis/l1.json"
    )]
    pub genesis_l1_path: Option<PathBuf>,
    #[arg(
        long,
        value_name = "PATH",
        env = "ETHREX_DEPLOYER_GENESIS_L2_PATH",
        help_heading = "Deployer options",
        help = "Path to the l2 genesis file. The default is ../../fixtures/genesis/l2.json"
    )]
    pub genesis_l2_path: PathBuf,
    #[arg(
        long = "committer.l1-address",
        default_value = "0x3d1e15a1a55578f7c920884a9943b3b35d0d885b",
        value_name = "ADDRESS",
        env = "ETHREX_DEPLOYER_COMMITTER_L1_ADDRESS",
        help_heading = "Deployer options",
        help = "Address of the L1 committer account. This is the address of the account that commits the batches in L1."
    )]
    pub committer_l1_address: Address,
    #[arg(
        long = "proof-sender.l1-address",
        default_value = "0xE25583099BA105D9ec0A67f5Ae86D90e50036425",
        value_name = "ADDRESS",
        env = "ETHREX_DEPLOYER_PROOF_SENDER_L1_ADDRESS",
        help_heading = "Deployer options",
        help = "Address of the L1 proof sender account. This is the address of the account that sends the proofs to be verified in L1."
    )]
    pub proof_sender_l1_address: Address,
    #[arg(
        long,
        default_value = "false",
        value_name = "BOOLEAN",
        env = "ETHREX_L2_RISC0",
        action = ArgAction::Set,
        help_heading = "Deployer options",
        help = "If true, L2 will require Risc0 proofs to validate batch proofs and settle state."
    )]
    pub risc0: bool,
    #[arg(
        long = "risc0.verifier-address",
        value_name = "ADDRESS",
        env = "ETHREX_DEPLOYER_RISC0_VERIFIER_ADDRESS",
        help_heading = "Deployer options"
    )]
    pub risc0_verifier_address: Option<Address>,
    #[arg(
        long,
        default_value = "false",
        value_name = "BOOLEAN",
        env = "ETHREX_L2_SP1",
        action = ArgAction::Set,
        help_heading = "Deployer options",
        help = "If true, L2 will require SP1 proofs to validate batch proofs and settle state."
    )]
    pub sp1: bool,
    #[arg(
        long = "sp1.verifier-address",
        value_name = "ADDRESS",
        env = "ETHREX_DEPLOYER_SP1_VERIFIER_ADDRESS",
        help_heading = "Deployer options",
        help = "If no verifier address is provided, contract deployer will deploy the SP1 verifier"
    )]
    pub sp1_verifier_address: Option<Address>,
    #[arg(
        long,
        default_value = "false",
        value_name = "BOOLEAN",
        env = "ETHREX_L2_TDX",
        action = ArgAction::Set,
        help_heading = "Deployer options",
        help = "If true, L2 will require TDX proofs to validate batch proofs and settle state."
    )]
    pub tdx: bool,
    #[arg(
        long = "tdx.verifier-address",
        value_name = "ADDRESS",
        env = "ETHREX_DEPLOYER_TDX_VERIFIER_ADDRESS",
        help_heading = "Deployer options",
        help = "If no verifier address is provided, contract deployer will deploy the TDX verifier"
    )]
    pub tdx_verifier_address: Option<Address>,
    #[arg(
        long,
        default_value = "false",
        value_name = "BOOLEAN",
        env = "ETHREX_L2_ALIGNED",
        action = ArgAction::Set,
        help_heading = "Deployer options",
        help = "If true, L2 will verify proofs using Aligned Layer instead of smart contract verifiers."
    )]
    pub aligned: bool,
    #[arg(
        long = "aligned.aggregator-address",
        value_name = "ADDRESS",
        env = "ETHREX_DEPLOYER_ALIGNED_AGGREGATOR_ADDRESS",
        help_heading = "Deployer options"
    )]
    pub aligned_aggregator_address: Option<Address>,
    #[arg(
        long,
        default_value = "false",
        value_name = "BOOLEAN",
        action = ArgAction::SetTrue,
        env = "ETHREX_DEPLOYER_RANDOMIZE_CONTRACT_DEPLOYMENT",
        help_heading = "Deployer options",
        help = "If set to false, the deployed contract addresses will be deterministic."
    )]
    pub randomize_contract_deployment: bool,
    #[arg(
        long,
        default_value = "false",
        value_name = "BOOLEAN",
        env = "ETHREX_L2_VALIDIUM",
        action = ArgAction::Set,
        help_heading = "Deployer options",
        help = "If true, L2 will run on validium mode as opposed to the default rollup mode, meaning it will not publish blobs to the L1."
    )]
    pub validium: bool,
    #[arg(
        long,
        value_name = "ADDRESS",
        env = "ETHREX_ON_CHAIN_PROPOSER_OWNER",
        help_heading = "Deployer options",
        help = "Address of the owner of the OnChainProposer contract, who can upgrade the contract.",
        required_unless_present = "native_rollups",
        conflicts_with = "native_rollups"
    )]
    pub on_chain_proposer_owner: Option<Address>,
    #[arg(
        long,
        value_name = "ADDRESS",
        env = "ETHREX_BRIDGE_OWNER",
        help_heading = "Deployer options",
        help = "Address of the owner of the CommonBridge contract, who can upgrade the contract.",
        required_unless_present = "native_rollups",
        conflicts_with = "native_rollups"
    )]
    pub bridge_owner: Option<Address>,
    #[arg(
        long,
        value_name = "PRIVATE_KEY",
        value_parser = parse_private_key,
        env = "ETHREX_BRIDGE_OWNER_PK",
        help_heading = "Deployer options",
        help = "Private key of the owner of the CommonBridge contract. If set, the deployer will send a transaction to accept the ownership.",
        requires = "bridge_owner"
    )]
    pub bridge_owner_pk: Option<SecretKey>,
    #[arg(
        long,
        value_name = "PRIVATE_KEY",
        env = "ETHREX_ON_CHAIN_PROPOSER_OWNER_PK",
        help_heading = "Deployer options",
        help = "Private key of the owner of the OnChainProposer contract. If set, the deployer will send a transaction to accept the ownership.",
        requires = "on_chain_proposer_owner"
    )]
    pub on_chain_proposer_owner_pk: Option<SecretKey>,
    #[arg(
        long,
        value_name = "PATH",
        env = "ETHREX_SP1_VERIFICATION_KEY_PATH",
        help_heading = "Deployer options",
        help = "Path to the SP1 verification key. This is used for proof verification."
    )]
    pub sp1_vk_path: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        env = "ETHREX_RISC0_VERIFICATION_KEY_PATH",
        help_heading = "Deployer options",
        help = "Path to the Risc0 image id / verification key. This is used for proof verification."
    )]
    pub risc0_vk_path: Option<String>,
    #[arg(
        long,
        default_value = "false",
        value_name = "BOOLEAN",
        env = "ETHREX_DEPLOYER_DEPLOY_BASED_CONTRACTS",
        action = ArgAction::SetTrue,
        help_heading = "Deployer options",
        help = "If set to true, it will deploy the SequencerRegistry contract and a modified OnChainProposer contract."
    )]
    pub deploy_based_contracts: bool,
    #[arg(
        long,
        value_name = "ADDRESS",
        env = "ETHREX_DEPLOYER_SEQUENCER_REGISTRY_OWNER",
        required_if_eq("deploy_based_contracts", "true"),
        help_heading = "Deployer options",
        help = "Address of the owner of the SequencerRegistry contract, who can upgrade the contract."
    )]
    pub sequencer_registry_owner: Option<Address>,
    #[arg(
        long,
        default_value = "3000",
        env = "ETHREX_ON_CHAIN_PROPOSER_INCLUSION_MAX_WAIT",
        help_heading = "Deployer options",
        help = "Deadline in seconds for the sequencer to process a privileged transaction."
    )]
    pub inclusion_max_wait: u64,
    #[arg(
        long = "l2-gas-limit",
        default_value = "30000000",
        env = "ETHREX_L2_GAS_LIMIT",
        help_heading = "Deployer options",
        help = "L2 block gas limit. Stored in CommonBridge and used to bound privileged transaction gas."
    )]
    pub l2_gas_limit: u64,
    #[arg(
        long,
        default_value = "false",
        env = "ETHREX_USE_COMPILED_GENESIS",
        action = ArgAction::Set,
        help_heading = "Deployer options",
        help = "Genesis data is extracted at compile time, used for development"
    )]
    pub use_compiled_genesis: bool,
    #[arg(
        long = "router.deploy",
        default_value = "false",
        env = "ETHREX_SHARED_BRIDGE_DEPLOY_ROUTER",
        help_heading = "Deployer options",
        help = "If set, the deployer will deploy the shared bridge router contract. Default to false",
        conflicts_with = "router"
    )]
    pub deploy_router: bool,
    #[arg(
        long = "router.address",
        value_name = "ADDRESS",
        env = "ETHREX_SHARED_BRIDGE_ROUTER_ADDRESS",
        help_heading = "Deployer options",
        help = "The address of the shared bridge router"
    )]
    pub router: Option<Address>,
    #[arg(
        long,
        value_name = "ADDRESS",
        env = "ETHREX_DEPLOYER_INITIAL_FEE_TOKEN",
        help_heading = "Deployer options",
        help = "This address will be registered as an initial fee token"
    )]
    pub initial_fee_token: Option<Address>,
    #[arg(
        long = "native-rollups",
        default_value = "false",
        value_name = "BOOLEAN",
        env = "ETHREX_NATIVE_ROLLUPS",
        action = ArgAction::SetTrue,
        help_heading = "Native rollups options",
        help = "If set, deploy NativeRollup.sol instead of the standard L2 contracts."
    )]
    pub native_rollups: bool,
    #[arg(
        long = "native-rollups.relayer-pk",
        value_name = "PRIVATE_KEY",
        value_parser = parse_private_key,
        env = "ETHREX_NATIVE_ROLLUPS_RELAYER_PK",
        help_heading = "Native rollups options",
        help = "Private key for the relayer account on L2 (signs processL1Message txs). Required with --native-rollups."
    )]
    pub native_rollups_relayer_pk: Option<SecretKey>,
    #[arg(
        long = "native-rollups.advancer-address",
        value_name = "ADDRESS",
        env = "ETHREX_NATIVE_ROLLUPS_ADVANCER_ADDRESS",
        help_heading = "Native rollups options",
        help = "L1 address authorized to call NativeRollup.advance(). Defaults to the deployer address."
    )]
    pub native_rollups_advancer_address: Option<Address>,
    #[arg(
        long = "native-rollups.finality-delay",
        value_name = "SECONDS",
        env = "ETHREX_NATIVE_ROLLUPS_FINALITY_DELAY",
        help_heading = "Native rollups options",
        help = "Seconds a state root must age on L1 before its withdrawals can be claimed (NativeRollup.FINALITY_DELAY, immutable). Required with --native-rollups — no default, so a deploy can't silently bake 0. Pass 0 explicitly for a local demo (instant finality); production must pass a reorg-safe value."
    )]
    pub native_rollups_finality_delay: Option<u64>,
}

impl Default for DeployerOptions {
    fn default() -> Self {
        Self {
            rpc_url: Url::parse("http://localhost:8545")
                .expect("Unreachable error. URL is hardcoded"),
            maximum_allowed_max_fee_per_gas: 10_000_000_000,
            maximum_allowed_max_fee_per_blob_gas: 10_000_000_000,
            max_number_of_retries: 10,
            backoff_factor: 2,
            min_retry_delay: 96,
            max_retry_delay: 1800,
            #[allow(clippy::unwrap_used)]
            private_key: SecretKey::from_slice(
                H256([
                    0x38, 0x5c, 0x54, 0x64, 0x56, 0xb6, 0xa6, 0x03, 0xa1, 0xcf, 0xca, 0xa9, 0xec,
                    0x94, 0x94, 0xba, 0x48, 0x32, 0xda, 0x08, 0xdd, 0x6b, 0xcf, 0x4d, 0xe9, 0xa7,
                    0x1e, 0x4a, 0x01, 0xb7, 0x49, 0x24,
                ])
                .as_bytes(),
            )
            .unwrap(),
            env_file_path: Some(PathBuf::from(".env")),
            deposit_rich: true,
            private_keys_file_path: None,
            genesis_l1_path: Some("../../fixtures/genesis/l1.json".into()),
            genesis_l2_path: "../../fixtures/genesis/l2.json".into(),
            // 0x3d1e15a1a55578f7c920884a9943b3b35d0d885b
            committer_l1_address: H160([
                0x3d, 0x1e, 0x15, 0xa1, 0xa5, 0x55, 0x78, 0xf7, 0xc9, 0x20, 0x88, 0x4a, 0x99, 0x43,
                0xb3, 0xb3, 0x5d, 0x0d, 0x88, 0x5b,
            ]),
            // 0xE25583099BA105D9ec0A67f5Ae86D90e50036425
            proof_sender_l1_address: H160([
                0xe2, 0x55, 0x83, 0x09, 0x9b, 0xa1, 0x05, 0xd9, 0xec, 0x0a, 0x67, 0xf5, 0xae, 0x86,
                0xd9, 0x0e, 0x50, 0x03, 0x64, 0x25,
            ]),
            risc0: false,
            risc0_verifier_address: None,
            sp1: false,
            sp1_verifier_address: None,
            tdx: false,
            tdx_verifier_address: None,
            aligned: false,
            aligned_aggregator_address: None,
            randomize_contract_deployment: false,
            validium: false,
            // 0x4417092b70a3e5f10dc504d0947dd256b965fc62
            // Private Key: 0x941e103320615d394a55708be13e45994c7d93b932b064dbcb2b511fe3254e2e
            // (also found on fixtures/keys/private_keys_l1.txt)
            on_chain_proposer_owner: Some(H160([
                0x44, 0x17, 0x09, 0x2b, 0x70, 0xa3, 0xe5, 0xf1, 0x0d, 0xc5, 0x04, 0xd0, 0x94, 0x7d,
                0xd2, 0x56, 0xb9, 0x65, 0xfc, 0x62,
            ])),
            // 0x4417092b70a3e5f10dc504d0947dd256b965fc62
            bridge_owner: Some(H160([
                0x44, 0x17, 0x09, 0x2b, 0x70, 0xa3, 0xe5, 0xf1, 0x0d, 0xc5, 0x04, 0xd0, 0x94, 0x7d,
                0xd2, 0x56, 0xb9, 0x65, 0xfc, 0x62,
            ])),
            // Private Key: 0x941e103320615d394a55708be13e45994c7d93b932b064dbcb2b511fe3254e2e
            bridge_owner_pk: Some(
                SecretKey::from_slice(
                    H256::from_str(
                        "941e103320615d394a55708be13e45994c7d93b932b064dbcb2b511fe3254e2e",
                    )
                    .expect("Bridge owner private key is a valid hex string")
                    .as_bytes(),
                )
                .expect("Bridge owner private key is valid"),
            ),
            on_chain_proposer_owner_pk: None,
            sp1_vk_path: None,
            risc0_vk_path: None,
            deploy_based_contracts: false,
            sequencer_registry_owner: None,
            inclusion_max_wait: 3000,
            // Native-rollup L2 blocks are re-executed on L1 by the EXECUTE precompile,
            // which charges `l2GasLimit` of *regular/compute* gas. EIP-8037 (Amsterdam+)
            // caps a tx's regular gas at TX_MAX_GAS_LIMIT_AMSTERDAM (2^24 ≈ 16.77M), so
            // l2GasLimit must stay below that (with headroom for the witness charge and
            // the 63/64 call-gas rule) or advance() can never fund EXECUTE. 15M leaves
            // room for an EXECUTE input of ~43 KB; see `native_rollup::settlement`.
            l2_gas_limit: 15_000_000,
            use_compiled_genesis: true,
            router: None,
            deploy_router: false,
            initial_fee_token: None,
            native_rollups: false,
            native_rollups_relayer_pk: None,
            native_rollups_advancer_address: None,
            native_rollups_finality_delay: None,
        }
    }
}

pub fn parse_private_key(s: &str) -> eyre::Result<SecretKey> {
    Ok(SecretKey::from_slice(&parse_hex(s)?)?)
}

pub fn parse_hex(s: &str) -> eyre::Result<Bytes, FromHexError> {
    match s.strip_prefix("0x") {
        Some(s) => hex::decode(s).map(Into::into),
        None => hex::decode(s).map(Into::into),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DeployerError {
    #[error("The path is not a valid utf-8 string")]
    FailedToGetStringFromPath,
    #[error("Deployer setup error: {0} not set")]
    ConfigValueNotSet(String),
    #[error("Deployer EthClient error: {0}")]
    EthClientError(#[from] EthClientError),
    #[error("Deployer decoding error: {0}")]
    DecodingError(String),
    #[error("Failed to encode calldata: {0}")]
    CalldataEncodeError(#[from] CalldataEncodeError),
    #[error("Failed to deploy contract: {0}")]
    FailedToDeployContract(#[from] DeployError),
    #[error("Deployment subtask failed: {0}")]
    DeploymentSubtaskFailed(String),
    #[error("Internal error: {0}")]
    InternalError(String),
    #[error("IO error: {0}")]
    IO(#[from] std::io::Error),
    #[error(
        "Contract bytecode not found. Make sure to compile the deployer with `COMPILE_CONTRACTS` set."
    )]
    BytecodeNotFound,
    #[error("Failed to parse genesis")]
    Genesis,
    #[error("Failed to read the genesis {0}: {1}")]
    GenesisFile(PathBuf, GenesisError),
    #[error("Transaction receipt error")]
    TransactionReceiptError,
}

/// Bytecode of the Router contract.
/// This is generated by the [build script](./build.rs).
const ROUTER_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/Router.bytecode"
));

/// Bytecode of the OnChainProposer contract.
/// This is generated by the [build script](./build.rs).
const ON_CHAIN_PROPOSER_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/OnChainProposer.bytecode"
));

/// Bytecode of the CommonBridge contract.
/// This is generated by the [build script](./build.rs).
const COMMON_BRIDGE_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/CommonBridge.bytecode"
));

/// Bytecode of the based OnChainProposer contract.
/// This is generated by the [build script](./build.rs).
const ON_CHAIN_PROPOSER_BASED_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/OnChainProposerBased.bytecode"
));

/// Bytecode of the SequencerRegistry contract.
/// This is generated by the [build script](./build.rs).
const SEQUENCER_REGISTRY_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/SequencerRegistry.bytecode"
));

/// Bytecode of the Timelock contract.
/// This is generated by the [build script](./build.rs).
const TIMELOCK_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/Timelock.bytecode"
));

/// Bytecode of the SP1Verifier contract.
/// This is generated by the [build script](./build.rs).
const SP1_VERIFIER_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/SP1Verifier.bytecode"
));

/// Creation bytecode of the NativeRollup contract (for deployment to L1).
const NATIVE_ROLLUP_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/NativeRollup.bytecode"
));

/// Runtime bytecode of the L2Bridge contract (for L2 genesis predeploy).
const L2_BRIDGE_RUNTIME_BYTECODE: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/contracts/solc_out/L2Bridge.bytecode"
));

const INITIALIZE_ON_CHAIN_PROPOSER_SIGNATURE_BASED: &str = "initialize(bool,address,bool,bool,bool,bool,address,address,address,address,bytes32,bytes32,bytes32,bytes32,address,uint256,address)";
const INITIALIZE_ON_CHAIN_PROPOSER_SIGNATURE: &str = "initialize(bool,address,bool,bool,bool,bool,address,address,address,address,bytes32,bytes32,bytes32,bytes32,uint256,address)";
const INITIALIZE_TIMELOCK_SIGNATURE: &str = "initialize(uint256,address[],address,address,address)";

const TRANSFER_OWNERSHIP_SIGNATURE: &str = "transferOwnership(address)";
const ACCEPT_OWNERSHIP_SIGNATURE: &str = "acceptOwnership()";
const BRIDGE_INITIALIZER_SIGNATURE: &str =
    "initialize(address,address,uint256,address,uint256,uint256)";
const ROUTER_INITIALIZER_SIGNATURE: &str = "initialize(address)";
const ROUTER_REGISTER_SIGNATURE: &str = "register(uint256,address)";

// Gas limit for deploying and initializing contracts
// Needed to avoid estimating gas of initializations when the
// deploy transaction is still pending
const TRANSACTION_GAS_LIMIT: u64 = 10_000_000;

// NativeRollup.sol is a large contract (~14 KiB runtime). At Amsterdam+ the
// EIP-8037 code-deposit cost is ~1530 gas per code byte, so deploying it costs
// ~23M gas — far above TRANSACTION_GAS_LIMIT. Give the native-rollup deploy its
// own higher limit (kept below the native L1 block gas limit).
const NATIVE_ROLLUP_DEPLOY_GAS_LIMIT: u64 = 60_000_000;

#[derive(Clone)]
pub struct ContractAddresses {
    pub on_chain_proposer_address: Address,
    pub bridge_address: Address,
    pub sp1_verifier_address: Address,
    pub risc0_verifier_address: Address,
    pub tdx_verifier_address: Address,
    pub sequencer_registry_address: Address,
    pub aligned_aggregator_address: Address,
    pub router: Option<Address>,
    pub timelock_address: Option<Address>,
}

fn read_genesis(path: &Path) -> Result<Genesis, DeployerError> {
    Genesis::try_from(path).map_err(|e| DeployerError::GenesisFile(path.to_path_buf(), e))
}

/// The genesis of the L1, whose rich accounts make the deposits of `--deposit-rich`.
fn read_l1_genesis(opts: &DeployerOptions) -> Result<Genesis, DeployerError> {
    if opts.use_compiled_genesis {
        return serde_json::from_str(LOCAL_DEVNET_GENESIS_CONTENTS)
            .map_err(|_| DeployerError::Genesis);
    }
    let genesis_path = opts.genesis_l1_path.as_ref();
    read_genesis(genesis_path.ok_or(DeployerError::ConfigValueNotSet(
        "--genesis-l1-path".to_string(),
    ))?)
}

pub async fn deploy_l1_contracts(
    opts: DeployerOptions,
) -> Result<ContractAddresses, DeployerError> {
    info!("Starting deployer binary");
    let signer: Signer = LocalSigner::new(opts.private_key).into();

    let eth_client = EthClient::new_with_config(
        vec![opts.rpc_url.clone()],
        opts.max_number_of_retries,
        opts.backoff_factor,
        opts.min_retry_delay,
        opts.max_retry_delay,
        Some(opts.maximum_allowed_max_fee_per_gas),
        Some(opts.maximum_allowed_max_fee_per_blob_gas),
    )?;

    info!("Deploying contracts");

    let genesis: Genesis = if opts.use_compiled_genesis {
        serde_json::from_str(LOCAL_DEVNETL2_GENESIS_CONTENTS).map_err(|_| DeployerError::Genesis)?
    } else {
        read_genesis(&opts.genesis_l2_path)?
    };
    // Only the deposits need it, and they come last. One that cannot be read stops the deployment
    // here, before anything is sent to the L1.
    let genesis_l1 = opts
        .deposit_rich
        .then(|| read_l1_genesis(&opts))
        .transpose()?;

    let (contract_addresses, deploy_tx_hashes) =
        deploy_contracts(&eth_client, &opts, &signer).await?;

    info!("Initializing contracts");

    let initialize_tx_hashes = initialize_contracts(
        contract_addresses.clone(),
        &eth_client,
        &opts,
        &genesis,
        &signer,
    )
    .await?;

    info!("Waiting for transactions receipts");

    for tx_hash in deploy_tx_hashes.iter().chain(initialize_tx_hashes.iter()) {
        if *tx_hash == H256::default() {
            continue;
        }
        let receipt = wait_for_transaction_receipt(*tx_hash, &eth_client, 100).await?;
        if !receipt.receipt.status {
            error!("Receipt status is false for tx_hash: {tx_hash:#x}");
            return Err(DeployerError::TransactionReceiptError);
        }
    }

    if contract_addresses.router.is_some() {
        let _ = register_chain(
            &eth_client,
            contract_addresses.clone(),
            genesis.config.chain_id,
            &signer,
        )
        .await
        .inspect_err(|err| {
            warn!(%err, "Could not register chain in shared bridge router");
        });
    }

    if let Some(genesis_l1) = genesis_l1 {
        let _ = make_deposits(
            contract_addresses.bridge_address,
            &eth_client,
            &opts,
            &genesis_l1,
        )
        .await
        .inspect_err(|err| {
            warn!("Failed to make deposits: {err}");
        });
    }

    write_contract_addresses_to_env(contract_addresses.clone(), opts.env_file_path)?;
    info!("Deployer binary finished successfully");
    Ok(contract_addresses)
}

lazy_static::lazy_static! {
    static ref SALT: std::sync::Mutex<H256>  = std::sync::Mutex::new(H256::zero());
}

async fn deploy_contracts(
    eth_client: &EthClient,
    opts: &DeployerOptions,
    deployer: &Signer,
) -> Result<(ContractAddresses, Vec<H256>), DeployerError> {
    trace!("Deploying contracts");

    let gas_price = eth_client.get_gas_price_with_extra(20).await?;

    let mut nonce = eth_client
        .get_nonce(deployer.address(), BlockIdentifier::Tag(BlockTag::Latest))
        .await?;

    let salt = if opts.randomize_contract_deployment {
        H256::random().as_bytes().to_vec()
    } else {
        SALT.lock()
            .map_err(|_| DeployerError::InternalError("failed unwrapping salt lock".to_string()))?
            .as_bytes()
            .to_vec()
    };

    let router_deployment = if opts.deploy_router {
        info!("Deploying Router");

        let bytecode = ROUTER_BYTECODE.to_vec();
        if bytecode.is_empty() {
            return Err(DeployerError::BytecodeNotFound);
        }

        let router_deployment = deploy_with_proxy_from_bytecode_no_wait(
            deployer,
            eth_client,
            &bytecode,
            &salt,
            Overrides {
                nonce: Some(nonce),
                gas_limit: Some(TRANSACTION_GAS_LIMIT),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                ..Default::default()
            },
        )
        .await?;
        info!(
            "Router deployed:\n  Proxy -> address={:#x}, tx_hash={:#x}\n  Impl  -> address={:#x}, tx_hash={:#x}",
            router_deployment.proxy_address,
            router_deployment.proxy_tx_hash,
            router_deployment.implementation_address,
            router_deployment.implementation_tx_hash,
        );
        nonce += 2;

        router_deployment
    } else {
        Default::default()
    };

    let (timelock_deployment, timelock_address) = if !opts.deploy_based_contracts {
        info!("Deploying Timelock");

        let timelock_deployment = deploy_with_proxy_from_bytecode_no_wait(
            deployer,
            eth_client,
            TIMELOCK_BYTECODE,
            &salt,
            Overrides {
                nonce: Some(nonce),
                gas_limit: Some(TRANSACTION_GAS_LIMIT),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                ..Default::default()
            },
        )
        .await?;

        nonce += 2;

        info!(
            "Timelock deployed:\n  Proxy -> address={:#x}, tx_hash={:#x}\n  Impl  -> address={:#x}, tx_hash={:#x}",
            timelock_deployment.proxy_address,
            timelock_deployment.proxy_tx_hash,
            timelock_deployment.implementation_address,
            timelock_deployment.implementation_tx_hash,
        );
        (
            Some(timelock_deployment.clone()),
            Some(timelock_deployment.proxy_address),
        )
    } else {
        (None, None)
    };

    info!("Deploying OnChainProposer");

    trace!("Attempting to deploy OnChainProposer contract");
    let bytecode = if opts.deploy_based_contracts {
        ON_CHAIN_PROPOSER_BASED_BYTECODE.to_vec()
    } else {
        ON_CHAIN_PROPOSER_BYTECODE.to_vec()
    };

    if bytecode.is_empty() {
        return Err(DeployerError::BytecodeNotFound);
    }

    let on_chain_proposer_deployment = deploy_with_proxy_from_bytecode_no_wait(
        deployer,
        eth_client,
        &bytecode,
        &salt,
        Overrides {
            nonce: Some(nonce),
            gas_limit: Some(TRANSACTION_GAS_LIMIT),
            max_fee_per_gas: Some(gas_price),
            max_priority_fee_per_gas: Some(gas_price),
            ..Default::default()
        },
    )
    .await?;

    // We can increase the nonce after each deployment since the deployer is the same
    nonce += 2;

    info!(
        "OnChainProposer deployed:\n  Proxy -> address={:#x}, tx_hash={:#x}\n  Impl  -> address={:#x}, tx_hash={:#x}",
        on_chain_proposer_deployment.proxy_address,
        on_chain_proposer_deployment.proxy_tx_hash,
        on_chain_proposer_deployment.implementation_address,
        on_chain_proposer_deployment.implementation_tx_hash,
    );

    info!("Deploying CommonBridge");

    let bridge_deployment = deploy_with_proxy_from_bytecode_no_wait(
        deployer,
        eth_client,
        COMMON_BRIDGE_BYTECODE,
        &salt,
        Overrides {
            nonce: Some(nonce),
            gas_limit: Some(TRANSACTION_GAS_LIMIT),
            max_fee_per_gas: Some(gas_price),
            max_priority_fee_per_gas: Some(gas_price),
            ..Default::default()
        },
    )
    .await?;

    info!(
        "CommonBridge deployed:\n  Proxy -> address={:#x}, tx_hash={:#x}\n  Impl  -> address={:#x}, tx_hash={:#x}",
        bridge_deployment.proxy_address,
        bridge_deployment.proxy_tx_hash,
        bridge_deployment.implementation_address,
        bridge_deployment.implementation_tx_hash,
    );

    nonce += 2;

    let sequencer_registry_deployment = if opts.deploy_based_contracts {
        info!("Deploying SequencerRegistry");

        let sequencer_registry_deployment = deploy_with_proxy_from_bytecode_no_wait(
            deployer,
            eth_client,
            SEQUENCER_REGISTRY_BYTECODE,
            &salt,
            Overrides {
                nonce: Some(nonce),
                gas_limit: Some(TRANSACTION_GAS_LIMIT),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                ..Default::default()
            },
        )
        .await?;

        nonce += 2;

        info!(
            "SequencerRegistry deployed:\n  Proxy -> address={:#x}, tx_hash={:#x}\n  Impl  -> address={:#x}, tx_hash={:#x}",
            sequencer_registry_deployment.proxy_address,
            sequencer_registry_deployment.proxy_tx_hash,
            sequencer_registry_deployment.implementation_address,
            sequencer_registry_deployment.implementation_tx_hash,
        );
        sequencer_registry_deployment
    } else {
        Default::default()
    };

    // if it's a required proof type, but no address has been specified, deploy it.
    let (sp1_verifier_deployment_tx_hash, sp1_verifier_address) = match opts.sp1_verifier_address {
        _ if opts.aligned => (H256::default(), Address::zero()),
        Some(addr) if opts.sp1 => (H256::default(), addr),
        None if opts.sp1 => {
            info!("Deploying SP1Verifier");
            let (verifier_deployment_tx_hash, sp1_verifier_address) =
                create2_deploy_from_bytecode_no_wait(
                    &[],
                    SP1_VERIFIER_BYTECODE,
                    deployer,
                    &salt,
                    eth_client,
                    Overrides {
                        nonce: Some(nonce),
                        gas_limit: Some(TRANSACTION_GAS_LIMIT),
                        max_fee_per_gas: Some(gas_price),
                        max_priority_fee_per_gas: Some(gas_price),
                        ..Default::default()
                    },
                )
                .await?;
            info!(address = %format!("{sp1_verifier_address:#x}"), tx_hash = %format!("{verifier_deployment_tx_hash:#x}"), "SP1Verifier deployed");
            (verifier_deployment_tx_hash, sp1_verifier_address)
        }
        _ => (H256::default(), Address::zero()),
    };

    // we can't deploy the risc0 contract because of uncompatible licenses
    let risc0_verifier_address = match opts.risc0_verifier_address {
        _ if opts.aligned => Address::zero(),
        Some(addr) if opts.risc0 => addr,
        None if opts.risc0 => {
            return Err(DeployerError::InternalError(
                "Risc0Verifier address is not set and risc0 is a required prover".to_string(),
            ));
        }
        _ => Address::zero(),
    };

    let tdx_controller_address =
        timelock_address.unwrap_or(on_chain_proposer_deployment.proxy_address);

    // if it's a required proof type, but no address has been specified, deploy it.
    // TDX deployment shells out to `rex` which independently manages nonces for the
    // same deployer account. We must wait for all pending transactions first so
    // the L1 nonce is up to date when `rex` fetches it, avoiding nonce collisions.
    if opts.tdx && opts.tdx_verifier_address.is_none() {
        info!("Waiting for pending deploy transactions before TDX deployment");
        wait_for_pending_transactions(eth_client, deployer.address()).await?;
    }

    let tdx_verifier_address = match opts.tdx_verifier_address {
        Some(addr) if opts.tdx => addr,
        None if opts.tdx => {
            info!("Deploying TDXVerifier (if tdx_deploy_verifier is true)");
            let tdx_verifier_address = deploy_tdx_contracts(opts, tdx_controller_address)?;

            info!(address = %format!("{tdx_verifier_address:#x}"), "TDXVerifier deployed");
            tdx_verifier_address
        }
        _ => Address::zero(),
    };

    // return error if no address was specified but verification with aligned is required.
    let aligned_aggregator_address = match opts.aligned_aggregator_address {
        Some(addr) if opts.aligned => addr,
        None if opts.aligned => return Err(DeployerError::InternalError(
            "Verification with Aligned Layer is required but no aggregator address was provided"
                .to_string(),
        )),
        _ => Address::zero(),
    };

    trace!(
        on_chain_proposer_proxy_address = ?on_chain_proposer_deployment.proxy_address,
        bridge_proxy_address = ?bridge_deployment.proxy_address,
        on_chain_proposer_implementation_address = ?on_chain_proposer_deployment.implementation_address,
        bridge_implementation_address = ?bridge_deployment.implementation_address,
        sp1_verifier_address = ?sp1_verifier_address,
        risc0_verifier_address = ?risc0_verifier_address,
        tdx_verifier_address = ?tdx_verifier_address,
        "Contracts deployed"
    );
    let mut receipts = vec![
        on_chain_proposer_deployment.implementation_tx_hash,
        on_chain_proposer_deployment.proxy_tx_hash,
        bridge_deployment.implementation_tx_hash,
        bridge_deployment.proxy_tx_hash,
        sequencer_registry_deployment.implementation_tx_hash,
        sequencer_registry_deployment.proxy_tx_hash,
        sp1_verifier_deployment_tx_hash,
        router_deployment.implementation_tx_hash,
        router_deployment.proxy_tx_hash,
    ];

    if let Some(timelock_deployment) = timelock_deployment {
        receipts.push(timelock_deployment.implementation_tx_hash);
        receipts.push(timelock_deployment.proxy_tx_hash);
    }

    Ok((
        ContractAddresses {
            on_chain_proposer_address: on_chain_proposer_deployment.proxy_address,
            bridge_address: bridge_deployment.proxy_address,
            sp1_verifier_address,
            risc0_verifier_address,
            tdx_verifier_address,
            sequencer_registry_address: sequencer_registry_deployment.proxy_address,
            aligned_aggregator_address,
            router: opts.router.or(Some(router_deployment.proxy_address)),
            timelock_address,
        },
        receipts,
    ))
}

fn deploy_tdx_contracts(
    opts: &DeployerOptions,
    on_chain_proposer: Address,
) -> Result<Address, DeployerError> {
    let status = Command::new("make")
        .arg("deploy-all")
        .env("PRIVATE_KEY", hex::encode(opts.private_key.as_ref()))
        .env("RPC_URL", opts.rpc_url.as_str())
        .env("ON_CHAIN_PROPOSER", format!("{on_chain_proposer:#x}"))
        .current_dir("tee/contracts")
        .stdout(Stdio::null())
        .spawn()
        .map_err(|err| {
            DeployerError::DeploymentSubtaskFailed(format!("Failed to spawn make: {err}"))
        })?
        .wait()
        .map_err(|err| {
            DeployerError::DeploymentSubtaskFailed(format!("Failed to wait for make: {err}"))
        })?;

    if !status.success() {
        return Err(DeployerError::DeploymentSubtaskFailed(format!(
            "make deploy-all exited with status {status}"
        )));
    }

    let address = read_tdx_deployment_address("TDXVerifier")?;
    Ok(address)
}

fn read_tdx_deployment_address(name: &str) -> Result<Address, DeployerError> {
    let path = format!("tee/contracts/deploydeps/automata-dcap-attestation/evm/deployment/{name}");
    let contents = read_to_string(&path).map_err(|err| {
        DeployerError::DeploymentSubtaskFailed(format!(
            "Failed to read TDX deployment address from {path}: {err}"
        ))
    })?;
    Address::from_str(&contents).map_err(|err| {
        DeployerError::DeploymentSubtaskFailed(format!(
            "Failed to parse TDX deployment address from {path}: {err}"
        ))
    })
}

/// Polls the L1 node until all pending transactions from `address` have been
/// included in a block. This is used before invoking external TDX contract
/// deployment tooling (e.g. `deploy_tdx_contracts`) to ensure that the
/// deployer account has no outstanding pending transactions before proceeding.
async fn wait_for_pending_transactions(
    eth_client: &EthClient,
    address: Address,
) -> Result<(), DeployerError> {
    const MAX_RETRIES: u64 = 100;
    for i in 1..=MAX_RETRIES {
        let latest_nonce = eth_client
            .get_nonce(address, BlockIdentifier::Tag(BlockTag::Latest))
            .await?;
        let pending_nonce = eth_client
            .get_nonce(address, BlockIdentifier::Tag(BlockTag::Pending))
            .await?;
        if latest_nonce == pending_nonce {
            return Ok(());
        }
        info!(
            "[{i}/{MAX_RETRIES}] Waiting for pending transactions to be included \
             (latest_nonce={latest_nonce}, pending_nonce={pending_nonce})"
        );
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    Err(DeployerError::InternalError(format!(
        "Timed out waiting for pending transactions to be included for address {address:#x}"
    )))
}

fn get_vk(prover_type: ProverType, opts: &DeployerOptions) -> Result<Bytes, DeployerError> {
    let (required_type, vk_path) = match prover_type {
        ProverType::SP1 => (opts.sp1, &opts.sp1_vk_path),
        ProverType::RISC0 => (opts.risc0, &opts.risc0_vk_path),
        _ => unimplemented!("{prover_type}"),
    };

    info!("Reading vk in path {vk_path:?}");
    if !required_type {
        Ok(Bytes::new())
    } else if let Some(vk_path) = vk_path {
        read_vk(vk_path)
    } else {
        info!(?prover_type, "Using vk from local repo");
        let vk_path = {
            let path = match &prover_type {
                ProverType::RISC0 => format!(
                    "{}/../../crates/guest-program/bin/risc0/out/riscv32im-risc0-vk",
                    env!("CARGO_MANIFEST_DIR")
                ),
                // Aligned requires the vk's 32 bytes hash, while the L1 verifier requires
                // the hash as a bn254 F_r element.
                ProverType::SP1 if opts.aligned => format!(
                    "{}/../../crates/guest-program/bin/sp1/out/riscv32im-succinct-zkvm-vk-u32",
                    env!("CARGO_MANIFEST_DIR")
                ),
                ProverType::SP1 if !opts.aligned => format!(
                    "{}/../../crates/guest-program/bin/sp1/out/riscv32im-succinct-zkvm-vk-bn254",
                    env!("CARGO_MANIFEST_DIR")
                ),
                // other types don't have a verification key
                _other => {
                    return Err(DeployerError::InternalError(format!(
                        "missing {prover_type} vk"
                    )));
                }
            };
            std::fs::canonicalize(path)?
        };
        read_vk(
            vk_path
                .to_str()
                .ok_or(DeployerError::FailedToGetStringFromPath)?,
        )
    }
}

fn read_vk(path: &str) -> Result<Bytes, DeployerError> {
    let string = std::fs::read_to_string(path)?;
    let trimmed = string.trim_start_matches("0x").trim();
    let decoded = hex::decode(trimmed)
        .map_err(|_| DeployerError::InternalError("failed to decode vk".to_string()))?;
    Ok(Bytes::from(decoded))
}

async fn initialize_contracts(
    contract_addresses: ContractAddresses,
    eth_client: &EthClient,
    opts: &DeployerOptions,
    genesis: &Genesis,
    initializer: &Signer,
) -> Result<Vec<H256>, DeployerError> {
    trace!("Initializing contracts");

    let on_chain_proposer_owner =
        opts.on_chain_proposer_owner
            .ok_or(DeployerError::ConfigValueNotSet(
                "on-chain-proposer-owner".to_owned(),
            ))?;
    let bridge_owner = opts
        .bridge_owner
        .ok_or(DeployerError::ConfigValueNotSet("bridge-owner".to_owned()))?;

    let mut tx_hashes = vec![];
    let gas_price = eth_client.get_gas_price_with_extra(20).await?;

    trace!(committer_l1_address = %opts.committer_l1_address, "Using committer L1 address for OnChainProposer initialization");

    info!("Reading verification keys for OnChainProposer initialization");

    let sp1_vk = get_vk(ProverType::SP1, opts)?;
    info!("SP1 VK read");
    let risc0_vk = get_vk(ProverType::RISC0, opts)?;

    info!("Risc0 vk read");
    let commit_hash = keccak(get_git_commit_hash());

    let deployer_address = get_address_from_secret_key(&opts.private_key.secret_bytes())
        .map_err(DeployerError::InternalError)?;

    if let Some(timelock_address) = contract_addresses.timelock_address {
        info!("Initializing Timelock");
        let initialize_tx_hash = {
            let deployer = Signer::Local(LocalSigner::new(opts.private_key));
            let deployer_nonce = eth_client
                .get_nonce(deployer_address, BlockIdentifier::Tag(BlockTag::Pending))
                .await?;
            let calldata_values = vec![
                Value::Uint(U256::from(30)), // TODO: Make minDelay parametrizable. For now this is for testing purposes.
                Value::Array(vec![
                    // sequencers
                    Value::Address(opts.committer_l1_address),
                    Value::Address(opts.proof_sender_l1_address),
                ]),
                Value::Address(on_chain_proposer_owner), // owner
                Value::Address(on_chain_proposer_owner), // securityCouncil
                Value::Address(contract_addresses.on_chain_proposer_address), // onChainProposer
            ];
            let timelock_initialization_calldata =
                encode_calldata(INITIALIZE_TIMELOCK_SIGNATURE, &calldata_values)?;

            initialize_contract_no_wait(
                timelock_address,
                timelock_initialization_calldata,
                &deployer,
                eth_client,
                Overrides {
                    nonce: Some(deployer_nonce),
                    gas_limit: Some(TRANSACTION_GAS_LIMIT),
                    max_fee_per_gas: Some(gas_price),
                    max_priority_fee_per_gas: Some(gas_price),
                    ..Default::default()
                },
            )
            .await?
        };
        info!(tx_hash = %format!("{initialize_tx_hash:#x}"), "Timelock initialized");
        tx_hashes.push(initialize_tx_hash);
    } else {
        info!("Skipping Timelock initialization (based enabled)");
    }

    info!("Initializing OnChainProposer");

    if opts.deploy_based_contracts {
        // Initialize OnChainProposer with Based config and SequencerRegistry
        let calldata_values = vec![
            Value::Bool(opts.validium),
            Value::Address(on_chain_proposer_owner),
            Value::Bool(opts.risc0),
            Value::Bool(opts.sp1),
            Value::Bool(opts.tdx),
            Value::Bool(opts.aligned),
            Value::Address(contract_addresses.risc0_verifier_address),
            Value::Address(contract_addresses.sp1_verifier_address),
            Value::Address(contract_addresses.tdx_verifier_address),
            Value::Address(contract_addresses.aligned_aggregator_address),
            Value::FixedBytes(sp1_vk),
            Value::FixedBytes(risc0_vk),
            Value::FixedBytes(commit_hash.0.to_vec().into()),
            Value::FixedBytes(genesis.compute_state_root().0.to_vec().into()),
            Value::Address(contract_addresses.sequencer_registry_address),
            Value::Uint(genesis.config.chain_id.into()),
            Value::Address(contract_addresses.bridge_address),
        ];

        trace!(calldata_values = ?calldata_values, "OnChainProposer initialization calldata values");
        let on_chain_proposer_initialization_calldata = encode_calldata(
            INITIALIZE_ON_CHAIN_PROPOSER_SIGNATURE_BASED,
            &calldata_values,
        )?;

        let deployer = Signer::Local(LocalSigner::new(opts.private_key));
        let deployer_nonce = eth_client
            .get_nonce(deployer.address(), BlockIdentifier::Tag(BlockTag::Pending))
            .await?;

        let initialize_tx_hash = initialize_contract_no_wait(
            contract_addresses.on_chain_proposer_address,
            on_chain_proposer_initialization_calldata,
            &deployer,
            eth_client,
            Overrides {
                nonce: Some(deployer_nonce),
                gas_limit: Some(TRANSACTION_GAS_LIMIT),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                ..Default::default()
            },
        )
        .await?;

        info!(tx_hash = %format!("{initialize_tx_hash:#x}"), "OnChainProposer initialized");

        tx_hashes.push(initialize_tx_hash);

        info!("Initializing SequencerRegistry");
        let initialize_tx_hash = {
            let deployer_nonce = eth_client
                .get_nonce(deployer.address(), BlockIdentifier::Tag(BlockTag::Pending))
                .await?;
            let calldata_values = vec![
                Value::Address(opts.sequencer_registry_owner.ok_or(
                    DeployerError::ConfigValueNotSet("--sequencer-registry-owner".to_string()),
                )?),
                Value::Address(contract_addresses.on_chain_proposer_address),
            ];
            let sequencer_registry_initialization_calldata =
                encode_calldata("initialize(address,address)", &calldata_values)?;

            initialize_contract_no_wait(
                contract_addresses.sequencer_registry_address,
                sequencer_registry_initialization_calldata,
                &deployer,
                eth_client,
                Overrides {
                    nonce: Some(deployer_nonce),
                    gas_limit: Some(TRANSACTION_GAS_LIMIT),
                    max_fee_per_gas: Some(gas_price),
                    max_priority_fee_per_gas: Some(gas_price),
                    ..Default::default()
                },
            )
            .await?
        };
        info!(tx_hash = %format!("{initialize_tx_hash:#x}"), "SequencerRegistry initialized");
        tx_hashes.push(initialize_tx_hash);
    } else {
        if let Some(router) = contract_addresses.router
            && opts.deploy_router
        {
            let initializer_nonce = eth_client
                .get_nonce(
                    initializer.address(),
                    BlockIdentifier::Tag(BlockTag::Pending),
                )
                .await?;
            let calldata_values = vec![Value::Address(deployer_address)];
            let router_initialization_calldata =
                encode_calldata(ROUTER_INITIALIZER_SIGNATURE, &calldata_values)?;
            let initialize_tx_hash = initialize_contract_no_wait(
                router,
                router_initialization_calldata,
                initializer,
                eth_client,
                Overrides {
                    nonce: Some(initializer_nonce),
                    gas_limit: Some(TRANSACTION_GAS_LIMIT),
                    max_fee_per_gas: Some(gas_price),
                    max_priority_fee_per_gas: Some(gas_price),
                    ..Default::default()
                },
            )
            .await?;
            info!(tx_hash = %format!("{initialize_tx_hash:#x}"), "Router initialized");
        }
        // Initialize only OnChainProposer without Based config
        let calldata_values = vec![
            Value::Bool(opts.validium),
            Value::Address(contract_addresses.timelock_address.ok_or(
                DeployerError::InternalError("Timelock address missing".to_string()),
            )?),
            Value::Bool(opts.risc0),
            Value::Bool(opts.sp1),
            Value::Bool(opts.tdx),
            Value::Bool(opts.aligned),
            Value::Address(contract_addresses.risc0_verifier_address),
            Value::Address(contract_addresses.sp1_verifier_address),
            Value::Address(contract_addresses.tdx_verifier_address),
            Value::Address(contract_addresses.aligned_aggregator_address),
            Value::FixedBytes(sp1_vk),
            Value::FixedBytes(risc0_vk),
            Value::FixedBytes(commit_hash.0.to_vec().into()),
            Value::FixedBytes(genesis.compute_state_root().0.to_vec().into()),
            Value::Uint(genesis.config.chain_id.into()),
            Value::Address(contract_addresses.bridge_address),
        ];
        trace!(calldata_values = ?calldata_values, "OnChainProposer initialization calldata values");
        let on_chain_proposer_initialization_calldata =
            encode_calldata(INITIALIZE_ON_CHAIN_PROPOSER_SIGNATURE, &calldata_values)?;
        let initializer_nonce = eth_client
            .get_nonce(
                initializer.address(),
                BlockIdentifier::Tag(BlockTag::Pending),
            )
            .await?;

        let initialize_tx_hash = initialize_contract_no_wait(
            contract_addresses.on_chain_proposer_address,
            on_chain_proposer_initialization_calldata,
            initializer,
            eth_client,
            Overrides {
                nonce: Some(initializer_nonce),
                gas_limit: Some(TRANSACTION_GAS_LIMIT),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                ..Default::default()
            },
        )
        .await?;
        info!(tx_hash = %format!("{initialize_tx_hash:#x}"), "OnChainProposer initialized");
        tx_hashes.push(initialize_tx_hash);
    }

    info!("Initializing CommonBridge");
    let initialize_tx_hash = {
        let initializer_nonce = eth_client
            .get_nonce(
                initializer.address(),
                BlockIdentifier::Tag(BlockTag::Pending),
            )
            .await?;
        let calldata_values = vec![
            Value::Address(initializer.address()),
            Value::Address(contract_addresses.on_chain_proposer_address),
            Value::Uint(opts.inclusion_max_wait.into()),
            Value::Address(contract_addresses.router.unwrap_or_default()),
            Value::Uint(genesis.config.chain_id.into()),
            Value::Uint(opts.l2_gas_limit.into()),
        ];
        let bridge_initialization_calldata =
            encode_calldata(BRIDGE_INITIALIZER_SIGNATURE, &calldata_values)?;

        initialize_contract_no_wait(
            contract_addresses.bridge_address,
            bridge_initialization_calldata,
            initializer,
            eth_client,
            Overrides {
                nonce: Some(initializer_nonce),
                gas_limit: Some(TRANSACTION_GAS_LIMIT),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                ..Default::default()
            },
        )
        .await?
    };
    info!(tx_hash = %format!("{initialize_tx_hash:#x}"), "CommonBridge initialized");
    tx_hashes.push(initialize_tx_hash);

    if let Some(fee_token) = opts.initial_fee_token {
        let initializer_nonce = eth_client
            .get_nonce(
                initializer.address(),
                BlockIdentifier::Tag(BlockTag::Pending),
            )
            .await?;
        let register_tx_hash = register_fee_token_no_wait(
            eth_client,
            contract_addresses.bridge_address,
            fee_token,
            initializer,
            Overrides {
                nonce: Some(initializer_nonce),
                gas_limit: Some(TRANSACTION_GAS_LIMIT),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                ..Default::default()
            },
        )
        .await?;
        info!(?fee_token, "CommonBridge initial fee token registered");
        info!(tx_hash = %format!("{register_tx_hash:#x}"), "Initial fee token registration transaction sent");
        tx_hashes.push(register_tx_hash);
    }

    if bridge_owner != initializer.address() {
        let initializer_nonce = eth_client
            .get_nonce(
                initializer.address(),
                BlockIdentifier::Tag(BlockTag::Pending),
            )
            .await?;
        let transfer_calldata = encode_calldata(
            TRANSFER_OWNERSHIP_SIGNATURE,
            &[Value::Address(bridge_owner)],
        )?;
        let transfer_tx_hash = initialize_contract_no_wait(
            contract_addresses.bridge_address,
            transfer_calldata,
            initializer,
            eth_client,
            Overrides {
                nonce: Some(initializer_nonce),
                gas_limit: Some(TRANSACTION_GAS_LIMIT),
                max_fee_per_gas: Some(gas_price),
                max_priority_fee_per_gas: Some(gas_price),
                ..Default::default()
            },
        )
        .await?;

        tx_hashes.push(transfer_tx_hash);

        if let Some(owner_pk) = opts.bridge_owner_pk {
            let signer = Signer::Local(LocalSigner::new(owner_pk));
            let owner_nonce = eth_client
                .get_nonce(signer.address(), BlockIdentifier::Tag(BlockTag::Pending))
                .await?;
            let accept_calldata = encode_calldata(ACCEPT_OWNERSHIP_SIGNATURE, &[])?;
            let accept_tx = build_generic_tx(
                eth_client,
                TxType::EIP1559,
                contract_addresses.bridge_address,
                bridge_owner,
                accept_calldata.into(),
                Overrides {
                    gas_limit: Some(TRANSACTION_GAS_LIMIT),
                    nonce: Some(owner_nonce),
                    max_fee_per_gas: Some(gas_price),
                    max_priority_fee_per_gas: Some(gas_price),
                    ..Default::default()
                },
            )
            .await?;

            let accept_tx_hash = send_generic_transaction(eth_client, accept_tx, &signer).await?;

            tx_hashes.push(accept_tx_hash);
            info!(
                transfer_tx_hash = %format!("{transfer_tx_hash:#x}"),
                accept_tx_hash = %format!("{accept_tx_hash:#x}"),
                "CommonBridge ownership transferred and accepted"
            );
        } else {
            info!(
                transfer_tx_hash = %format!("{transfer_tx_hash:#x}"),
                "CommonBridge ownership transfer pending acceptance"
            );
        }
    }

    trace!("Contracts initialized");
    Ok(tx_hashes)
}

async fn register_chain(
    eth_client: &EthClient,
    contract_addresses: ContractAddresses,
    chain_id: u64,
    deployer: &Signer,
) -> Result<(), DeployerError> {
    let params = vec![
        Value::Uint(U256::from(chain_id)),
        Value::Address(contract_addresses.bridge_address),
    ];

    ethrex_l2_sdk::call_contract(
        eth_client,
        deployer,
        contract_addresses
            .router
            .ok_or(DeployerError::InternalError(
                "Router address is None. This is a bug.".to_string(),
            ))?,
        ROUTER_REGISTER_SIGNATURE,
        params,
    )
    .await?;

    info!(chain_id, "Chain registered");

    Ok(())
}

async fn make_deposits(
    bridge: Address,
    eth_client: &EthClient,
    opts: &DeployerOptions,
    genesis: &Genesis,
) -> Result<(), DeployerError> {
    trace!("Making deposits");

    let pks = if let Some(path) = &opts.private_keys_file_path {
        &read_to_string(path).map_err(|_| DeployerError::FailedToGetStringFromPath)?
    } else {
        LOCAL_DEVNET_PRIVATE_KEYS
    };

    let private_keys: Vec<String> = pks
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_string())
        .collect();

    let mut last_hash = None;

    for pk in private_keys.iter() {
        let secret_key = parse_private_key(pk).map_err(|_| {
            DeployerError::DecodingError("Error while parsing private key".to_string())
        })?;
        let signer = Signer::Local(LocalSigner::new(secret_key));

        let Some(_) = genesis.alloc.get(&signer.address()) else {
            debug!(
                address =? signer.address(),
                "Skipping deposit for address as it is not in the genesis file"
            );
            continue;
        };

        let get_balance = eth_client
            .get_balance(signer.address(), BlockIdentifier::Tag(BlockTag::Latest))
            .await?;
        let value_to_deposit = get_balance
            .checked_div(U256::from_str("2").unwrap_or(U256::zero()))
            .unwrap_or(U256::zero());

        let overrides = Overrides {
            value: Some(value_to_deposit),
            from: Some(signer.address()),
            ..Overrides::default()
        };

        let build = build_generic_tx(
            eth_client,
            TxType::EIP1559,
            bridge,
            signer.address(),
            Bytes::new(),
            overrides,
        )
        .await?;

        match send_generic_transaction(eth_client, build, &signer).await {
            Ok(hash) => {
                last_hash = Some(hash);
                info!(
                    address =? signer.address(),
                    ?value_to_deposit,
                    ?hash,
                    "Deposit transaction sent to L1"
                );
            }
            Err(e) => {
                error!(address =? signer.address(), ?value_to_deposit, "Failed to deposit");
                return Err(DeployerError::EthClientError(e));
            }
        }
    }
    trace!("Deposits finished");
    if let Some(hash) = last_hash {
        wait_for_transaction_receipt(hash, eth_client, 100).await?;
    }
    Ok(())
}

fn write_contract_addresses_to_env(
    contract_addresses: ContractAddresses,
    env_file_path: Option<PathBuf>,
) -> Result<(), DeployerError> {
    trace!("Writing contract addresses to .env file");
    let env_file_path =
        env_file_path.unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.env")); // ethrex/cmd/.env

    if !env_file_path.exists() {
        File::create(&env_file_path).map_err(|err| {
            DeployerError::InternalError(format!(
                "Failed to create .env file at {}: {err}",
                env_file_path.display()
            ))
        })?;
    }

    let env_file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&env_file_path)?; // ethrex/crates/l2/.env
    let mut writer = BufWriter::new(env_file);
    writeln!(
        writer,
        "ETHREX_COMMITTER_ON_CHAIN_PROPOSER_ADDRESS={:#x}",
        contract_addresses.on_chain_proposer_address
    )?;
    if let Some(timelock_address) = contract_addresses.timelock_address {
        writeln!(writer, "ETHREX_TIMELOCK_ADDRESS={:#x}", timelock_address)?;
    }
    writeln!(
        writer,
        "ETHREX_WATCHER_BRIDGE_ADDRESS={:#x}",
        contract_addresses.bridge_address
    )?;
    writeln!(
        writer,
        "ETHREX_DEPLOYER_SP1_VERIFIER_ADDRESS={:#x}",
        contract_addresses.sp1_verifier_address
    )?;

    writeln!(
        writer,
        "ETHREX_DEPLOYER_RISC0_VERIFIER_ADDRESS={:#x}",
        contract_addresses.risc0_verifier_address
    )?;
    writeln!(
        writer,
        "ETHREX_DEPLOYER_ALIGNED_AGGREGATOR_ADDRESS={:#x}",
        contract_addresses.aligned_aggregator_address
    )?;
    writeln!(
        writer,
        "ETHREX_DEPLOYER_TDX_VERIFIER_ADDRESS={:#x}",
        contract_addresses.tdx_verifier_address
    )?;
    // TDX aux contracts, qpl-tool depends on exact env var naming.
    // Default to Address::zero() when TDX is not deployed (files won't exist).
    writeln!(
        writer,
        "ENCLAVE_ID_DAO={:#x}",
        read_tdx_deployment_address("AutomataEnclaveIdentityDao").unwrap_or_default()
    )?;
    writeln!(
        writer,
        "FMSPC_TCB_DAO={:#x}",
        read_tdx_deployment_address("AutomataFmspcTcbDao").unwrap_or_default()
    )?;
    writeln!(
        writer,
        "PCK_DAO={:#x}",
        read_tdx_deployment_address("AutomataPckDao").unwrap_or_default()
    )?;
    writeln!(
        writer,
        "PCS_DAO={:#x}",
        read_tdx_deployment_address("AutomataPcsDao").unwrap_or_default()
    )?;
    writeln!(
        writer,
        "ETHREX_DEPLOYER_SEQUENCER_REGISTRY_ADDRESS={:#x}",
        contract_addresses.sequencer_registry_address
    )?;
    writeln!(
        writer,
        "ETHREX_SHARED_BRIDGE_ROUTER_ADDRESS={:#x}",
        contract_addresses.router.unwrap_or_default()
    )?;
    trace!(?env_file_path, "Contract addresses written to .env");
    Ok(())
}

// =============================================================================
// Native Rollups Deployment
// =============================================================================

pub async fn deploy_native_rollup_contracts(
    opts: DeployerOptions,
) -> Result<Address, DeployerError> {
    use ethrex_common::genesis_utils::write_genesis_as_json;
    use ethrex_l2_common::utils::get_address_from_secret_key;

    info!("Starting native rollup deployment");

    let signer: Signer = LocalSigner::new(opts.private_key).into();
    let eth_client = EthClient::new_with_config(
        vec![opts.rpc_url.clone()],
        opts.max_number_of_retries,
        opts.backoff_factor,
        opts.min_retry_delay,
        opts.max_retry_delay,
        Some(opts.maximum_allowed_max_fee_per_gas),
        Some(opts.maximum_allowed_max_fee_per_blob_gas),
    )?;

    // 1. Derive relayer address from the relayer private key
    let native_rollups_relayer_pk = opts.native_rollups_relayer_pk.ok_or_else(|| {
        DeployerError::InternalError("--native-rollups.relayer-pk is required".into())
    })?;
    let relayer_address = get_address_from_secret_key(&native_rollups_relayer_pk.secret_bytes())
        .map_err(DeployerError::InternalError)?;
    info!("Relayer address: {relayer_address:#x}");

    // 2. Read the existing L2 genesis (preserves system contracts and other
    //    pre-configured entries), then merge deployer-generated accounts on top.
    let genesis_path = &opts.genesis_l2_path;
    let mut genesis = read_genesis(genesis_path)?;
    check_native_l2_gas_limit(&genesis, opts.l2_gas_limit)?;
    let deployer_alloc = build_native_l2_alloc(relayer_address)?;
    for (addr, account) in deployer_alloc {
        genesis.alloc.insert(addr, account);
    }

    // 3. Write merged genesis back
    info!("Writing native L2 genesis to {}", genesis_path.display());
    write_genesis_as_json(genesis.clone(), genesis_path)
        .map_err(|e| DeployerError::InternalError(format!("Failed to write genesis: {e}")))?;

    // 4. Derive L2 genesis state root and block hash straight from the Genesis
    //    struct (trie built from `alloc`, block hash computed over the genesis
    //    header). No database needed.
    let genesis_block = genesis.get_block();
    let initial_state_root = genesis_block.header.state_root;
    let initial_block_hash = genesis_block.hash();
    info!("L2 genesis state root: {initial_state_root:#x}");
    info!("L2 genesis block hash: {initial_block_hash:#x}");

    // 5. Deploy NativeRollup.sol with constructor(initialStateRoot, initialBlockHash, blockGasLimit, chainId, advancer, finalityDelay)

    let l2_chain_id = genesis.config.chain_id;
    let advancer = opts
        .native_rollups_advancer_address
        .unwrap_or_else(|| signer.address());
    info!("Advancer address (authorized for advance()): {advancer:#x}");
    // Exit window before a withdrawal can be claimed on L1. Baked immutably into
    // the contract at construction, so --native-rollups.finality-delay has NO
    // default and is required: a scripted/CI deploy that forgot to set it fails
    // loudly here rather than silently minting FINALITY_DELAY=0. Passing 0
    // explicitly is a conscious choice (instant finality, local demo only).
    let finality_delay: u64 = opts.native_rollups_finality_delay.ok_or_else(|| {
        DeployerError::InternalError(
            "--native-rollups.finality-delay is required (seconds); it is baked into the \
             immutable contract. Pass a reorg-safe value, or 0 for a local demo."
                .into(),
        )
    })?;
    if finality_delay == 0 {
        warn!(
            "NativeRollup FINALITY_DELAY set to 0 (instant finality). LOCAL DEMO ONLY — \
             a production deployment must use a reorg-safe delay."
        );
    }
    let constructor_args = encode_calldata(
        "constructor(bytes32,bytes32,uint256,uint256,address,uint256)",
        &[
            Value::FixedBytes(initial_state_root.as_bytes().to_vec().into()),
            Value::FixedBytes(initial_block_hash.as_bytes().to_vec().into()),
            Value::Uint(U256::from(opts.l2_gas_limit)),
            Value::Uint(U256::from(l2_chain_id)),
            Value::Address(advancer),
            Value::Uint(U256::from(finality_delay)),
        ],
    )?;
    // Strip the 4-byte selector from the encoded constructor args
    let constructor_args_bytes: Bytes = constructor_args
        .get(4..)
        .ok_or_else(|| DeployerError::InternalError("Constructor args too short".to_string()))?
        .to_vec()
        .into();

    // Build creation bytecode: contract bytecode + constructor args
    let mut deploy_bytecode = NATIVE_ROLLUP_BYTECODE.to_vec();
    deploy_bytecode.extend_from_slice(&constructor_args_bytes);

    let gas_price = eth_client.get_gas_price_with_extra(20).await?;

    info!("Deploying NativeRollup.sol...");
    // Salt must be exactly 32 bytes for the deterministic deployment proxy.
    let salt = H256::zero().as_bytes().to_vec();
    let (deploy_tx_hash, contract_address) = create2_deploy_from_bytecode_no_wait(
        &constructor_args_bytes,
        NATIVE_ROLLUP_BYTECODE,
        &signer,
        &salt,
        &eth_client,
        Overrides {
            gas_limit: Some(NATIVE_ROLLUP_DEPLOY_GAS_LIMIT),
            max_fee_per_gas: Some(gas_price),
            max_priority_fee_per_gas: Some(gas_price),
            ..Default::default()
        },
    )
    .await?;
    info!("NativeRollup.sol deployment tx: {deploy_tx_hash:#x}");

    wait_for_transaction_receipt(deploy_tx_hash, &eth_client, 100).await?;

    // Verify the contract was actually deployed (CREATE2 can fail silently)
    let code = eth_client
        .get_code(contract_address, BlockIdentifier::Tag(BlockTag::Latest))
        .await?;
    if code.is_empty() {
        return Err(DeployerError::InternalError(
            "NativeRollup.sol deployment failed: no code at expected address".to_string(),
        ));
    }
    info!("NativeRollup.sol deployed at: {contract_address:#x}");

    // The contract is intentionally NOT pre-funded with L1 ETH. Under the
    // escrow-solvency invariant (I7), `claimWithdrawal` only ever pays out up to
    // `totalDeposited` — incremented solely by value-bearing `sendL1Message`
    // deposits — so any ETH transferred in directly would be untracked and
    // permanently unclaimable (and `NativeRollup.receive()` now rejects it).
    // Deposits fund the escrow; that is what backs withdrawals.

    // 6. Write contract address to .env
    let env_file_path = opts
        .env_file_path
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.env"));
    if !env_file_path.exists() {
        File::create(&env_file_path).map_err(|err| {
            DeployerError::InternalError(format!(
                "Failed to create .env file at {}: {err}",
                env_file_path.display()
            ))
        })?;
    }
    let env_file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&env_file_path)?;
    let mut writer = BufWriter::new(env_file);
    writeln!(
        writer,
        "ETHREX_NATIVE_ROLLUP_CONTRACT_ADDRESS={contract_address:#x}"
    )?;
    info!("Contract address written to {}", env_file_path.display());

    info!("Native rollup deployment complete");
    Ok(contract_address)
}

/// Check that a native rollup L2 that starts from `genesis` can run with `l2_gas_limit`, which
/// the NativeRollup contract never changes: `advance()` settles only blocks with this gas limit,
/// in order, so if block 1 cannot be settled no block ever is.
fn check_native_l2_gas_limit(genesis: &Genesis, l2_gas_limit: u64) -> Result<(), DeployerError> {
    // advance() re-executes the whole L2 block inside one L1 tx via the EXECUTE
    // precompile, and has to pay for the block's gas limit and witness under the L1
    // per-tx gas cap (EIP-7825). Fail loud here rather than let the CLI's 30M default
    // (or any oversized value) get to the constructor, which checks the same.
    if !can_settle(l2_gas_limit, BLOCK_INPUT_RESERVE, 1) {
        return Err(DeployerError::InternalError(format!(
            "with --l2-gas-limit {l2_gas_limit}, advance() cannot settle a block: it re-executes \
             the block in a single L1 tx, whose regular gas is capped at \
             {TX_MAX_GAS_LIMIT_AMSTERDAM} (EIP-7825). Use a smaller value (e.g. 15000000)."
        )));
    }
    // The constructor checks this too, but after the genesis is written and the
    // deployment is paid for.
    if l2_gas_limit < MIN_L2_GAS_LIMIT {
        return Err(DeployerError::InternalError(format!(
            "with --l2-gas-limit {l2_gas_limit}, no block can deliver an L1 message, and the \
             NativeRollup constructor refuses it. Use at least {MIN_L2_GAS_LIMIT}."
        )));
    }
    check_l2_rules(genesis).map_err(DeployerError::InternalError)?;
    // By those rules, the gas limit of block 1, as of any other block, is less than a 1024th
    // of its parent's away from it. Only the block that activates London can have twice that.
    let reachable = child_gas_limits(genesis.gas_limit, 1);
    if !reachable
        .as_ref()
        .is_some_and(|limits| limits.contains(&l2_gas_limit))
    {
        return Err(DeployerError::InternalError(format!(
            "block 1 cannot have the gas limit of --l2-gas-limit {l2_gas_limit}, which advance() \
             requires of every block: the gas limit of the L2 genesis is {}, so block 1 can have \
             {}. Set the genesis gasLimit to {l2_gas_limit:#x}.",
            genesis.gas_limit,
            reachable.map_or("none".to_string(), |limits| format!(
                "{} to {}",
                limits.start(),
                limits.end()
            )),
        )));
    }
    Ok(())
}

/// Build the deployer-generated alloc entries for the native rollup L2.
///
/// Returns the accounts that the deployer needs to inject: L2Bridge predeploy,
/// relayer account, and prefunded test accounts. These are merged into the
/// existing genesis (which already contains system contracts, chain config, etc.).
fn build_native_l2_alloc(
    relayer_address: Address,
) -> Result<std::collections::BTreeMap<Address, GenesisAccount>, DeployerError> {
    use ethrex_l2_common::messages::NATIVE_ROLLUP_L2_BRIDGE;
    use std::collections::BTreeMap;

    let one_eth = U256::from(10).pow(U256::from(18));

    let mut alloc = BTreeMap::new();

    // L2Bridge predeploy at 0x...fffd
    // Storage slot 0 = relayer address (the authorized relayer)
    let mut l2_bridge_storage = BTreeMap::new();
    l2_bridge_storage.insert(
        U256::zero(),
        U256::from_big_endian(relayer_address.as_bytes()),
    );
    alloc.insert(
        NATIVE_ROLLUP_L2_BRIDGE,
        GenesisAccount {
            code: Bytes::from(L2_BRIDGE_RUNTIME_BYTECODE.to_vec()),
            storage: l2_bridge_storage,
            balance: U256::MAX / 2, // Effectively infinite — the bridge sends ETH to deposit recipients
            nonce: 1,
        },
    );

    // Relayer account — gas for L2 transactions
    alloc.insert(
        relayer_address,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(100) * one_eth, // 100 ETH
            nonce: 0,
        },
    );

    // Prefund test accounts from private_keys_l1.txt (first 10)
    let test_private_keys = [
        "0x941e103320615d394a55708be13e45994c7d93b932b064dbcb2b511fe3254e2e",
        "0xbcdf20249abf0ed6d944c0288fad489e33f66b3960d9e6229c1cd214ed3bbe31",
        "0x39725efee3fb28614de3bacaffe4cc4bd8c436257e2c8bb887c4b5c4be45e76d",
        "0x53321db7c1e331d93a11a41d16f004d7ff63972ec8ec7c25db329728ceeb1710",
        "0xab63b23eb7941c1251757e24b3d2350d2bc05c3c388d06f8fe6feafefb1e8c70",
    ];
    for pk_hex in &test_private_keys {
        if let Ok(sk) = parse_private_key(pk_hex)
            && let Ok(addr) =
                ethrex_l2_common::utils::get_address_from_secret_key(&sk.secret_bytes())
        {
            alloc.entry(addr).or_insert(GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(10) * one_eth, // 10 ETH
                nonce: 0,
            });
        }
    }

    Ok(alloc)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
    use ethrex_common::genesis_utils::write_genesis_as_json;
    use ethrex_common::types::block_execution_witness::amsterdam_chain_config;
    use ethrex_common::types::{ChainConfig, ELASTICITY_MULTIPLIER, validate_block_header};
    use ethrex_l2::utils::test_data_io::read_genesis_file;
    use ethrex_storage::{EngineType, Store};
    use std::time::Duration;

    const NATIVE_L2_GENESIS: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/genesis/native_l2.json"
    );

    /// Whether the EXECUTE precompile takes the header of the block 1 that the L2 makes from
    /// `genesis`, for a gas limit of `l2_gas_limit`.
    async fn execute_takes_block_1(genesis: &Genesis, l2_gas_limit: u64) -> bool {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis.clone()).await.unwrap();
        let parent = genesis.get_block().header;
        let arguments = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 1,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::zero()),
            slot_number: Some(1),
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: l2_gas_limit,
        };
        let Ok(block) = create_payload(&arguments, &store, Bytes::new()) else {
            return false;
        };
        let config = amsterdam_chain_config(genesis.config.chain_id);
        block.header.gas_limit == l2_gas_limit
            && validate_block_header(&block.header, &parent, &config, ELASTICITY_MULTIPLIER).is_ok()
    }

    /// Block 1 can have only a gas limit less than a 1024th of the genesis' away from it, by the
    /// rules of the EXECUTE precompile.
    #[tokio::test]
    async fn native_l2_gas_limit_has_to_be_reachable_from_the_genesis() {
        let mut genesis = read_genesis_file(NATIVE_L2_GENESIS).unwrap();
        assert_eq!(genesis.gas_limit, 15_000_000);
        for (l2_gas_limit, reachable) in [
            (15_000_000, true),
            (14_985_353, true),
            (14_985_352, false),
            (15_014_647, true),
            (15_014_648, false),
            (12_000_000, false),
            (0, false),
        ] {
            let check = check_native_l2_gas_limit(&genesis, l2_gas_limit);
            assert_eq!(check.is_ok(), reachable, "{l2_gas_limit}: {check:?}");
            let settles = execute_takes_block_1(&genesis, l2_gas_limit).await;
            assert_eq!(settles, reachable, "{l2_gas_limit}");
        }
        // The block that activates London is bounded by twice the gas limit of its parent. The L2
        // can make it, but the EXECUTE precompile has London active in the genesis.
        genesis.config.london_block = Some(1);
        for (genesis_gas_limit, l2_gas_limit) in [
            (7_500_000, 15_000_000),
            (7_500_000, 7_500_000),
            (15_000_000, 15_000_000),
        ] {
            genesis.gas_limit = genesis_gas_limit;
            let check = check_native_l2_gas_limit(&genesis, l2_gas_limit);
            let error = check.unwrap_err().to_string();
            assert!(error.contains("has to activate London"), "{error}");
            assert!(!execute_takes_block_1(&genesis, l2_gas_limit).await);
        }
        genesis.config.london_block = Some(0);
        genesis.gas_limit = 7_500_000;
        assert!(check_native_l2_gas_limit(&genesis, 15_000_000).is_err());
        assert!(!execute_takes_block_1(&genesis, 15_000_000).await);
        assert!(check_native_l2_gas_limit(&genesis, 7_500_000).is_ok());
        assert!(execute_takes_block_1(&genesis, 7_500_000).await);
        genesis.config.amsterdam_time = None;
        assert!(check_native_l2_gas_limit(&genesis, 7_500_000).is_err());
        genesis.config.amsterdam_time = Some(0);
        // Reachable, but over what one L1 transaction can settle, or under what it takes to
        // deliver an L1 message.
        for (gas_limit, accepted) in [
            (TX_MAX_GAS_LIMIT_AMSTERDAM, false),
            (30_000_000, false),
            (400_000, false),
            (MIN_L2_GAS_LIMIT - 1, false),
            (MIN_L2_GAS_LIMIT, true),
        ] {
            genesis.gas_limit = gas_limit;
            let check = check_native_l2_gas_limit(&genesis, gas_limit);
            assert_eq!(check.is_ok(), accepted, "{gas_limit}: {check:?}");
        }
    }

    /// The deployment stops at a gas limit that no block 1 can have, or that the constructor
    /// refuses, before it writes the genesis or sends anything to the L1.
    #[tokio::test]
    async fn native_deployment_stops_at_a_gas_limit_that_cannot_work() {
        let mut genesis = read_genesis_file(NATIVE_L2_GENESIS).unwrap();
        for (genesis_gas_limit, london_block, l2_gas_limit, reason) in [
            (
                15_000_000,
                0,
                12_000_000,
                "block 1 cannot have the gas limit",
            ),
            (
                7_500_000,
                0,
                15_000_000,
                "block 1 cannot have the gas limit",
            ),
            (7_500_000, 1, 15_000_000, "has to activate London"),
            (400_000, 0, 400_000, "no block can deliver an L1 message"),
            (30_000_000, 0, 30_000_000, "advance() cannot settle a block"),
        ] {
            genesis.gas_limit = genesis_gas_limit;
            genesis.config.london_block = Some(london_block);
            let dir = tempfile::tempdir().unwrap();
            let genesis_l2_path = dir.path().join("native_l2.json");
            write_genesis_as_json(genesis.clone(), &genesis_l2_path).unwrap();
            let before = std::fs::read(&genesis_l2_path).unwrap();
            let options = DeployerOptions {
                native_rollups: true,
                native_rollups_relayer_pk: Some(SecretKey::from_slice(&[1; 32]).unwrap()),
                native_rollups_finality_delay: Some(0),
                genesis_l2_path: genesis_l2_path.clone(),
                l2_gas_limit,
                ..Default::default()
            };
            let error = deploy_native_rollup_contracts(options).await.unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
            assert_eq!(std::fs::read(genesis_l2_path).unwrap(), before);
        }
    }

    /// A genesis that cannot be read stops the deployments with an error that names it, before they
    /// send anything to the L1. The one of the L1 is only for the deposits.
    #[tokio::test]
    async fn deployments_stop_at_a_genesis_that_cannot_be_read() {
        let l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l1.set_nonblocking(true).unwrap();
        let rpc_url = Url::parse(&format!("http://{}", l1.local_addr().unwrap())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let genesis = std::fs::read(NATIVE_L2_GENESIS).unwrap();
        // This L1 never answers, so a deployment that asks it for something would not end.
        let deploy_stack = async |options| {
            let deployment = deploy_l1_contracts(options);
            let result = tokio::time::timeout(Duration::from_secs(60), deployment).await;
            result.expect("no request to the L1").map(|_| ())
        };
        for (name, contents, reason) in [
            ("missing.json", None, "open"),
            ("empty.json", Some(&[][..]), "decode"),
            ("text.json", Some(&b"no genesis"[..]), "decode"),
            ("other.json", Some(&b"{\"config\": 1}"[..]), "decode"),
            ("cut.json", Some(&genesis[..genesis.len() / 2]), "decode"),
        ] {
            let unreadable = dir.path().join(name);
            if let Some(contents) = contents {
                std::fs::write(&unreadable, contents).unwrap();
            }
            let options = || DeployerOptions {
                rpc_url: rpc_url.clone(),
                native_rollups_relayer_pk: Some(SecretKey::from_slice(&[1; 32]).unwrap()),
                native_rollups_finality_delay: Some(0),
                genesis_l2_path: unreadable.clone(),
                use_compiled_genesis: false,
                ..Default::default()
            };
            let native = deploy_native_rollup_contracts(options()).await.map(|_| ());
            let stack = deploy_stack(options()).await;
            let deposits = deploy_stack(DeployerOptions {
                deposit_rich: true,
                genesis_l1_path: Some(unreadable.clone()),
                genesis_l2_path: NATIVE_L2_GENESIS.into(),
                ..options()
            });
            for result in [native, stack, deposits.await] {
                let error = result.unwrap_err();
                assert!(matches!(error, DeployerError::GenesisFile(..)), "{error}");
                let error = error.to_string();
                assert!(error.contains(name) && error.contains(reason), "{error}");
            }
            assert_eq!(unreadable.exists(), contents.is_some());
        }
        let options = |deposit_rich| DeployerOptions {
            rpc_url: rpc_url.clone(),
            deposit_rich,
            genesis_l1_path: None,
            genesis_l2_path: NATIVE_L2_GENESIS.into(),
            use_compiled_genesis: false,
            ..Default::default()
        };
        let error = deploy_stack(options(true)).await.unwrap_err().to_string();
        assert!(error.contains("--genesis-l1-path"), "{error}");
        let connection = l1.accept().map(|(_, address)| address);
        assert_eq!(
            connection.unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );

        // Without the deposits, the deployment goes on to the L1.
        let l1 = tokio::net::TcpListener::from_std(l1).unwrap();
        tokio::select! {
            connection = l1.accept() => assert!(connection.is_ok()),
            result = deploy_stack(options(false)) => panic!("no request to the L1: {result:?}"),
        }
    }

    /// A path of a file on Unix, where paths do not have to be UTF-8.
    #[cfg(unix)]
    fn path_that_is_not_utf8(dir: &tempfile::TempDir) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"genesis-\xff.json");
        let path = dir.path().join(name);
        assert!(path.to_str().is_none());
        path
    }

    // The file systems of macOS refuse to make a file with such a name.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn genesis_at_a_path_that_is_not_utf8_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = path_that_is_not_utf8(&dir);
        std::fs::copy(NATIVE_L2_GENESIS, &path).unwrap();
        let expected = read_genesis_file(NATIVE_L2_GENESIS).unwrap().get_block();
        assert_eq!(read_genesis(&path).unwrap().get_block(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn missing_genesis_at_a_path_that_is_not_utf8_is_an_error_with_that_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = path_that_is_not_utf8(&dir);
        match read_genesis(&missing).unwrap_err() {
            DeployerError::GenesisFile(path, GenesisError::File(error)) => {
                assert_eq!(path, missing);
                assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
            }
            error => panic!("{error}"),
        }
    }

    /// The deployment stops at a genesis whose blocks would have other rules than those that
    /// advance() checks them by, before it writes the genesis or sends anything to the L1.
    #[tokio::test]
    async fn native_deployment_stops_at_a_genesis_with_other_rules_than_advance() {
        type Change = fn(&mut ChainConfig);
        let l1 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l1.set_nonblocking(true).unwrap();
        let rpc_url = format!("http://{}", l1.local_addr().unwrap());
        let refused: [(&str, Change); 6] = [
            ("cannot schedule LStar", |c| c.lstar_time = Some(0)),
            ("cannot schedule LStar", |c| c.lstar_time = Some(u64::MAX)),
            ("cannot schedule Hegota", |c| c.hegota_time = Some(0)),
            ("has to activate Amsterdam", |c| c.amsterdam_time = Some(1)),
            ("has to activate Osaka", |c| c.osaka_time = Some(1)),
            ("has the deposit contract", |c| {
                c.deposit_contract_address = Address::repeat_byte(0xd0)
            }),
        ];
        for (reason, change) in refused {
            let mut genesis = read_genesis_file(NATIVE_L2_GENESIS).unwrap();
            change(&mut genesis.config);
            let dir = tempfile::tempdir().unwrap();
            let genesis_l2_path = dir.path().join("native_l2.json");
            write_genesis_as_json(genesis.clone(), &genesis_l2_path).unwrap();
            let before = std::fs::read(&genesis_l2_path).unwrap();
            let options = DeployerOptions {
                rpc_url: Url::parse(&rpc_url).unwrap(),
                native_rollups: true,
                native_rollups_relayer_pk: Some(SecretKey::from_slice(&[1; 32]).unwrap()),
                native_rollups_finality_delay: Some(0),
                genesis_l2_path: genesis_l2_path.clone(),
                l2_gas_limit: genesis.gas_limit,
                ..Default::default()
            };
            // This L1 never answers, so a deployment that asks it for something would not end.
            let deployment = deploy_native_rollup_contracts(options);
            let result = tokio::time::timeout(Duration::from_secs(60), deployment).await;
            let error = result.expect("no request to the L1").unwrap_err();
            assert!(error.to_string().contains(reason), "{reason}: {error}");
            assert_eq!(std::fs::read(genesis_l2_path).unwrap(), before);
            let connection = l1.accept().map(|(_, address)| address);
            assert_eq!(
                connection.unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }
}
