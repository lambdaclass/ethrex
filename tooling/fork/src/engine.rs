#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use ethrex_blockchain::vm::{OverlaidVmDatabase, StateOverride, precompile_moves};
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::{
    Address, H256, U256,
    constants::{DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    tracing::{CallTrace, OpcodeTraceResult, PrestateResult},
    types::{
        AccessList, AccountInfo, AccountUpdate, Block, BlockBody, BlockHeader, ChainConfig, Code,
        EIP1559Transaction, ELASTICITY_MULTIPLIER, Fork, GenericTransaction, Log, Transaction,
        TxKind, bloom_from_logs, calc_excess_blob_gas, calculate_base_fee_per_gas,
        compute_receipts_root, compute_transactions_root, compute_withdrawals_root,
    },
};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::encode::RLPEncode;
use ethrex_vm::backends::ExecutionGasCap;
use ethrex_vm::tracing::OpcodeTracerConfig;
use ethrex_vm::{Evm, ExecutionResult, SimTxConfig};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tracing::debug;
#[cfg(feature = "ethrexdb")]
use tracing::warn;

use crate::accounts::{
    DEFAULT_DERIVATION_PATH_PREFIX, DEFAULT_MNEMONIC, DevAccount, derive_dev_accounts,
};
use crate::backend::{ForkBaseState, GenesisBase, LocalStoreBase, VerifiedRpcBase};
use crate::error::{ForkError, decode_revert_reason};
use crate::security::{SecurityConfig, redact_url};
use std::fmt;
use std::net::SocketAddr;

/// Hard resource caps protecting against CPU, lock, and memory exhaustion DoS.
pub const MAX_MINE_BLOCKS: u64 = 100_000;
pub const MAX_SNAPSHOTS: usize = 10_000;
pub const MAX_BRANCHES: usize = 64;
/// Default branch created on startup and after `anvil_reset` / `hardhat_reset`.
pub const DEFAULT_BRANCH_NAME: &str = "main";
/// Maximum allowed length (in ASCII bytes) of a named fork branch.
pub const MAX_BRANCH_NAME_LEN: usize = 64;
pub const MAX_FILTERS: usize = 1_024;
pub const MAX_PENDING_TXS: usize = 10_000;
pub const MAX_IMPERSONATED_ACCOUNTS: usize = 10_000;
pub const MAX_SIMULATE_V1_TOTAL_CALLS: usize = 1_024;
pub const MAX_SIMULATE_BRANCHES: usize = 256;
pub const MAX_TXS_PER_BRANCH: usize = 128;
/// Hard ceiling on per-call/simulation/block gas so no blocking worker thread can spin indefinitely.
pub const MAX_SIMULATION_GAS: u64 = 500_000_000;
/// Hard ceiling on single `anvil_setCode` bytecode length (2 MiB, ~85x EIP-170 limit).
pub const MAX_SET_CODE_BYTES: usize = 2 * 1024 * 1024;
/// Hard ceiling on cumulative retained mined fork blocks in memory.
pub const MAX_MINED_BLOCKS_HISTORY: usize = 1_000_000;

#[inline]
fn validate_simulation_gas(gas: Option<u64>, default_gas: u64) -> Result<u64, ForkError> {
    match gas {
        Some(g) if g > MAX_SIMULATION_GAS => Err(ForkError::ResourceLimit(format!(
            "requested gas limit {g} exceeds maximum simulation gas ceiling {MAX_SIMULATION_GAS}"
        ))),
        Some(g) => Ok(g),
        None => Ok(default_gas.min(MAX_SIMULATION_GAS)),
    }
}
use crate::state::{
    ForkBlockRecord, ForkStateLayer, ForkTxLocation, ForkVmDb, ForkWorldState, RecordingVmDb,
    RecordingWitnessVmDb,
};

/// Startup configuration for `ethrex fork` (drop-in Anvil-compatible + Ethrex superpowers).
#[derive(Clone)]
pub struct ForkConfig {
    pub datadir: Option<PathBuf>,
    pub fork_url: Option<String>,
    pub fork_block_number: Option<u64>,
    pub verify_rpc: bool,
    pub cache_dir: Option<PathBuf>,
    pub hardfork: String,
    pub chain_id: Option<u64>,
    pub gas_limit: u64,
    pub base_fee: u64,
    pub block_time_secs: Option<u64>,
    pub no_mining: bool,
    pub num_accounts: usize,
    pub initial_balance: U256,
    pub mnemonic: String,
    pub derivation_path: String,
    pub compute_state_root: bool,
    pub silent: bool,
    pub ipc_path: Option<PathBuf>,
    pub security: SecurityConfig,
}

impl fmt::Debug for ForkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ForkConfig")
            .field("datadir", &self.datadir)
            .field("fork_url", &self.fork_url.as_deref().map(redact_url))
            .field("fork_block_number", &self.fork_block_number)
            .field("verify_rpc", &self.verify_rpc)
            .field("cache_dir", &self.cache_dir)
            .field("hardfork", &self.hardfork)
            .field("chain_id", &self.chain_id)
            .field("gas_limit", &self.gas_limit)
            .field("base_fee", &self.base_fee)
            .field("block_time_secs", &self.block_time_secs)
            .field("no_mining", &self.no_mining)
            .field("num_accounts", &self.num_accounts)
            .field("mnemonic", &"[REDACTED]")
            .field("derivation_path", &self.derivation_path)
            .field("compute_state_root", &self.compute_state_root)
            .field("silent", &self.silent)
            .field("ipc_path", &self.ipc_path)
            .field("security", &self.security)
            .finish()
    }
}

impl Default for ForkConfig {
    fn default() -> Self {
        Self {
            datadir: None,
            fork_url: None,
            fork_block_number: None,
            verify_rpc: true,
            cache_dir: default_fork_cache_dir(),
            hardfork: "osaka".to_string(),
            chain_id: None,
            gas_limit: 30_000_000,
            base_fee: 1_000_000_000,
            block_time_secs: None,
            no_mining: false,
            num_accounts: 10,
            initial_balance: U256::from(10_000u64) * U256::exp10(18),
            mnemonic: DEFAULT_MNEMONIC.to_string(),
            derivation_path: DEFAULT_DERIVATION_PATH_PREFIX.to_string(),
            compute_state_root: true,
            silent: false,
            ipc_path: None,
            security: SecurityConfig::default(),
        }
    }
}

fn default_fork_cache_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/ethrex/fork"))
}

#[derive(Clone)]
pub enum ForkEvent {
    NewHead(Arc<ForkBlockRecord>),
    PendingTx(H256),
}

#[derive(Clone, Debug)]
pub struct PendingTx {
    pub tx: Transaction,
    pub sender: Address,
    pub hash: H256,
    pub impersonated: bool,
}

#[derive(Clone, Debug)]
pub enum ForkFilter {
    Logs {
        from_block: Option<u64>,
        to_block: Option<u64>,
        addresses: Vec<Address>,
        topics: Vec<Option<Vec<H256>>>,
        last_polled_block: u64,
    },
    Blocks {
        last_polled_block: u64,
    },
    PendingTxs {
        seen: Vec<H256>,
    },
}

/// One simulated block specification for `eth_simulateV1`.
#[derive(Clone, Debug, Default)]
pub struct ForkSimulateBlockSpec {
    pub number: Option<u64>,
    pub timestamp: Option<u64>,
    pub gas_limit: Option<u64>,
    pub coinbase: Option<Address>,
    pub prev_randao: Option<H256>,
    pub base_fee_per_gas: Option<u64>,
    pub state_overrides: BTreeMap<Address, StateOverride>,
    pub calls: Vec<GenericTransaction>,
}

/// Detailed transaction profiling report (`ethrex_profileCall`).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileReport {
    pub success: bool,
    pub gas_used: u64,
    pub wall_time_us: u64,
    pub mgas_per_sec: f64,
    pub storage_reads_total: usize,
    pub unique_storage_slots: usize,
    pub unique_accounts_read: usize,
    pub cold_slots: Vec<String>,
    pub opcode_summary: Vec<OpcodeStat>,
    pub call_trace: Value,
    pub speedscope_folded: Vec<String>,
    pub block_access_list: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpcodeStat {
    pub opcode: String,
    pub count: u64,
    pub total_gas: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSimulationResult {
    pub label: String,
    pub tx_results: Vec<Value>,
    pub total_gas_used: u64,
    pub wall_time_us: u64,
}

#[derive(Clone)]
struct BranchEntry {
    world: ForkWorldState,
    parent_branch: Option<String>,
    pending_txs: Vec<PendingTx>,
}

#[derive(Clone)]
struct SnapshotEntry {
    branch: String,
    world: ForkWorldState,
}

/// Lightweight O(1) snapshot of a branch's header metadata and immutable state pointer captured
/// under the engine lock so `dirty_counts()` can be computed strictly lock-free.
struct BranchSummaryInput {
    name: String,
    active: bool,
    block_number: u64,
    block_hash: H256,
    state_root: H256,
    parent_branch: Option<String>,
    state: Arc<ForkStateLayer>,
}

impl BranchSummaryInput {
    fn from_world(
        name: String,
        active: bool,
        world: &ForkWorldState,
        parent_branch: Option<String>,
    ) -> Self {
        Self {
            name,
            active,
            block_number: world.head_header.number,
            block_hash: world.head_hash,
            state_root: world.head_header.state_root,
            parent_branch,
            state: Arc::clone(&world.state),
        }
    }

    fn into_json(self) -> Value {
        let (dirty_accounts, dirty_slots) = self.state.dirty_counts();
        json!({
            "name": self.name,
            "active": self.active,
            "blockNumber": format!("0x{:x}", self.block_number),
            "blockHash": format!("{:#x}", self.block_hash),
            "stateRoot": format!("{:#x}", self.state_root),
            "parentBranch": self.parent_branch,
            "dirtyAccounts": dirty_accounts,
            "dirtySlots": dirty_slots,
        })
    }
}

/// Validate a named fork branch identifier (`[a-zA-Z0-9._/-]{1,64}`, rejecting `..`, `.` path
/// segments, leading/trailing `/`, and consecutive `//`).
pub fn validate_branch_name(name: &str) -> Result<(), ForkError> {
    if name.is_empty() || name.len() > MAX_BRANCH_NAME_LEN {
        return Err(ForkError::InvalidParams(format!(
            "branch name length must be between 1 and {MAX_BRANCH_NAME_LEN} ASCII characters"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
    {
        return Err(ForkError::InvalidParams(
            "branch name may only contain [a-zA-Z0-9._/-]".into(),
        ));
    }
    if name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
        || name.contains("..")
        || name.split('/').any(|seg| seg.is_empty() || seg == ".")
    {
        return Err(ForkError::InvalidParams(format!(
            "invalid branch name '{name}': '..' sequences, '.' segments, leading/trailing '/', and '//' are not allowed"
        )));
    }
    Ok(())
}

fn initialize_fork_world(
    config: &ForkConfig,
    base: &Arc<dyn ForkBaseState>,
    dev_accounts: &[DevAccount],
) -> Result<ForkWorldState, ForkError> {
    let chain_id = config
        .chain_id
        .unwrap_or_else(|| base.chain_config().chain_id);
    let coinbase = dev_accounts.first().map(|a| a.address).unwrap_or_default();

    let mut world = ForkWorldState::initial(base, chain_id, coinbase);
    world.env.automine = !config.no_mining && config.block_time_secs.is_none();

    if config.datadir.is_some() || config.fork_url.is_some() {
        let mut fund_updates = Vec::with_capacity(dev_accounts.len());
        for dev in dev_accounts {
            let existing = base.get_account_state(dev.address)?;
            let mut info = existing
                .map(|a| AccountInfo {
                    code_hash: a.code_hash,
                    balance: a.balance,
                    nonce: a.nonce,
                })
                .unwrap_or_default();
            if info.balance < config.initial_balance {
                info.balance = config.initial_balance;
                fund_updates.push(AccountUpdate {
                    address: dev.address,
                    removed: false,
                    info: Some(info),
                    code: None,
                    added_storage: SeededHashMap::default(),
                    removed_storage: false,
                });
            }
        }
        if !fund_updates.is_empty() {
            #[cfg(feature = "ethrexdb")]
            let next_branch = if config.compute_state_root
                && let Some(ref br) = world.state.ethrexdb_branch
            {
                let next_h = world.head_header.number.saturating_add(1);
                let lbl = H256(keccak_hash(next_h.to_be_bytes()));
                Some(crate::state::apply_updates_to_ethrexdb_branch(
                    br.as_ref(),
                    next_h,
                    lbl,
                    &fund_updates,
                )?)
            } else {
                None
            };

            world.state = world.state.with_updates(
                fund_updates,
                #[cfg(feature = "ethrexdb")]
                next_branch,
            );

            #[cfg(feature = "ethrexdb")]
            if let Some(ref br) = world.state.ethrexdb_branch {
                world.head_header.state_root = H256(br.state_root().0);
            }
        }
    }
    Ok(world)
}

struct EngineMutable {
    base: Arc<dyn ForkBaseState>,
    world: ForkWorldState,
    active_branch: String,
    branches: BTreeMap<String, BranchEntry>,
    snapshots: BTreeMap<u64, SnapshotEntry>,
    next_snapshot_id: u64,
    pending_txs: Vec<PendingTx>,
    filters: HashMap<u64, ForkFilter>,
    next_filter_id: u64,
    interval_mining_secs: Option<u64>,
}

/// Thread-safe core simulator runtime powering `ethrex fork`.
pub struct ForkEngine {
    pub config: ForkConfig,
    pub dev_accounts: Vec<DevAccount>,
    dev_account_map: SeededHashMap<Address, DevAccount>,
    crypto: Arc<dyn Crypto>,
    inner: RwLock<EngineMutable>,
    events_tx: broadcast::Sender<ForkEvent>,
    pub boot_elapsed: Duration,
    synthetic_tx_nonce: AtomicU64,
    logging_enabled: AtomicBool,
    overlay_bytes_used: std::sync::atomic::AtomicUsize,
}

impl ForkEngine {
    pub fn new(config: ForkConfig) -> Result<Arc<Self>, ForkError> {
        let t0 = Instant::now();
        config.security.validate_startup()?;
        if config.gas_limit > MAX_SIMULATION_GAS {
            return Err(ForkError::ResourceLimit(format!(
                "configured gas_limit {} exceeds maximum {MAX_SIMULATION_GAS}",
                config.gas_limit
            )));
        }

        let dev_accounts = derive_dev_accounts(
            &config.mnemonic,
            "",
            &config.derivation_path,
            config.num_accounts,
        )?;
        let mut dev_account_map: SeededHashMap<Address, DevAccount> = SeededHashMap::default();
        for a in &dev_accounts {
            dev_account_map.insert(a.address, a.clone());
        }

        let base = build_base_state(&config, &dev_accounts, None)?;
        let world = initialize_fork_world(&config, &base, &dev_accounts)?;

        let (events_tx, _) = broadcast::channel(1024);
        let boot_elapsed = t0.elapsed();
        let logging_enabled = AtomicBool::new(!config.silent);

        let mut branches = BTreeMap::new();
        branches.insert(
            DEFAULT_BRANCH_NAME.to_string(),
            BranchEntry {
                world: world.clone(),
                parent_branch: None,
                pending_txs: Vec::new(),
            },
        );

        let mutable = EngineMutable {
            base,
            world,
            active_branch: DEFAULT_BRANCH_NAME.to_string(),
            branches,
            snapshots: BTreeMap::new(),
            next_snapshot_id: 1,
            pending_txs: Vec::new(),
            filters: HashMap::new(),
            next_filter_id: 1,
            interval_mining_secs: config.block_time_secs,
        };

        Ok(Arc::new(Self {
            config,
            dev_accounts,
            dev_account_map,
            crypto: Arc::new(NativeCrypto),
            inner: RwLock::new(mutable),
            events_tx,
            boot_elapsed,
            synthetic_tx_nonce: AtomicU64::new(1),
            logging_enabled,
            overlay_bytes_used: std::sync::atomic::AtomicUsize::new(0),
        }))
    }

    pub fn set_logging_enabled(&self, enabled: bool) {
        self.logging_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_logging_enabled(&self) -> bool {
        self.logging_enabled.load(Ordering::Relaxed)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ForkEvent> {
        self.events_tx.subscribe()
    }

    pub fn backend_kind(&self) -> &'static str {
        self.inner
            .read()
            .map(|g| g.base.backend_kind())
            .unwrap_or("unknown")
    }

    pub fn chain_id(&self) -> u64 {
        self.inner
            .read()
            .map(|g| g.world.env.chain_id)
            .unwrap_or(31337)
    }

    pub fn block_number(&self) -> u64 {
        self.inner
            .read()
            .map(|g| g.world.head_header.number)
            .unwrap_or(0)
    }

    pub fn head_header(&self) -> BlockHeader {
        self.inner
            .read()
            .map(|g| g.world.head_header.clone())
            .unwrap_or_default()
    }

    pub fn node_info(&self) -> Value {
        let Ok(g) = self.inner.read() else {
            return json!({});
        };
        let base_hdr = g.base.base_header();
        json!({
            "currentBlockNumber": format!("0x{:x}", g.world.head_header.number),
            "currentBlockTimestamp": g.world.head_header.timestamp,
            "currentBlockHash": format!("{:#x}", g.world.head_hash),
            "hardFork": self.config.hardfork,
            "transactionOrder": "fees",
            "environment": {
                "baseFee": format!("0x{:x}", g.world.head_header.base_fee_per_gas.unwrap_or(0)),
                "chainId": g.world.env.chain_id,
                "gasLimit": format!("0x{:x}", g.world.env.block_gas_limit),
                "gasPrice": format!("0x{:x}", g.world.head_header.base_fee_per_gas.unwrap_or(0) + 1_000_000_000),
            },
            "forkConfig": {
                "backend": g.base.backend_kind(),
                "forkUrl": g.base.fork_url().map(redact_url),
                "forkBlockNumber": base_hdr.number,
                "forkBlockHash": format!("{:#x}", base_hdr.hash()),
                "verifyRpc": self.config.verify_rpc,
            },
            "ethrex": {
                "activeBranch": g.active_branch,
                "branches": g.branches.keys().collect::<Vec<_>>(),
                "bootTimeMs": self.boot_elapsed.as_secs_f64() * 1000.0,
                "computeStateRoot": self.config.compute_state_root,
            }
        })
    }

    /// O(1) resolution of `(state_layer, header, base, chain_config, mined_hashes)` at `block_tag`.
    #[allow(clippy::type_complexity)]
    fn resolve_state_at(
        &self,
        block_tag: Option<&str>,
    ) -> Result<
        (
            Arc<ForkStateLayer>,
            BlockHeader,
            Arc<dyn ForkBaseState>,
            ChainConfig,
            Arc<BTreeMap<u64, H256>>,
        ),
        ForkError,
    > {
        let g = self
            .inner
            .read()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        let base = Arc::clone(&g.base);
        let mut chain_cfg = base.chain_config();
        chain_cfg.chain_id = g.world.env.chain_id;
        // O(1) Arc clone — zero BTreeMap copy even after 100,000 mined blocks!
        let mined_hashes = Arc::clone(&g.world.mined_block_hashes);

        let tag = block_tag.unwrap_or("latest");
        let (state, header) = match tag {
            "latest" | "pending" | "safe" | "finalized" => {
                (Arc::clone(&g.world.state), g.world.head_header.clone())
            }
            "earliest" => {
                let hdr = base
                    .get_block_by_number(0)?
                    .map(|b| b.header)
                    .unwrap_or_else(|| base.base_header());
                (
                    ForkStateLayer::empty(
                        #[cfg(feature = "ethrexdb")]
                        None,
                    ),
                    hdr,
                )
            }
            hex_or_hash => {
                let trimmed = hex_or_hash
                    .strip_prefix("0x")
                    .or_else(|| hex_or_hash.strip_prefix("0X"))
                    .unwrap_or(hex_or_hash);
                if trimmed.len() == 64 {
                    let h = crate::backend::parse_hex_h256(hex_or_hash)?;
                    if h == g.world.head_hash {
                        (Arc::clone(&g.world.state), g.world.head_header.clone())
                    } else if let Some(&num) = g.world.block_number_by_hash.get(&h)
                        && let Some(rec) = g.world.blocks_by_number.get(&num)
                    {
                        (Arc::clone(&rec.post_state), rec.block.header.clone())
                    } else if let Some(b) = base.get_block_by_hash(h)? {
                        (
                            ForkStateLayer::empty(
                                #[cfg(feature = "ethrexdb")]
                                None,
                            ),
                            b.header,
                        )
                    } else {
                        return Err(ForkError::NotFound(format!("block hash {h:#x} not found")));
                    }
                } else {
                    let num = crate::backend::parse_hex_u64(hex_or_hash)?;
                    if num == g.world.head_header.number {
                        (Arc::clone(&g.world.state), g.world.head_header.clone())
                    } else if let Some(rec) = g.world.blocks_by_number.get(&num) {
                        (Arc::clone(&rec.post_state), rec.block.header.clone())
                    } else if let Some(b) = base.get_block_by_number(num)? {
                        (
                            ForkStateLayer::empty(
                                #[cfg(feature = "ethrexdb")]
                                None,
                            ),
                            b.header,
                        )
                    } else {
                        return Err(ForkError::NotFound(format!("block {num} not found")));
                    }
                }
            }
        };

        Ok((state, header, base, chain_cfg, mined_hashes))
    }

    // -------------------------------------------------------------------------
    // Standard Read Queries
    // -------------------------------------------------------------------------

    pub fn get_balance(
        &self,
        address: Address,
        block_tag: Option<&str>,
    ) -> Result<U256, ForkError> {
        let (state, _, base, _, _) = self.resolve_state_at(block_tag)?;
        Ok(state
            .resolve_account(base.as_ref(), address)?
            .map(|a| a.balance)
            .unwrap_or_default())
    }

    pub fn get_transaction_count(
        &self,
        address: Address,
        block_tag: Option<&str>,
    ) -> Result<u64, ForkError> {
        let (state, _, base, _, _) = self.resolve_state_at(block_tag)?;
        let mut nonce = state
            .resolve_account(base.as_ref(), address)?
            .map(|a| a.nonce)
            .unwrap_or(0);
        if block_tag == Some("pending")
            && let Ok(g) = self.inner.read()
        {
            let pending_for_addr = g
                .pending_txs
                .iter()
                .filter(|pt| pt.sender == address)
                .count() as u64;
            nonce = nonce.saturating_add(pending_for_addr);
        }
        Ok(nonce)
    }

    pub fn get_code(&self, address: Address, block_tag: Option<&str>) -> Result<Bytes, ForkError> {
        let (state, _, base, _, _) = self.resolve_state_at(block_tag)?;
        let Some(acct) = state.resolve_account(base.as_ref(), address)? else {
            return Ok(Bytes::new());
        };
        if acct.code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Bytes::new());
        }
        let code = state.resolve_code(base.as_ref(), acct.code_hash, Some(address))?;
        Ok(code.code_bytes())
    }

    pub fn get_storage_at(
        &self,
        address: Address,
        slot: H256,
        block_tag: Option<&str>,
    ) -> Result<U256, ForkError> {
        let (state, _, base, _, _) = self.resolve_state_at(block_tag)?;
        state.resolve_storage(base.as_ref(), address, slot)
    }

    pub fn get_proof(
        &self,
        address: Address,
        slots: &[H256],
        block_tag: Option<&str>,
    ) -> Result<Value, ForkError> {
        let (state, _, base, _, _) = self.resolve_state_at(block_tag)?;

        #[cfg(feature = "ethrexdb")]
        if let Some(ref branch) = state.ethrexdb_branch {
            use ethrex_storage::ethrexdb::{AccountHash, H256 as DbH256, SlotHash};
            let acct_hash = AccountHash(DbH256(keccak_hash(address.as_bytes())));
            let slot_hashes: Vec<SlotHash> = slots
                .iter()
                .map(|s| SlotHash(DbH256(keccak_hash(s.as_bytes()))))
                .collect();
            if let Ok(proof) = branch.get_proof_v6(acct_hash, &slot_hashes) {
                let acct = state
                    .resolve_account(base.as_ref(), address)?
                    .unwrap_or_default();
                let storage_proofs: Vec<Value> = slots
                    .iter()
                    .zip(proof.storage_proofs.iter())
                    .map(|(slot, sp)| {
                        let val = state
                            .resolve_storage(base.as_ref(), address, *slot)
                            .unwrap_or_default();
                        let nodes: Vec<String> = sp
                            .proof
                            .iter()
                            .map(|n| format!("0x{}", hex::encode(n)))
                            .collect();
                        json!({
                            "key": format!("{slot:#x}"),
                            "value": format!("{val:#x}"),
                            "proof": nodes,
                        })
                    })
                    .collect();
                let acct_nodes: Vec<String> = proof
                    .account_proof
                    .iter()
                    .map(|n| format!("0x{}", hex::encode(n)))
                    .collect();
                return Ok(json!({
                    "address": format!("{address:#x}"),
                    "accountProof": acct_nodes,
                    "balance": format!("{:#x}", acct.balance),
                    "codeHash": format!("{:#x}", acct.code_hash),
                    "nonce": format!("0x{:x}", acct.nonce),
                    "storageHash": format!("{:#x}", acct.storage_root),
                    "storageProof": storage_proofs,
                }));
            }
        }

        let acct = state
            .resolve_account(base.as_ref(), address)?
            .unwrap_or_default();
        let storage_proofs: Vec<Value> = slots
            .iter()
            .map(|slot| {
                let val = state
                    .resolve_storage(base.as_ref(), address, *slot)
                    .unwrap_or_default();
                json!({
                    "key": format!("{slot:#x}"),
                    "value": format!("{val:#x}"),
                    "proof": [],
                })
            })
            .collect();
        let storage_hash = if acct.storage_root == H256([0xff; 32]) {
            *EMPTY_TRIE_HASH
        } else {
            acct.storage_root
        };
        Ok(json!({
            "address": format!("{address:#x}"),
            "accountProof": [],
            "balance": format!("{:#x}", acct.balance),
            "codeHash": format!("{:#x}", acct.code_hash),
            "nonce": format!("0x{:x}", acct.nonce),
            "storageHash": format!("{storage_hash:#x}"),
            "storageProof": storage_proofs,
        }))
    }

    #[allow(clippy::type_complexity)]
    pub fn get_block_by_number(
        &self,
        block_tag: &str,
    ) -> Result<Option<(Block, H256, Vec<Address>, Vec<H256>)>, ForkError> {
        let g = self
            .inner
            .read()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        let target_num = match block_tag {
            "latest" | "pending" | "safe" | "finalized" => g.world.head_header.number,
            "earliest" => 0,
            s => crate::backend::parse_hex_u64(s)?,
        };
        if let Some(rec) = g.world.blocks_by_number.get(&target_num) {
            return Ok(Some((
                rec.block.clone(),
                rec.block_hash,
                rec.senders.clone(),
                rec.tx_hashes.clone(),
            )));
        }
        if let Some(b) = g.base.get_block_by_number(target_num)? {
            let h = b.header.hash();
            let senders: Vec<Address> = b
                .body
                .transactions
                .iter()
                .map(|tx| tx.sender(self.crypto.as_ref()).unwrap_or_default())
                .collect();
            let hashes: Vec<H256> = b
                .body
                .transactions
                .iter()
                .map(|tx| tx.hash(self.crypto.as_ref()))
                .collect();
            return Ok(Some((b, h, senders, hashes)));
        }
        Ok(None)
    }

    #[allow(clippy::type_complexity)]
    pub fn get_block_by_hash(
        &self,
        hash: H256,
    ) -> Result<Option<(Block, H256, Vec<Address>, Vec<H256>)>, ForkError> {
        let g = self
            .inner
            .read()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        if let Some(&num) = g.world.block_number_by_hash.get(&hash)
            && let Some(rec) = g.world.blocks_by_number.get(&num)
        {
            return Ok(Some((
                rec.block.clone(),
                rec.block_hash,
                rec.senders.clone(),
                rec.tx_hashes.clone(),
            )));
        }
        if let Some(b) = g.base.get_block_by_hash(hash)? {
            let senders: Vec<Address> = b
                .body
                .transactions
                .iter()
                .map(|tx| tx.sender(self.crypto.as_ref()).unwrap_or_default())
                .collect();
            let hashes: Vec<H256> = b
                .body
                .transactions
                .iter()
                .map(|tx| tx.hash(self.crypto.as_ref()))
                .collect();
            return Ok(Some((b, hash, senders, hashes)));
        }
        Ok(None)
    }

    pub fn get_tx_location(&self, hash: H256) -> Option<Arc<ForkTxLocation>> {
        self.inner
            .read()
            .ok()
            .and_then(|g| g.world.tx_index.get(&hash).cloned())
    }

    pub fn get_block_record(
        &self,
        block_tag: &str,
    ) -> Result<Option<Arc<ForkBlockRecord>>, ForkError> {
        let g = self
            .inner
            .read()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        let target_num = match block_tag {
            "latest" | "pending" | "safe" | "finalized" => g.world.head_header.number,
            "earliest" => 0,
            s => crate::backend::parse_hex_u64(s)?,
        };
        Ok(g.world.blocks_by_number.get(&target_num).cloned())
    }

    // -------------------------------------------------------------------------
    // Execution: eth_call, eth_estimateGas, eth_createAccessList, eth_simulateV1
    // -------------------------------------------------------------------------

    pub fn eth_call(
        &self,
        mut tx: GenericTransaction,
        block_tag: Option<&str>,
        overrides: Option<BTreeMap<Address, StateOverride>>,
    ) -> Result<Bytes, ForkError> {
        let (state, header, base, chain_cfg, mined_hashes) = self.resolve_state_at(block_tag)?;
        tx.gas = Some(validate_simulation_gas(
            tx.gas,
            header.gas_limit.max(30_000_000),
        )?);
        let vm_db = ForkVmDb::new(base, state, chain_cfg, mined_hashes);
        let mut evm = if let Some(ov) = overrides {
            let moves = precompile_moves(&ov);
            let overlaid = OverlaidVmDatabase::new(vm_db, Arc::new(ov), header.number);
            let mut e = Evm::new_for_l1_pooled(overlaid, Arc::clone(&self.crypto));
            e.set_precompile_moves(moves);
            e
        } else {
            Evm::new_for_l1_pooled(vm_db, Arc::clone(&self.crypto))
        };

        let result = evm
            .simulate_tx_from_generic(&tx, &header, ExecutionGasCap::Lifted)
            .map_err(|e| ForkError::Vm(e.to_string()))?;

        match result {
            ExecutionResult::Success { output, .. } => Ok(output),
            ExecutionResult::Revert { output, .. } => Err(ForkError::Revert {
                reason: decode_revert_reason(&output),
                data: output,
            }),
            ExecutionResult::Halt { reason, .. } => {
                Err(ForkError::Vm(format!("EVM halted: {reason}")))
            }
        }
    }

    pub fn eth_estimate_gas(
        &self,
        mut tx: GenericTransaction,
        block_tag: Option<&str>,
        overrides: Option<BTreeMap<Address, StateOverride>>,
    ) -> Result<u64, ForkError> {
        let (state, header, base, chain_cfg, mined_hashes) = self.resolve_state_at(block_tag)?;
        let cap = tx
            .gas
            .unwrap_or(header.gas_limit)
            .min(header.gas_limit)
            .max(21_000);
        let overrides_arc = overrides.map(Arc::new);

        let run_at = |gas_limit: u64| -> Result<ExecutionResult, ForkError> {
            let mut attempt = tx.clone();
            attempt.gas = Some(gas_limit);
            let vm_db = ForkVmDb::new(
                Arc::clone(&base),
                Arc::clone(&state),
                chain_cfg,
                Arc::clone(&mined_hashes),
            );
            let mut evm = if let Some(ref ov) = overrides_arc {
                let moves = precompile_moves(ov);
                let overlaid = OverlaidVmDatabase::new(vm_db, Arc::clone(ov), header.number);
                let mut e = Evm::new_for_l1_pooled(overlaid, Arc::clone(&self.crypto));
                e.set_precompile_moves(moves);
                e
            } else {
                Evm::new_for_l1_pooled(vm_db, Arc::clone(&self.crypto))
            };
            evm.simulate_tx_from_generic(&attempt, &header, ExecutionGasCap::Enforced)
                .map_err(|e| ForkError::Vm(e.to_string()))
        };

        let initial = run_at(cap)?;
        let actual_used = match initial {
            ExecutionResult::Success { gas_used, .. } => gas_used,
            ExecutionResult::Revert { output, .. } => {
                return Err(ForkError::Revert {
                    reason: decode_revert_reason(&output),
                    data: output,
                });
            }
            ExecutionResult::Halt { reason, .. } => {
                return Err(ForkError::Vm(format!("gas estimation halted: {reason}")));
            }
        };

        let mut lo = actual_used.max(21_000).saturating_sub(1);
        let mut hi = cap;

        let fast_probe = actual_used.saturating_add(4_096).min(cap);
        if fast_probe < hi && matches!(run_at(fast_probe), Ok(ExecutionResult::Success { .. })) {
            hi = fast_probe;
        }

        while lo + 1 < hi {
            if (hi - lo) * 100 <= hi {
                break;
            }
            let mid = lo + (hi - lo) / 2;
            match run_at(mid) {
                Ok(ExecutionResult::Success { .. }) => hi = mid,
                _ => lo = mid,
            }
        }
        tx.gas = Some(hi);
        Ok(hi)
    }

    pub fn eth_create_access_list(
        &self,
        mut tx: GenericTransaction,
        block_tag: Option<&str>,
    ) -> Result<(u64, AccessList, Option<String>), ForkError> {
        let (state, header, base, chain_cfg, mined_hashes) = self.resolve_state_at(block_tag)?;
        if tx.gas.is_none() {
            tx.gas = Some(header.gas_limit);
        }
        let vm_db = ForkVmDb::new(base, state, chain_cfg, mined_hashes);
        let mut evm = Evm::new_for_l1_pooled(vm_db, Arc::clone(&self.crypto));
        evm.create_access_list(&tx, &header)
            .map_err(|e| ForkError::Vm(e.to_string()))
    }

    /// Multi-block atomic `eth_simulateV1` execution directly over `ForkVmDb` with block & state
    /// overrides, cumulative cross-block state chaining, and `traceTransfers` support.
    pub fn eth_simulate_v1(
        &self,
        block_specs: Vec<ForkSimulateBlockSpec>,
        block_tag: Option<&str>,
        validation: bool,
        trace_transfers: bool,
    ) -> Result<Vec<Value>, ForkError> {
        if block_specs.len() > 256 {
            return Err(ForkError::ResourceLimit(
                "eth_simulateV1 exceeds 256-block limit".into(),
            ));
        }
        let total_calls: usize = block_specs.iter().map(|b| b.calls.len()).sum();
        if total_calls > MAX_SIMULATE_V1_TOTAL_CALLS {
            return Err(ForkError::ResourceLimit(format!(
                "eth_simulateV1 total calls ({total_calls}) exceeds limit {MAX_SIMULATE_V1_TOTAL_CALLS}"
            )));
        }
        let (mut cur_state, mut prev_header, base, chain_cfg, base_mined_hashes) =
            self.resolve_state_at(block_tag)?;
        let mut sim_hashes = (*base_mined_hashes).clone();
        let mut out_blocks = Vec::with_capacity(block_specs.len());

        for spec in block_specs {
            let next_num = spec
                .number
                .unwrap_or_else(|| prev_header.number.saturating_add(1));
            let next_ts = spec
                .timestamp
                .unwrap_or_else(|| prev_header.timestamp.saturating_add(12));
            let next_gas_limit = validate_simulation_gas(spec.gas_limit, prev_header.gas_limit)?;
            let next_base_fee = spec.base_fee_per_gas.or(prev_header.base_fee_per_gas);
            let header = BlockHeader {
                parent_hash: prev_header.hash(),
                number: next_num,
                timestamp: next_ts,
                gas_limit: next_gas_limit,
                coinbase: spec.coinbase.unwrap_or(prev_header.coinbase),
                prev_randao: spec.prev_randao.unwrap_or(prev_header.prev_randao),
                base_fee_per_gas: next_base_fee,
                ..prev_header.clone()
            };

            // Materialize any per-block state overrides onto `cur_state` for this simulation.
            if !spec.state_overrides.is_empty() {
                let mut ov_updates = Vec::with_capacity(spec.state_overrides.len());
                for (addr, ov) in &spec.state_overrides {
                    let existing = cur_state.resolve_account(base.as_ref(), *addr)?;
                    let mut info = existing
                        .map(|a| AccountInfo {
                            code_hash: a.code_hash,
                            balance: a.balance,
                            nonce: a.nonce,
                        })
                        .unwrap_or_default();
                    let mut u = AccountUpdate::new(*addr);
                    if let Some(bal) = ov.balance {
                        info.balance = bal;
                    }
                    if let Some(n) = ov.nonce {
                        info.nonce = n;
                    }
                    if let Some((ch, ref code)) = ov.code {
                        info.code_hash = ch;
                        u.code = Some(code.clone());
                    }
                    match &ov.storage_mode {
                        ethrex_blockchain::vm::StorageMode::None => {}
                        ethrex_blockchain::vm::StorageMode::Diff(m) => {
                            for (&k, &v) in m {
                                u.added_storage.insert(k, v);
                            }
                        }
                        ethrex_blockchain::vm::StorageMode::Replace(m) => {
                            u.removed_storage = true;
                            for (&k, &v) in m {
                                u.added_storage.insert(k, v);
                            }
                        }
                    }
                    u.info = Some(info);
                    ov_updates.push(u);
                }
                cur_state = cur_state.with_updates(
                    ov_updates,
                    #[cfg(feature = "ethrexdb")]
                    None,
                );
            }

            let vm_db = ForkVmDb::new(
                Arc::clone(&base),
                Arc::clone(&cur_state),
                chain_cfg,
                Arc::new(sim_hashes.clone()),
            );
            let mut evm = Evm::new_for_l1_pooled(vm_db, Arc::clone(&self.crypto));
            let sim_cfg = SimTxConfig {
                validate: validation,
                trace_transfers,
            };

            let mut cum_gas = 0u64;
            let mut call_results = Vec::with_capacity(spec.calls.len());
            let mut block_tx_hashes = Vec::with_capacity(spec.calls.len());
            let mut log_index: u64 = 0;

            for (tx_idx, call) in spec.calls.into_iter().enumerate() {
                let sender = call.from;
                let nonce = match call.nonce {
                    Some(n) => n,
                    None => evm.get_account_nonce(sender).unwrap_or(0),
                };
                let gas_limit =
                    validate_simulation_gas(call.gas, header.gas_limit.saturating_sub(cum_gas))?;
                let max_fee = call
                    .max_fee_per_gas
                    .or_else(|| (!call.gas_price.is_zero()).then_some(call.gas_price))
                    .unwrap_or_else(|| {
                        if validation {
                            U256::from(header.base_fee_per_gas.unwrap_or(0))
                        } else {
                            U256::zero()
                        }
                    });
                let max_prio = call
                    .max_priority_fee_per_gas
                    .unwrap_or_default()
                    .min(max_fee);
                let access_list: AccessList = call
                    .access_list
                    .into_iter()
                    .map(|e| (e.address, e.storage_keys))
                    .collect();
                let eip1559 = EIP1559Transaction {
                    chain_id: call.chain_id.unwrap_or(chain_cfg.chain_id),
                    nonce,
                    max_priority_fee_per_gas: max_prio,
                    max_fee_per_gas: max_fee,
                    gas_limit,
                    to: call.to,
                    value: call.value,
                    data: call.input,
                    access_list,
                    signature_r: U256::one(),
                    signature_s: U256::from((tx_idx as u64) + 1),
                    ..Default::default()
                };
                let _ = eip1559.sender_cache.set(sender);
                let tx = Transaction::EIP1559Transaction(eip1559);
                let tx_hash = tx.hash(self.crypto.as_ref());
                block_tx_hashes.push(tx_hash);

                match evm.execute_tx_simulate(&tx, &header, &mut cum_gas, sender, &sim_cfg) {
                    Ok(report) => {
                        let logs_json: Vec<Value> = report
                            .logs
                            .iter()
                            .map(|l| {
                                let v = format_rpc_log(
                                    l,
                                    header.number,
                                    header.hash(),
                                    tx_hash,
                                    tx_idx as u64,
                                    log_index,
                                );
                                log_index += 1;
                                v
                            })
                            .collect();
                        let ok = report.is_success();
                        let mut entry = json!({
                            "returnData": format!("0x{}", hex::encode(&report.output)),
                            "logs": logs_json,
                            "gasUsed": format!("0x{:x}", report.gas_spent),
                            "status": if ok { "0x1" } else { "0x0" },
                        });
                        if !ok && let Some(m) = entry.as_object_mut() {
                            m.insert(
                                "error".into(),
                                json!({
                                    "code": 3,
                                    "message": decode_revert_reason(&report.output)
                                        .unwrap_or_else(|| "execution reverted".into()),
                                    "data": format!("0x{}", hex::encode(&report.output)),
                                }),
                            );
                        }
                        call_results.push(entry);
                    }
                    Err(e) => {
                        return Err(ForkError::TxRejected(format!(
                            "eth_simulateV1 block #{next_num} call #{tx_idx} failed: {e}"
                        )));
                    }
                }
            }

            let updates = evm
                .get_state_transitions()
                .map_err(|e| ForkError::Vm(e.to_string()))?;
            cur_state = cur_state.with_updates(
                updates,
                #[cfg(feature = "ethrexdb")]
                None,
            );

            let mut final_hdr = header;
            final_hdr.gas_used = cum_gas;
            let bhash = final_hdr.hash();
            sim_hashes.insert(final_hdr.number, bhash);

            out_blocks.push(json!({
                "number": format!("0x{:x}", final_hdr.number),
                "hash": format!("{bhash:#x}"),
                "parentHash": format!("{:#x}", final_hdr.parent_hash),
                "timestamp": format!("0x{:x}", final_hdr.timestamp),
                "gasLimit": format!("0x{:x}", final_hdr.gas_limit),
                "gasUsed": format!("0x{:x}", final_hdr.gas_used),
                "baseFeePerGas": final_hdr.base_fee_per_gas.map(|f| format!("0x{f:x}")),
                "miner": format!("{:#x}", final_hdr.coinbase),
                "transactions": block_tx_hashes.iter().map(|h| format!("{h:#x}")).collect::<Vec<_>>(),
                "calls": call_results,
            }));
            prev_header = final_hdr;
        }

        Ok(out_blocks)
    }

    // -------------------------------------------------------------------------
    // Transactions, Impersonation & Block Production
    // -------------------------------------------------------------------------

    pub fn send_raw_transaction(&self, raw: &[u8]) -> Result<H256, ForkError> {
        let tx = Transaction::decode_canonical(raw)
            .map_err(|e| ForkError::InvalidParams(format!("invalid raw transaction RLP: {e}")))?;
        let sender = tx
            .sender(self.crypto.as_ref())
            .map_err(|e| ForkError::TxRejected(format!("failed to recover tx sender: {e}")))?;
        let hash = tx.hash(self.crypto.as_ref());
        self.enqueue_and_maybe_mine(PendingTx {
            tx,
            sender,
            hash,
            impersonated: false,
        })
    }

    /// Submit an unsigned transaction (`eth_sendTransaction` or `eth_sendUnsignedTransaction`).
    pub fn send_transaction(
        &self,
        req: GenericTransaction,
        force_unsigned: bool,
    ) -> Result<H256, ForkError> {
        let mut req = req;
        let sender = req.from;
        let dev_acct = if force_unsigned {
            None
        } else {
            self.dev_account_map.get(&sender).cloned()
        };

        let (is_impersonated, chain_id, base_fee, next_nonce, gas_limit_cap) = {
            let g = self
                .inner
                .read()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            let imp = force_unsigned
                || g.world.env.auto_impersonate
                || g.world.env.impersonated_accounts.contains(&sender);
            if dev_acct.is_none() && !imp {
                return Err(ForkError::TxRejected(format!(
                    "sender {sender:#x} is not an unlocked dev account or impersonated (call anvil_impersonateAccount first)"
                )));
            }
            let nonce = if let Some(n) = req.nonce {
                n
            } else {
                let on_state = g
                    .world
                    .state
                    .resolve_account(g.base.as_ref(), sender)?
                    .map(|a| a.nonce)
                    .unwrap_or(0);
                let pending_cnt = g
                    .pending_txs
                    .iter()
                    .filter(|pt| pt.sender == sender)
                    .count() as u64;
                on_state.saturating_add(pending_cnt)
            };
            (
                imp && dev_acct.is_none(),
                req.chain_id.unwrap_or(g.world.env.chain_id),
                g.world
                    .head_header
                    .base_fee_per_gas
                    .unwrap_or(1_000_000_000),
                nonce,
                g.world.env.block_gas_limit,
            )
        };

        req.nonce = Some(next_nonce);
        let gas_limit = if let Some(g) = req.gas {
            g
        } else {
            let est = self.eth_estimate_gas(req.clone(), Some("latest"), None)?;
            est.saturating_add(est / 5).min(gas_limit_cap).max(21_000)
        };

        let max_priority_fee = req
            .max_priority_fee_per_gas
            .unwrap_or(U256::from(1_000_000_000u64));
        let max_fee = req
            .max_fee_per_gas
            .or_else(|| (!req.gas_price.is_zero()).then_some(req.gas_price))
            .unwrap_or(U256::from(base_fee.saturating_mul(2)).saturating_add(max_priority_fee));

        let access_list: AccessList = req
            .access_list
            .into_iter()
            .map(|e| (e.address, e.storage_keys))
            .collect();

        let mut eip1559 = EIP1559Transaction {
            chain_id,
            nonce: next_nonce,
            max_priority_fee_per_gas: max_priority_fee.min(max_fee),
            max_fee_per_gas: max_fee,
            gas_limit,
            to: req.to,
            value: req.value,
            data: req.input,
            access_list,
            signature_y_parity: U256::zero(),
            signature_r: U256::one(),
            signature_s: U256::one(),
            ..Default::default()
        };

        if let Some(acct) = dev_acct {
            let sighash = eip1559_signing_hash(&eip1559);
            let (r, s, y_parity) = acct.sign_prehash(sighash)?;
            eip1559.signature_r = r;
            eip1559.signature_s = s;
            eip1559.signature_y_parity = U256::from(y_parity);
        } else {
            let seq = self.synthetic_tx_nonce.fetch_add(1, Ordering::Relaxed);
            eip1559.signature_r = U256::from_big_endian(&keccak_hash(sender.as_bytes()));
            eip1559.signature_s = U256::from(seq.max(1));
            eip1559.signature_y_parity = U256::zero();
        }
        // Seed `sender_cache` so ALL downstream LEVM tracers (`debug_traceTransaction`,
        // `debug_traceBlock*`) resolve impersonated senders identically to real txs!
        let _ = eip1559.sender_cache.set(sender);

        let tx = Transaction::EIP1559Transaction(eip1559);
        let hash = tx.hash(self.crypto.as_ref());
        self.enqueue_and_maybe_mine(PendingTx {
            tx,
            sender,
            hash,
            impersonated: is_impersonated,
        })
    }

    fn enqueue_and_maybe_mine(&self, pending: PendingTx) -> Result<H256, ForkError> {
        let tx_hash = pending.hash;
        let automine = self
            .inner
            .read()
            .map(|g| g.world.env.automine)
            .unwrap_or(true);

        if automine {
            // Fast atomic automine path: mine directly under ONE write lock and surface any
            // pre-execution validation failure (bad nonce / insufficient funds / fee < baseFee)
            // immediately instead of silently dropping the tx!
            let rec = {
                let mut g = self
                    .inner
                    .write()
                    .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
                let mut batch = std::mem::take(&mut g.pending_txs);
                batch.push(pending);
                let step_interval = g.world.env.block_timestamp_interval;
                let seq = self.synthetic_tx_nonce.fetch_add(1, Ordering::Relaxed);
                mine_one_block_locked(
                    &mut g,
                    batch,
                    step_interval,
                    self.config.compute_state_root,
                    true, // fail closed on validation error!
                    true, // run EIP-4788/2935 system calls
                    seq,
                    &self.crypto,
                )?
            };
            let _ = self.events_tx.send(ForkEvent::PendingTx(tx_hash));
            let _ = self.events_tx.send(ForkEvent::NewHead(Arc::clone(&rec)));
            if self.is_logging_enabled()
                && let Some(r) = rec.receipts.last()
            {
                let status = if r.succeeded { "OK" } else { "REVERT" };
                eprintln!(
                    "    Tx {tx_hash:#x} | Block #{} | Gas: {} | Status: {status}",
                    rec.block.header.number, rec.block.header.gas_used
                );
            }
            return Ok(tx_hash);
        }

        // Manual / interval mining mode: enqueue into mempool.
        {
            let mut g = self
                .inner
                .write()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            if g.pending_txs.len() >= MAX_PENDING_TXS {
                return Err(ForkError::ResourceLimit(format!(
                    "pending transaction pool full (limit {MAX_PENDING_TXS})"
                )));
            }
            g.pending_txs.push(pending);
        }
        let _ = self.events_tx.send(ForkEvent::PendingTx(tx_hash));
        Ok(tx_hash)
    }

    pub fn mine_blocks(
        &self,
        count: u64,
        interval_secs: Option<u64>,
    ) -> Result<Vec<H256>, ForkError> {
        let recs = self.mine_blocks_detailed(count, interval_secs)?;
        Ok(recs.into_iter().map(|r| r.block_hash).collect())
    }

    /// Mine `count` blocks and return full [`ForkBlockRecord`]s (powers `anvil_mineDetailed`).
    pub fn mine_blocks_detailed(
        &self,
        count: u64,
        interval_secs: Option<u64>,
    ) -> Result<Vec<Arc<ForkBlockRecord>>, ForkError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if count > MAX_MINE_BLOCKS {
            return Err(ForkError::ResourceLimit(format!(
                "anvil_mine count {count} exceeds per-request limit {MAX_MINE_BLOCKS}"
            )));
        }
        let mut mined_records = Vec::with_capacity(count.min(1024) as usize);
        let mut emitted_records = Vec::new();
        let run_syscalls = count <= 16;

        {
            let mut g = self
                .inner
                .write()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;

            if (g.world.blocks_by_number.len() as u64).saturating_add(count)
                > MAX_MINED_BLOCKS_HISTORY as u64
            {
                return Err(ForkError::ResourceLimit(format!(
                    "mined fork block history would exceed limit {MAX_MINED_BLOCKS_HISTORY}"
                )));
            }

            for i in 0..count {
                let pending = if i == 0 {
                    std::mem::take(&mut g.pending_txs)
                } else {
                    Vec::new()
                };
                let step_interval = interval_secs.or(g.world.env.block_timestamp_interval);
                let seq = self.synthetic_tx_nonce.fetch_add(1, Ordering::Relaxed);
                let rec = mine_one_block_locked(
                    &mut g,
                    pending,
                    step_interval,
                    self.config.compute_state_root,
                    false,
                    run_syscalls,
                    seq,
                    &self.crypto,
                )?;
                if count <= 64 || i + 1 == count {
                    emitted_records.push(Arc::clone(&rec));
                }
                if count <= 1024 || i + 1 == count {
                    mined_records.push(rec);
                }
            }
        }

        for rec in emitted_records {
            let _ = self.events_tx.send(ForkEvent::NewHead(rec));
        }

        Ok(mined_records)
    }

    // -------------------------------------------------------------------------
    // O(1) Snapshots, Named Branches, Branch Diff & State Dump/Load
    // -------------------------------------------------------------------------

    /// Strictly O(1) (~20 ns) snapshot creation scoped to the currently active branch — all
    /// collections inside `ForkWorldState` are `Arc`-wrapped!
    pub fn snapshot(&self) -> Result<u64, ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        if g.snapshots.len() >= MAX_SNAPSHOTS {
            return Err(ForkError::ResourceLimit(format!(
                "snapshot count exceeds limit {MAX_SNAPSHOTS}"
            )));
        }
        let id = g.next_snapshot_id;
        g.next_snapshot_id = g.next_snapshot_id.saturating_add(1);
        let snap = SnapshotEntry {
            branch: g.active_branch.clone(),
            world: g.world.clone(),
        };
        g.snapshots.insert(id, snap);
        Ok(id)
    }

    /// Strictly O(1) branch-scoped snapshot revert (`evm_revert`).
    ///
    /// Snapshots belong to the branch on which they were created; attempting to revert a snapshot
    /// created on a different branch returns `Ok(false)` without mutating the active branch or
    /// discarding that snapshot.
    pub fn revert(&self, snapshot_id: u64) -> Result<bool, ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        let belongs_to_active = g
            .snapshots
            .get(&snapshot_id)
            .is_some_and(|entry| entry.branch == g.active_branch);
        if !belongs_to_active {
            return Ok(false);
        }
        let Some(snap) = g.snapshots.remove(&snapshot_id) else {
            return Ok(false);
        };
        let active_branch = g.active_branch.clone();
        g.snapshots
            .retain(|&k, entry| entry.branch != active_branch || k < snapshot_id);
        g.world = snap.world.clone();
        if let Some(entry) = g.branches.get_mut(&active_branch) {
            entry.world = snap.world;
        }
        g.pending_txs.clear();
        Ok(true)
    }

    /// **Ethrex Superpower (`ethrex_branchCreate`):** Create a named zero-copy snapshot/branch off
    /// the current active head (or an optional named `from_branch`), inheriting its exact CoW state
    /// overlay, block header/history, and optional EthrexDB `ReadOnlyStateBranch`.
    pub fn branch_create(
        &self,
        name: String,
        from_branch: Option<&str>,
    ) -> Result<Value, ForkError> {
        validate_branch_name(&name)?;
        if let Some(src) = from_branch {
            validate_branch_name(src)?;
        }

        let summary_input = {
            let mut g = self
                .inner
                .write()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            if g.branches.contains_key(&name) {
                return Err(ForkError::InvalidParams(format!(
                    "branch '{name}' already exists"
                )));
            }
            if g.branches.len() >= MAX_BRANCHES {
                return Err(ForkError::ResourceLimit(format!(
                    "branch count exceeds limit {MAX_BRANCHES}"
                )));
            }

            // Persist the active branch's latest tip before reading any source branch.
            let active_name = g.active_branch.clone();
            let active_world = g.world.clone();
            if let Some(entry) = g.branches.get_mut(&active_name) {
                entry.world = active_world;
            }

            let source_name = from_branch.unwrap_or(&active_name).to_string();
            let source_world = g
                .branches
                .get(&source_name)
                .map(|entry| entry.world.clone())
                .ok_or_else(|| {
                    ForkError::NotFound(format!("source branch '{source_name}' does not exist"))
                })?;

            let input = BranchSummaryInput::from_world(
                name.clone(),
                false,
                &source_world,
                Some(source_name.clone()),
            );
            g.branches.insert(
                name.clone(),
                BranchEntry {
                    world: source_world,
                    parent_branch: Some(source_name),
                    pending_txs: Vec::new(),
                },
            );
            input
        };

        let mut summary = summary_input.into_json();
        if let Some(obj) = summary.as_object_mut() {
            obj.insert("branch".to_string(), json!(&name));
        }
        Ok(summary)
    }

    /// Backwards-compatible alias for `ethrex_createBranch`.
    pub fn create_branch(&self, name: String) -> Result<Value, ForkError> {
        self.branch_create(name, None)
    }

    /// **Ethrex Superpower (`ethrex_branchCheckout`):** Atomically switch the active fork head,
    /// state, and branch-local pending transaction pool to `name`, saving the outgoing branch's
    /// latest tip and pending transactions losslessly first.
    pub fn branch_checkout(&self, name: &str) -> Result<Value, ForkError> {
        validate_branch_name(name)?;
        let (active_branch, summary_input) = {
            let mut g = self
                .inner
                .write()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            if name == g.active_branch {
                let active_world = g.world.clone();
                let parent_branch = if let Some(entry) = g.branches.get_mut(name) {
                    entry.world = active_world;
                    entry.parent_branch.clone()
                } else {
                    None
                };
                let input = BranchSummaryInput::from_world(
                    g.active_branch.clone(),
                    true,
                    &g.world,
                    parent_branch,
                );
                (g.active_branch.clone(), input)
            } else {
                if !g.branches.contains_key(name) {
                    return Err(ForkError::NotFound(format!(
                        "branch '{name}' does not exist"
                    )));
                }
                let old_name = g.active_branch.clone();
                let old_world = g.world.clone();
                let old_pending = std::mem::take(&mut g.pending_txs);
                if let Some(old_entry) = g.branches.get_mut(&old_name) {
                    old_entry.world = old_world;
                    old_entry.pending_txs = old_pending;
                }
                let (target_world, target_parent, target_pending) = {
                    let target = g.branches.get_mut(name).ok_or_else(|| {
                        ForkError::NotFound(format!("branch '{name}' does not exist"))
                    })?;
                    (
                        target.world.clone(),
                        target.parent_branch.clone(),
                        std::mem::take(&mut target.pending_txs),
                    )
                };
                g.world = target_world;
                g.active_branch = name.to_string();
                g.pending_txs = target_pending;

                let input = BranchSummaryInput::from_world(
                    g.active_branch.clone(),
                    true,
                    &g.world,
                    target_parent,
                );
                (g.active_branch.clone(), input)
            }
        };

        let mut summary = summary_input.into_json();
        if let Some(obj) = summary.as_object_mut() {
            obj.insert("activeBranch".to_string(), json!(active_branch));
        }
        Ok(summary)
    }

    /// Backwards-compatible alias for `ethrex_switchBranch`.
    pub fn switch_branch(&self, name: &str) -> Result<Value, ForkError> {
        self.branch_checkout(name)
    }

    /// **Ethrex Superpower (`ethrex_branchList`):** List all named branches sorted deterministically
    /// with active status, block metadata, parent provenance, and dirty overlay counts.
    pub fn branch_list(&self) -> Result<Value, ForkError> {
        let inputs: Vec<BranchSummaryInput> = {
            let g = self
                .inner
                .read()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            g.branches
                .iter()
                .map(|(name, entry)| {
                    let active = name == &g.active_branch;
                    let w = if active { &g.world } else { &entry.world };
                    BranchSummaryInput::from_world(
                        name.clone(),
                        active,
                        w,
                        entry.parent_branch.clone(),
                    )
                })
                .collect()
        };
        let items: Vec<Value> = inputs
            .into_iter()
            .map(BranchSummaryInput::into_json)
            .collect();
        Ok(Value::Array(items))
    }

    /// Backwards-compatible alias for `ethrex_listBranches`.
    pub fn list_branches(&self) -> Result<Value, ForkError> {
        self.branch_list()
    }

    /// **Ethrex Superpower (`ethrex_branchDelete`):** Delete a non-active, non-`"main"` branch and
    /// immediately release its overlay `Arc` references and branch-local snapshots.
    pub fn branch_delete(&self, name: &str) -> Result<Value, ForkError> {
        validate_branch_name(name)?;
        if name == DEFAULT_BRANCH_NAME {
            return Err(ForkError::InvalidParams(format!(
                "cannot delete default branch '{DEFAULT_BRANCH_NAME}'"
            )));
        }
        let (remaining, removed_branch, removed_snaps) = {
            let mut g = self
                .inner
                .write()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            if name == g.active_branch {
                return Err(ForkError::InvalidParams(format!(
                    "cannot delete currently active branch '{name}'; checkout another branch first"
                )));
            }
            let Some(removed_branch) = g.branches.remove(name) else {
                return Err(ForkError::NotFound(format!(
                    "branch '{name}' does not exist"
                )));
            };
            let keys_to_remove: Vec<u64> = g
                .snapshots
                .iter()
                .filter_map(|(&k, snap)| (snap.branch == name).then_some(k))
                .collect();
            let mut removed_snaps = Vec::with_capacity(keys_to_remove.len());
            for k in keys_to_remove {
                if let Some(snap) = g.snapshots.remove(&k) {
                    removed_snaps.push(snap);
                }
            }
            (g.branches.len(), removed_branch, removed_snaps)
        };
        // Release branch-owned state/history/snapshots outside the engine write lock.
        drop(removed_snaps);
        drop(removed_branch);
        Ok(json!({
            "deleted": name,
            "remainingBranches": remaining,
        }))
    }

    /// **Ethrex Superpower (`ethrex_branchDiff`):** Compute the exact, bounded, non-mutating state
    /// diff between two branches (`before_branch` -> `after_branch`).
    ///
    /// Defaults:
    /// - `(None, None)` -> `"main"` vs active branch
    /// - `(Some(a), None)` -> `a` vs active branch (e.g. `ethrex_branchDiff("main")`)
    /// - `(None, Some(b))` -> `"main"` vs `b`
    /// - `(Some(a), Some(b))` -> `a` vs `b`
    pub fn branch_diff(
        &self,
        branch_a: Option<&str>,
        branch_b: Option<&str>,
    ) -> Result<Value, ForkError> {
        if let Some(a) = branch_a {
            validate_branch_name(a)?;
        }
        if let Some(b) = branch_b {
            validate_branch_name(b)?;
        }
        let (base, before_name, after_name, sa, na, ha, ra, sb, nb, hb, rb) = {
            let g = self
                .inner
                .read()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            let before_name = branch_a.unwrap_or(DEFAULT_BRANCH_NAME).to_string();
            let after_name = branch_b.unwrap_or(&g.active_branch).to_string();

            let resolve =
                |name: &str| -> Result<(Arc<ForkStateLayer>, u64, H256, H256), ForkError> {
                    if name == g.active_branch {
                        return Ok((
                            Arc::clone(&g.world.state),
                            g.world.head_header.number,
                            g.world.head_hash,
                            g.world.head_header.state_root,
                        ));
                    }
                    let entry = g.branches.get(name).ok_or_else(|| {
                        ForkError::NotFound(format!("branch '{name}' does not exist"))
                    })?;
                    Ok((
                        Arc::clone(&entry.world.state),
                        entry.world.head_header.number,
                        entry.world.head_hash,
                        entry.world.head_header.state_root,
                    ))
                };

            let (sa, na, ha, ra) = resolve(&before_name)?;
            let (sb, nb, hb, rb) = resolve(&after_name)?;
            (
                Arc::clone(&g.base),
                before_name,
                after_name,
                sa,
                na,
                ha,
                ra,
                sb,
                nb,
                hb,
                rb,
            )
        };

        let diff = sa.detailed_diff_against(&sb, base.as_ref())?;
        Ok(json!({
            "beforeBranch": {
                "name": before_name,
                "blockNumber": format!("0x{na:x}"),
                "blockHash": format!("{ha:#x}"),
                "stateRoot": format!("{ra:#x}"),
            },
            "afterBranch": {
                "name": after_name,
                "blockNumber": format!("0x{nb:x}"),
                "blockHash": format!("{hb:#x}"),
                "stateRoot": format!("{rb:#x}"),
            },
            "accountCount": diff.account_count,
            "storageSlotCount": diff.storage_slot_count,
            "truncated": diff.truncated,
            "accounts": diff.accounts,
        }))
    }

    /// **Ethrex Superpower (`ethrex_diffBranch`):** Legacy alias comparing account & storage state
    /// between two named branches in the original `changedAccounts` schema.
    pub fn diff_branches(&self, branch_a: &str, branch_b: &str) -> Result<Value, ForkError> {
        validate_branch_name(branch_a)?;
        validate_branch_name(branch_b)?;
        let (base, sa, na, ra, sb, nb, rb) = {
            let g = self
                .inner
                .read()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            let get_state = |name: &str| -> Result<(Arc<ForkStateLayer>, u64, H256), ForkError> {
                if name == g.active_branch {
                    return Ok((
                        Arc::clone(&g.world.state),
                        g.world.head_header.number,
                        g.world.head_header.state_root,
                    ));
                }
                let entry = g.branches.get(name).ok_or_else(|| {
                    ForkError::NotFound(format!("branch '{name}' does not exist"))
                })?;
                Ok((
                    Arc::clone(&entry.world.state),
                    entry.world.head_header.number,
                    entry.world.head_header.state_root,
                ))
            };
            let (sa, na, ra) = get_state(branch_a)?;
            let (sb, nb, rb) = get_state(branch_b)?;
            (Arc::clone(&g.base), sa, na, ra, sb, nb, rb)
        };
        let diffs = sa.diff_against(&sb, base.as_ref())?;
        Ok(json!({
            "branchA": {"name": branch_a, "blockNumber": format!("0x{na:x}"), "stateRoot": format!("{ra:#x}")},
            "branchB": {"name": branch_b, "blockNumber": format!("0x{nb:x}"), "stateRoot": format!("{rb:#x}")},
            "changedAccounts": diffs,
        }))
    }

    pub fn dump_state(&self) -> Result<Bytes, ForkError> {
        let g = self
            .inner
            .read()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.dump_state_gz()
    }

    pub fn load_state(&self, data: &[u8]) -> Result<bool, ForkError> {
        let next_overlay = self
            .overlay_bytes_used
            .load(Ordering::Relaxed)
            .saturating_add(data.len());
        if next_overlay > self.config.security.max_overlay_bytes {
            return Err(ForkError::ResourceLimit(format!(
                "in-memory state overlay budget ({} bytes) exceeded",
                self.config.security.max_overlay_bytes
            )));
        }
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.load_state_gz(data)?;
        self.overlay_bytes_used
            .fetch_add(data.len(), Ordering::Relaxed);
        Ok(true)
    }

    // -------------------------------------------------------------------------
    // Cheatcodes: Account & Environment Overrides
    // -------------------------------------------------------------------------

    pub fn set_balance(&self, address: Address, balance: U256) -> Result<(), ForkError> {
        self.apply_cheatcode_account_edit(address, |info, _| {
            info.balance = balance;
        })
    }

    pub fn set_nonce(&self, address: Address, nonce: u64) -> Result<(), ForkError> {
        self.apply_cheatcode_account_edit(address, |info, _| {
            info.nonce = nonce;
        })
    }

    pub fn set_code(&self, address: Address, bytecode: Bytes) -> Result<(), ForkError> {
        if bytecode.len() > MAX_SET_CODE_BYTES {
            return Err(ForkError::ResourceLimit(format!(
                "anvil_setCode bytecode length {} exceeds limit {MAX_SET_CODE_BYTES}",
                bytecode.len()
            )));
        }
        let next_overlay = self
            .overlay_bytes_used
            .load(Ordering::Relaxed)
            .saturating_add(bytecode.len());
        if next_overlay > self.config.security.max_overlay_bytes {
            return Err(ForkError::ResourceLimit(format!(
                "in-memory state overlay budget ({} bytes) exceeded",
                self.config.security.max_overlay_bytes
            )));
        }
        self.overlay_bytes_used
            .fetch_add(bytecode.len(), Ordering::Relaxed);
        let hash = if bytecode.is_empty() {
            *EMPTY_KECCAK_HASH
        } else {
            H256(keccak_hash(&bytecode))
        };
        let code_obj = if bytecode.is_empty() {
            None
        } else {
            Some(Code::from_bytecode_unchecked(bytecode, hash))
        };
        self.apply_cheatcode_account_edit(address, |info, update| {
            info.code_hash = hash;
            update.code = code_obj.clone();
        })
    }

    pub fn set_storage_at(
        &self,
        address: Address,
        slot: H256,
        value: U256,
    ) -> Result<(), ForkError> {
        self.apply_cheatcode_account_edit(address, |_info, update| {
            update.added_storage.insert(slot, value);
        })
    }

    fn apply_cheatcode_account_edit<F>(
        &self,
        address: Address,
        mut edit: F,
    ) -> Result<(), ForkError>
    where
        F: FnMut(&mut AccountInfo, &mut AccountUpdate),
    {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        let existing = g.world.state.resolve_account(g.base.as_ref(), address)?;
        let mut info = existing
            .map(|a| AccountInfo {
                code_hash: a.code_hash,
                balance: a.balance,
                nonce: a.nonce,
            })
            .unwrap_or_default();
        let mut update = AccountUpdate::new(address);
        edit(&mut info, &mut update);
        update.info = Some(info);

        let updates = vec![update];

        #[cfg(feature = "ethrexdb")]
        let next_branch = if self.config.compute_state_root
            && let Some(ref br) = g.world.state.ethrexdb_branch
        {
            let seq = self.synthetic_tx_nonce.fetch_add(1, Ordering::Relaxed);
            // Guarantee monotonic height >= parent branch height while assigning a unique label.
            let next_h = br.block().number.max(g.world.head_header.number + 1);
            let mut seed = [0u8; 16];
            seed[..8].copy_from_slice(&next_h.to_be_bytes());
            seed[8..].copy_from_slice(&seq.to_be_bytes());
            let lbl = H256(keccak_hash(seed));
            match crate::state::apply_updates_to_ethrexdb_branch(br, next_h, lbl, &updates) {
                Ok(b) => Some(b),
                Err(e) => {
                    warn!(error = %e, "ethrexdb StateBranch::apply failed during cheatcode edit");
                    None
                }
            }
        } else {
            None
        };

        g.world.state = g.world.state.with_updates(
            updates,
            #[cfg(feature = "ethrexdb")]
            next_branch,
        );

        #[cfg(feature = "ethrexdb")]
        if let Some(ref br) = g.world.state.ethrexdb_branch {
            g.world.head_header.state_root = H256(br.state_root().0);
        }
        Ok(())
    }

    pub fn impersonate_account(&self, address: Address, enabled: bool) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        if enabled {
            if !g.world.env.impersonated_accounts.contains(&address)
                && g.world.env.impersonated_accounts.len() >= MAX_IMPERSONATED_ACCOUNTS
            {
                return Err(ForkError::ResourceLimit(format!(
                    "impersonated account count exceeds limit {MAX_IMPERSONATED_ACCOUNTS}"
                )));
            }
            g.world.env.impersonated_accounts.insert(address);
        } else {
            g.world.env.impersonated_accounts.remove(&address);
        }
        Ok(())
    }

    pub fn set_auto_impersonate(&self, enabled: bool) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.auto_impersonate = enabled;
        Ok(())
    }

    pub fn set_automine(&self, enabled: bool) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.automine = enabled;
        Ok(())
    }

    pub fn get_automine(&self) -> bool {
        self.inner
            .read()
            .map(|g| g.world.env.automine)
            .unwrap_or(true)
    }

    pub fn set_interval_mining(&self, secs: u64) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.interval_mining_secs = if secs == 0 { None } else { Some(secs) };
        if secs > 0 {
            g.world.env.automine = false;
        }
        Ok(())
    }

    pub fn interval_mining_secs(&self) -> Option<u64> {
        self.inner.read().ok().and_then(|g| g.interval_mining_secs)
    }

    pub fn increase_time(&self, delta_secs: i64) -> Result<i64, ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.timestamp_offset_secs =
            g.world.env.timestamp_offset_secs.saturating_add(delta_secs);
        Ok(g.world.env.timestamp_offset_secs)
    }

    pub fn set_next_block_timestamp(&self, ts: u64) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.next_block_timestamp = Some(ts);
        Ok(())
    }

    pub fn set_time(&self, ts: u64) -> Result<i64, ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        let prev = g.world.head_header.timestamp;
        g.world.env.next_block_timestamp = Some(ts);
        let delta = i128::from(ts)
            .saturating_sub(i128::from(prev))
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX));
        Ok(delta as i64)
    }

    pub fn set_block_timestamp_interval(&self, interval: Option<u64>) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.block_timestamp_interval = interval;
        Ok(())
    }

    pub fn set_next_block_base_fee(&self, fee: u64) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.next_block_base_fee = Some(fee);
        Ok(())
    }

    pub fn set_block_gas_limit(&self, limit: u64) -> Result<(), ForkError> {
        if limit == 0 || limit > MAX_SIMULATION_GAS {
            return Err(ForkError::ResourceLimit(format!(
                "block gas limit {limit} out of allowed range 1..={MAX_SIMULATION_GAS}"
            )));
        }
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.block_gas_limit = limit;
        Ok(())
    }

    pub fn set_coinbase(&self, coinbase: Address) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.coinbase = coinbase;
        Ok(())
    }

    pub fn set_prev_randao(&self, randao: H256) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.prev_randao = randao;
        Ok(())
    }

    pub fn set_chain_id(&self, chain_id: u64) -> Result<(), ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        g.world.env.chain_id = chain_id;
        Ok(())
    }

    pub fn reset(
        &self,
        new_fork_url: Option<String>,
        new_fork_block: Option<u64>,
    ) -> Result<(), ForkError> {
        let pinned_dns = if let Some(ref url) = new_fork_url {
            self.config.security.validate_reset_fork_url(url)?.1
        } else {
            None
        };
        let mut next_cfg = self.config.clone();
        if new_fork_url.is_some() {
            next_cfg.fork_url = new_fork_url;
            next_cfg.datadir = None;
        }
        if new_fork_block.is_some() {
            next_cfg.fork_block_number = new_fork_block;
        }
        let new_base = build_base_state(&next_cfg, &self.dev_accounts, pinned_dns.as_ref())?;
        let new_world = initialize_fork_world(&next_cfg, &new_base, &self.dev_accounts)?;

        let old_base = {
            let mut g = self
                .inner
                .write()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            let prev = std::mem::replace(&mut g.base, new_base);
            g.world = new_world.clone();
            g.active_branch = DEFAULT_BRANCH_NAME.to_string();
            g.branches.clear();
            g.branches.insert(
                DEFAULT_BRANCH_NAME.to_string(),
                BranchEntry {
                    world: new_world,
                    parent_branch: None,
                    pending_txs: Vec::new(),
                },
            );
            g.snapshots.clear();
            g.pending_txs.clear();
            g.interval_mining_secs = next_cfg.block_time_secs;
            self.overlay_bytes_used.store(0, Ordering::Relaxed);
            prev
        };
        // Drop the previous base backend strictly outside the engine write lock (e.g. RPC disk cache flush).
        drop(old_base);
        Ok(())
    }

    pub fn drop_transaction(&self, hash: H256) -> Option<H256> {
        let mut g = self.inner.write().ok()?;
        let pos = g.pending_txs.iter().position(|t| t.hash == hash)?;
        g.pending_txs.remove(pos);
        Some(hash)
    }

    pub fn remove_pool_transactions(&self, sender: Address) {
        if let Ok(mut g) = self.inner.write() {
            g.pending_txs.retain(|t| t.sender != sender);
        }
    }

    pub fn drop_all_transactions(&self) {
        if let Ok(mut g) = self.inner.write() {
            g.pending_txs.clear();
        }
    }

    pub fn txpool_status(&self) -> Value {
        let pending = self.inner.read().map(|g| g.pending_txs.len()).unwrap_or(0);
        json!({
            "pending": format!("0x{pending:x}"),
            "queued": "0x0",
        })
    }

    pub fn txpool_content(&self) -> Value {
        let Ok(g) = self.inner.read() else {
            return json!({"pending": {}, "queued": {}});
        };
        let mut by_sender: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        for pt in &g.pending_txs {
            let s_key = format!("{:#x}", pt.sender);
            let n_key = pt.tx.nonce().to_string();
            by_sender.entry(s_key).or_default().insert(
                n_key,
                json!({
                    "hash": format!("{:#x}", pt.hash),
                    "from": format!("{:#x}", pt.sender),
                    "nonce": format!("0x{:x}", pt.tx.nonce()),
                    "gas": format!("0x{:x}", pt.tx.gas_limit()),
                    "value": format!("{:#x}", pt.tx.value()),
                    "blockTimestamp": Value::Null,
                }),
            );
        }
        json!({ "pending": by_sender, "queued": {} })
    }

    // -------------------------------------------------------------------------
    // Logs (both pre-fork historical blocks AND mined fork blocks!) & Filters
    // -------------------------------------------------------------------------

    pub fn get_logs(
        &self,
        from_block: Option<u64>,
        to_block: Option<u64>,
        addresses: &[Address],
        topics: &[Option<Vec<H256>>],
    ) -> Result<Vec<Value>, ForkError> {
        let (base, blocks_by_number, head, base_num) = {
            let g = self
                .inner
                .read()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            (
                Arc::clone(&g.base),
                Arc::clone(&g.world.blocks_by_number),
                g.world.head_header.number,
                g.base.base_header().number,
            )
        };
        let from = from_block.unwrap_or(head);
        let to = to_block.unwrap_or(head).min(head);
        if from > to {
            return Ok(Vec::new());
        }
        if to.saturating_sub(from) > 10_000 {
            return Err(ForkError::ResourceLimit(
                "eth_getLogs range exceeds 10,000 blocks".into(),
            ));
        }

        let mut results = Vec::new();

        // 1. Pre-fork historical blocks (from LocalStoreBase receipts, completely lock-free!)
        if from <= base_num {
            let hist_to = to.min(base_num);
            for bnum in from..=hist_to {
                if let Some(block) = base.get_block_by_number(bnum)? {
                    let bhash = block.header.hash();
                    if let Some(receipts) = base.get_receipts_by_block_hash(bhash)? {
                        let mut log_index: u64 = 0;
                        for (tx_idx, receipt) in receipts.iter().enumerate() {
                            let tx_hash = block
                                .body
                                .transactions
                                .get(tx_idx)
                                .map(|tx| tx.hash(self.crypto.as_ref()))
                                .unwrap_or_default();
                            for log in &receipt.logs {
                                if log_matches(log, addresses, topics) {
                                    results.push(format_rpc_log(
                                        log,
                                        bnum,
                                        bhash,
                                        tx_hash,
                                        tx_idx as u64,
                                        log_index,
                                    ));
                                }
                                log_index += 1;
                            }
                        }
                    }
                }
            }
        }

        // 2. Post-fork mined blocks
        let post_from = from.max(base_num.saturating_add(1));
        if post_from <= to {
            for (&bnum, rec) in blocks_by_number.range(post_from..=to) {
                let mut log_index: u64 = 0;
                for (tx_idx, receipt) in rec.receipts.iter().enumerate() {
                    let tx_hash = rec.tx_hashes.get(tx_idx).copied().unwrap_or_default();
                    for log in &receipt.logs {
                        if log_matches(log, addresses, topics) {
                            results.push(format_rpc_log(
                                log,
                                bnum,
                                rec.block_hash,
                                tx_hash,
                                tx_idx as u64,
                                log_index,
                            ));
                        }
                        log_index += 1;
                    }
                }
            }
        }
        Ok(results)
    }

    pub fn install_filter(&self, filter: ForkFilter) -> Result<u64, ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        if g.filters.len() >= MAX_FILTERS {
            return Err(ForkError::ResourceLimit(format!(
                "active filter count exceeds limit {MAX_FILTERS}"
            )));
        }
        let id = g.next_filter_id;
        g.next_filter_id = g.next_filter_id.saturating_add(1);
        g.filters.insert(id, filter);
        Ok(id)
    }

    pub fn uninstall_filter(&self, id: u64) -> bool {
        self.inner
            .write()
            .ok()
            .and_then(|mut g| g.filters.remove(&id))
            .is_some()
    }

    pub fn poll_filter_changes(&self, id: u64) -> Result<Vec<Value>, ForkError> {
        let mut g = self
            .inner
            .write()
            .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
        let head = g.world.head_header.number;
        let EngineMutable {
            world,
            pending_txs,
            filters,
            ..
        } = &mut *g;
        let Some(filter) = filters.get_mut(&id) else {
            return Err(ForkError::NotFound(format!("filter 0x{id:x} not found")));
        };
        match filter {
            ForkFilter::Blocks { last_polled_block } => {
                let start = last_polled_block.saturating_add(1);
                let out: Vec<Value> = world
                    .blocks_by_number
                    .range(start..=head)
                    .map(|(_, rec)| json!(format!("{:#x}", rec.block_hash)))
                    .collect();
                *last_polled_block = head;
                Ok(out)
            }
            ForkFilter::PendingTxs { seen } => {
                let mut out = Vec::new();
                for pt in pending_txs.iter() {
                    if !seen.contains(&pt.hash) {
                        seen.push(pt.hash);
                        out.push(json!(format!("{:#x}", pt.hash)));
                    }
                }
                Ok(out)
            }
            ForkFilter::Logs {
                addresses,
                topics,
                last_polled_block,
                ..
            } => {
                let start = last_polled_block.saturating_add(1);
                let mut out = Vec::new();
                for (&bnum, rec) in world.blocks_by_number.range(start..=head) {
                    let mut log_index: u64 = 0;
                    for (tx_idx, receipt) in rec.receipts.iter().enumerate() {
                        let tx_hash = rec.tx_hashes.get(tx_idx).copied().unwrap_or_default();
                        for log in &receipt.logs {
                            if log_matches(log, addresses, topics) {
                                out.push(format_rpc_log(
                                    log,
                                    bnum,
                                    rec.block_hash,
                                    tx_hash,
                                    tx_idx as u64,
                                    log_index,
                                ));
                            }
                            log_index += 1;
                        }
                    }
                }
                *last_polled_block = head;
                Ok(out)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Tracing (`debug_traceCall`, `debug_traceTransaction`, `debug_traceBlock*`)
    // & Execution Witness (`debug_executionWitness`)
    // -------------------------------------------------------------------------

    pub fn trace_call(
        &self,
        mut tx: GenericTransaction,
        block_tag: Option<&str>,
        tracer: &str,
        only_top_call: bool,
        with_log: bool,
        diff_mode: bool,
    ) -> Result<Value, ForkError> {
        let (state, header, base, chain_cfg, mined_hashes) = self.resolve_state_at(block_tag)?;
        tx.gas = Some(validate_simulation_gas(tx.gas, header.gas_limit)?);
        let vm_db = ForkVmDb::new(base, state, chain_cfg, mined_hashes);
        let mut evm = Evm::new_for_l1_pooled(vm_db, Arc::clone(&self.crypto));

        match tracer {
            "callTracer" => {
                let trace: CallTrace = evm
                    .trace_call_calls(&header, &tx, only_top_call, with_log, 0)
                    .map_err(|e| ForkError::Vm(e.to_string()))?;
                match trace.into_iter().next() {
                    Some(top) => {
                        serde_json::to_value(top).map_err(|e| ForkError::Internal(e.to_string()))
                    }
                    None => Ok(Value::Null),
                }
            }
            "prestateTracer" => {
                let trace: PrestateResult = evm
                    .trace_call_prestate(&header, &tx, diff_mode, false)
                    .map_err(|e| ForkError::Vm(e.to_string()))?;
                format_prestate_result(trace)
            }
            _ => {
                let trace: OpcodeTraceResult = evm
                    .trace_call_opcodes(&header, &tx, OpcodeTracerConfig::default())
                    .map_err(|e| ForkError::Vm(e.to_string()))?;
                Ok(format_opcode_trace_result(&trace))
            }
        }
    }

    pub fn trace_transaction(
        &self,
        tx_hash: H256,
        tracer: &str,
        only_top_call: bool,
        with_log: bool,
        diff_mode: bool,
    ) -> Result<Value, ForkError> {
        let (rec, tx_index, base, chain_cfg, mined_hashes) = {
            let g = self
                .inner
                .read()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            let loc = g
                .world
                .tx_index
                .get(&tx_hash)
                .ok_or_else(|| ForkError::NotFound(format!("tx {tx_hash:#x} not found")))?
                .clone();
            let rec = g
                .world
                .blocks_by_number
                .get(&loc.block_number)
                .ok_or_else(|| {
                    ForkError::NotFound(format!("block {} not found", loc.block_number))
                })?
                .clone();
            let mut chain_cfg = g.base.chain_config();
            chain_cfg.chain_id = g.world.env.chain_id;
            (
                rec,
                loc.tx_index,
                Arc::clone(&g.base),
                chain_cfg,
                Arc::clone(&g.world.mined_block_hashes),
            )
        };

        // Start from exact `rec.pre_state` (includes any cheatcodes applied right before the block!)
        let vm_db = ForkVmDb::new(base, Arc::clone(&rec.pre_state), chain_cfg, mined_hashes);
        let mut evm = Evm::new_for_l1_pooled(vm_db, Arc::clone(&self.crypto));
        let _ = evm.apply_system_calls(&rec.block.header);

        // Replay preceding transactions using exact stored `rec.senders[i]` (works for impersonated txs!).
        let mut cum_gas = 0u64;
        for (i, prev_tx) in rec
            .block
            .body
            .transactions
            .iter()
            .take(tx_index)
            .enumerate()
        {
            let sender = rec.senders.get(i).copied().unwrap_or_default();
            let _ = evm.execute_tx(prev_tx, &rec.block.header, &mut cum_gas, sender);
        }

        match tracer {
            "callTracer" => {
                let log_base: u64 = rec
                    .receipts
                    .iter()
                    .take(tx_index)
                    .map(|r| r.logs.len() as u64)
                    .sum();
                let trace = evm
                    .trace_tx_calls(&rec.block, tx_index, only_top_call, with_log, log_base)
                    .map_err(|e| ForkError::Vm(e.to_string()))?;
                match trace.into_iter().next() {
                    Some(top) => {
                        serde_json::to_value(top).map_err(|e| ForkError::Internal(e.to_string()))
                    }
                    None => Ok(Value::Null),
                }
            }
            "prestateTracer" => {
                let trace = evm
                    .trace_tx_prestate(&rec.block, tx_index, diff_mode, false)
                    .map_err(|e| ForkError::Vm(e.to_string()))?;
                format_prestate_result(trace)
            }
            _ => {
                let trace = evm
                    .trace_tx_opcodes(&rec.block, tx_index, OpcodeTracerConfig::default())
                    .map_err(|e| ForkError::Vm(e.to_string()))?;
                Ok(format_opcode_trace_result(&trace))
            }
        }
    }

    pub fn trace_block(
        &self,
        block_tag: &str,
        tracer: &str,
        only_top_call: bool,
        with_log: bool,
        diff_mode: bool,
    ) -> Result<Vec<Value>, ForkError> {
        let Some(rec) = self.get_block_record(block_tag)? else {
            return Err(ForkError::NotFound(format!(
                "mined fork block '{block_tag}' not found"
            )));
        };
        let (base, chain_cfg, mined_hashes) = {
            let g = self
                .inner
                .read()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            let mut chain_cfg = g.base.chain_config();
            chain_cfg.chain_id = g.world.env.chain_id;
            (
                Arc::clone(&g.base),
                chain_cfg,
                Arc::clone(&g.world.mined_block_hashes),
            )
        };

        let vm_db = ForkVmDb::new(base, Arc::clone(&rec.pre_state), chain_cfg, mined_hashes);
        let mut evm = Evm::new_for_l1_pooled(vm_db, Arc::clone(&self.crypto));
        let _ = evm.apply_system_calls(&rec.block.header);

        let mut results = Vec::with_capacity(rec.block.body.transactions.len());
        let mut log_index_base: u64 = 0;
        for (i, tx_hash) in rec.tx_hashes.iter().enumerate() {
            let trace_val = match tracer {
                "callTracer" => {
                    let t = evm
                        .trace_tx_calls(&rec.block, i, only_top_call, with_log, log_index_base)
                        .map_err(|e| ForkError::Vm(e.to_string()))?;
                    match t.into_iter().next() {
                        Some(top) => serde_json::to_value(top)
                            .map_err(|e| ForkError::Internal(e.to_string()))?,
                        None => Value::Null,
                    }
                }
                "prestateTracer" => {
                    let t = evm
                        .trace_tx_prestate(&rec.block, i, diff_mode, false)
                        .map_err(|e| ForkError::Vm(e.to_string()))?;
                    format_prestate_result(t)?
                }
                _ => {
                    let t = evm
                        .trace_tx_opcodes(&rec.block, i, OpcodeTracerConfig::default())
                        .map_err(|e| ForkError::Vm(e.to_string()))?;
                    format_opcode_trace_result(&t)
                }
            };
            if let Some(rcpt) = rec.receipts.get(i) {
                log_index_base = log_index_base.saturating_add(rcpt.logs.len() as u64);
            }
            results.push(json!({
                "txHash": format!("{tx_hash:#x}"),
                "result": trace_val,
            }));
        }
        Ok(results)
    }

    /// **Ethrex Superpower (`debug_executionWitness`):** Generate a self-contained stateless
    /// execution witness (pre-state accounts, storage slots, bytecodes, ancestor block hashes, and
    /// real EthrexDB MPT proofs when backed by EthrexDB!) for any mined fork block!
    pub fn execution_witness(&self, block_tag: &str) -> Result<Value, ForkError> {
        let Some(rec) = self.get_block_record(block_tag)? else {
            return Err(ForkError::NotFound(format!(
                "mined fork block '{block_tag}' not found for execution witness"
            )));
        };
        let (base, chain_cfg, mined_hashes) = {
            let g = self
                .inner
                .read()
                .map_err(|_| ForkError::Internal("engine lock poisoned".into()))?;
            let mut chain_cfg = g.base.chain_config();
            chain_cfg.chain_id = g.world.env.chain_id;
            (
                Arc::clone(&g.base),
                chain_cfg,
                Arc::clone(&g.world.mined_block_hashes),
            )
        };

        let vm_db = ForkVmDb::new(
            Arc::clone(&base),
            Arc::clone(&rec.pre_state),
            chain_cfg,
            mined_hashes,
        );
        let witness_db = RecordingWitnessVmDb::new(vm_db);
        let mut evm = Evm::new_for_l1_pooled(witness_db.clone(), Arc::clone(&self.crypto));
        let _ = evm.apply_system_calls(&rec.block.header);
        let mut cum_gas = 0u64;
        for (i, tx) in rec.block.body.transactions.iter().enumerate() {
            let sender = rec.senders.get(i).copied().unwrap_or_default();
            let _ = evm.execute_tx(tx, &rec.block.header, &mut cum_gas, sender);
        }

        let accounts_map = witness_db
            .accounts
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let slots_map = witness_db
            .slots
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let codes_map = witness_db
            .codes
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let bhashes_map = witness_db
            .block_hashes
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        // Collect real MPT proof nodes when pre_state has an EthrexDB StateBranch!
        #[cfg_attr(not(feature = "ethrexdb"), allow(unused_mut))]
        let mut mpt_state_nodes: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        #[cfg(feature = "ethrexdb")]
        if let Some(ref br) = rec.pre_state.ethrexdb_branch {
            use ethrex_storage::ethrexdb::{AccountHash, H256 as DbH256, SlotHash};
            for &addr in accounts_map.keys() {
                let addr_slots: Vec<SlotHash> = slots_map
                    .keys()
                    .filter(|(a, _)| *a == addr)
                    .map(|(_, s)| SlotHash(DbH256(keccak_hash(s.as_bytes()))))
                    .collect();
                let acct_h = AccountHash(DbH256(keccak_hash(addr.as_bytes())));
                if let Ok(proof) = br.get_proof_v6(acct_h, &addr_slots) {
                    for n in proof.account_proof {
                        mpt_state_nodes.insert(format!("0x{}", hex::encode(&n)));
                    }
                    for sp in proof.storage_proofs {
                        for n in sp.proof {
                            mpt_state_nodes.insert(format!("0x{}", hex::encode(&n)));
                        }
                    }
                }
            }
        }

        let codes_json: Vec<String> = codes_map
            .values()
            .map(|b| format!("0x{}", hex::encode(b)))
            .collect();
        let keys_json: Vec<String> = accounts_map
            .keys()
            .map(|a| format!("{a:#x}"))
            .chain(slots_map.keys().map(|(a, s)| format!("{a:#x}:{s:#x}")))
            .collect();
        let mut headers_json: Vec<String> = vec![format!(
            "0x{}",
            hex::encode(ethrex_rlp::encode::RLPEncode::encode_to_vec(
                &rec.block.header
            ))
        )];
        for n in bhashes_map.keys() {
            if let Ok(Some(anc)) = self.get_block_record(&format!("0x{n:x}")) {
                headers_json.push(format!(
                    "0x{}",
                    hex::encode(ethrex_rlp::encode::RLPEncode::encode_to_vec(
                        &anc.block.header
                    ))
                ));
            }
        }

        Ok(json!({
            "blockNumber": format!("0x{:x}", rec.block.header.number),
            "blockHash": format!("{:#x}", rec.block_hash),
            "parentHash": format!("{:#x}", rec.block.header.parent_hash),
            "stateRoot": format!("{:#x}", rec.block.header.state_root),
            "state": mpt_state_nodes.into_iter().collect::<Vec<_>>(),
            "codes": codes_json,
            "keys": keys_json,
            "headers": headers_json,
            "touchedAccounts": accounts_map.len(),
            "touchedSlots": slots_map.len(),
        }))
    }

    // -------------------------------------------------------------------------
    // Ethrex Exclusive Superpowers: dealERC20, profileCall, simulateBranches
    // -------------------------------------------------------------------------

    pub fn deal_erc20(
        &self,
        token: Address,
        recipient: Address,
        amount: U256,
    ) -> Result<Value, ForkError> {
        let mut calldata = Vec::with_capacity(36);
        calldata.extend_from_slice(&[0x70, 0xa0, 0x82, 0x31]);
        calldata.extend_from_slice(&[0u8; 12]);
        calldata.extend_from_slice(recipient.as_bytes());
        let calldata_bytes = Bytes::from(calldata);

        let (state, header, base, chain_cfg, mined_hashes) =
            self.resolve_state_at(Some("latest"))?;
        let vm_db = ForkVmDb::new(
            Arc::clone(&base),
            Arc::clone(&state),
            chain_cfg,
            Arc::clone(&mined_hashes),
        );
        let recorder = RecordingVmDb::new(vm_db);

        let balance_of_tx = GenericTransaction {
            to: TxKind::Call(token),
            input: calldata_bytes,
            gas: Some(1_000_000),
            ..Default::default()
        };

        let mut evm = Evm::new_for_l1_pooled(recorder.clone(), Arc::clone(&self.crypto));
        let res = evm
            .simulate_tx_from_generic(&balance_of_tx, &header, ExecutionGasCap::Lifted)
            .map_err(|e| ForkError::Vm(format!("balanceOf probe failed: {e}")))?;
        let ExecutionResult::Success { output, .. } = res else {
            return Err(ForkError::TxRejected(format!(
                "token {token:#x} reverted on balanceOf({recipient:#x})"
            )));
        };
        if output.len() < 32 {
            return Err(ForkError::TxRejected(format!(
                "token {token:#x} balanceOf returned {} bytes (expected 32)",
                output.len()
            )));
        }
        let prev_balance = U256::from_big_endian(&output[..32]);

        let recorded_reads = recorder.reads.lock().map(|g| g.clone()).unwrap_or_default();

        let mut candidates: Vec<(Address, H256)> = Vec::new();
        for (addr, slot, _) in recorded_reads {
            if !candidates.contains(&(addr, slot)) {
                candidates.push((addr, slot));
            }
        }

        // Use a distinct non-equal sentinel probe FIRST so dealing `amount == prev_balance`
        // (e.g. dealing 0 to a 0-balance address) can NEVER falsely match and corrupt a proxy/config slot!
        let sentinel = amount ^ U256::from(0x0013_37ca_febe_ef42u64);
        let sentinel = if sentinel == prev_balance || sentinel == amount {
            prev_balance.overflowing_add(U256::from(0x9e37_79b9u64)).0
        } else {
            sentinel
        };

        let mut winner: Option<(Address, H256)> = None;
        for (cand_addr, cand_slot) in candidates {
            let probe_slot = |probe_val: U256| -> bool {
                let mut ov_map = BTreeMap::new();
                let mut slot_diff = BTreeMap::new();
                slot_diff.insert(cand_slot, probe_val);
                ov_map.insert(
                    cand_addr,
                    StateOverride {
                        storage_mode: ethrex_blockchain::vm::StorageMode::Diff(slot_diff),
                        ..Default::default()
                    },
                );
                matches!(
                    self.eth_call(balance_of_tx.clone(), Some("latest"), Some(ov_map)),
                    Ok(out) if out.len() >= 32 && U256::from_big_endian(&out[..32]) == probe_val
                )
            };
            if probe_slot(sentinel) && probe_slot(amount) {
                winner = Some((cand_addr, cand_slot));
                break;
            }
        }

        let Some((storage_contract, slot)) = winner else {
            return Err(ForkError::NotFound(format!(
                "could not automatically locate ERC-20 balance storage slot on {token:#x} for {recipient:#x}"
            )));
        };

        self.set_storage_at(storage_contract, slot, amount)?;

        Ok(json!({
            "token": format!("{token:#x}"),
            "storageContract": format!("{storage_contract:#x}"),
            "recipient": format!("{recipient:#x}"),
            "slot": format!("{slot:#x}"),
            "previousBalance": format!("{prev_balance:#x}"),
            "newBalance": format!("{amount:#x}"),
        }))
    }

    pub fn profile_call(
        &self,
        mut tx: GenericTransaction,
        block_tag: Option<&str>,
    ) -> Result<ProfileReport, ForkError> {
        let (state, header, base, chain_cfg, mined_hashes) = self.resolve_state_at(block_tag)?;
        tx.gas = Some(validate_simulation_gas(tx.gas, header.gas_limit)?);

        let vm_db = ForkVmDb::new(
            Arc::clone(&base),
            Arc::clone(&state),
            chain_cfg,
            Arc::clone(&mined_hashes),
        );
        let recorder = RecordingVmDb::new(vm_db);
        let mut evm = Evm::new_for_l1_pooled(recorder.clone(), Arc::clone(&self.crypto));
        evm.enable_bal_recording();
        evm.set_bal_index(1);

        let t0 = Instant::now();
        let exec_res = evm
            .simulate_tx_from_generic(&tx, &header, ExecutionGasCap::Lifted)
            .map_err(|e| ForkError::Vm(e.to_string()))?;
        let elapsed = t0.elapsed();
        let bal = evm.take_bal();

        let (success, gas_used) = match exec_res {
            ExecutionResult::Success { gas_used, .. } => (true, gas_used),
            ExecutionResult::Revert { gas_used, .. } => (false, gas_used),
            ExecutionResult::Halt { gas_used, .. } => (false, gas_used),
        };

        let vm_db_op = ForkVmDb::new(
            Arc::clone(&base),
            Arc::clone(&state),
            chain_cfg,
            Arc::clone(&mined_hashes),
        );
        let mut evm_op = Evm::new_for_l1_pooled(vm_db_op, Arc::clone(&self.crypto));
        let op_trace = evm_op
            .trace_call_opcodes(
                &header,
                &tx,
                OpcodeTracerConfig {
                    disable_stack: true,
                    enable_memory: false,
                    disable_storage: true,
                    ..Default::default()
                },
            )
            .map_err(|e| ForkError::Vm(e.to_string()))?;

        let mut op_counts: HashMap<String, (u64, u64)> = HashMap::new();
        for step in &op_trace.steps {
            let name = ethrex_common::tracing::opcode_name(step.op)
                .map(str::to_string)
                .unwrap_or_else(|| format!("0x{:02x}", step.op));
            let entry = op_counts.entry(name).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(step.gas_cost);
        }
        let mut opcode_summary: Vec<OpcodeStat> = op_counts
            .into_iter()
            .map(|(opcode, (count, total_gas))| OpcodeStat {
                opcode,
                count,
                total_gas,
            })
            .collect();
        opcode_summary.sort_by_key(|a| std::cmp::Reverse(a.total_gas));

        let vm_db_call = ForkVmDb::new(base, state, chain_cfg, mined_hashes);
        let mut evm_call = Evm::new_for_l1_pooled(vm_db_call, Arc::clone(&self.crypto));
        let call_trace = evm_call
            .trace_call_calls(&header, &tx, false, true, 0)
            .map_err(|e| ForkError::Vm(e.to_string()))?;
        let call_trace_json =
            serde_json::to_value(&call_trace).map_err(|e| ForkError::Internal(e.to_string()))?;

        let mut folded = Vec::new();
        collect_folded_stacks(&call_trace_json, "", &mut folded);

        let reads = recorder.reads.lock().map(|g| g.clone()).unwrap_or_default();
        let acct_reads = recorder
            .account_reads
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mut seen_slots = std::collections::HashSet::new();
        let mut cold_slots = Vec::new();
        for (addr, slot, _) in &reads {
            if seen_slots.insert((*addr, *slot)) && cold_slots.len() < 128 {
                cold_slots.push(format!("{addr:#x}:{slot:#x}"));
            }
        }
        let unique_accounts: std::collections::HashSet<Address> = acct_reads.into_iter().collect();

        let wall_us = elapsed.as_micros().max(1) as u64;
        let mgas_per_sec = (gas_used as f64) / (wall_us as f64);

        Ok(ProfileReport {
            success,
            gas_used,
            wall_time_us: wall_us,
            mgas_per_sec,
            storage_reads_total: reads.len(),
            unique_storage_slots: seen_slots.len(),
            unique_accounts_read: unique_accounts.len(),
            cold_slots,
            opcode_summary,
            call_trace: call_trace_json,
            speedscope_folded: folded,
            block_access_list: bal.and_then(|b| serde_json::to_value(b).ok()),
        })
    }

    pub fn simulate_branches_parallel(
        &self,
        bundles: Vec<(String, Vec<GenericTransaction>)>,
        block_tag: Option<&str>,
    ) -> Result<Vec<BranchSimulationResult>, ForkError> {
        if bundles.len() > MAX_SIMULATE_BRANCHES {
            return Err(ForkError::ResourceLimit(format!(
                "ethrex_simulateBranches count {} exceeds limit {MAX_SIMULATE_BRANCHES}",
                bundles.len()
            )));
        }
        for (label, txs) in &bundles {
            if txs.len() > MAX_TXS_PER_BRANCH {
                return Err(ForkError::ResourceLimit(format!(
                    "branch '{label}' has {} txs (exceeds limit {MAX_TXS_PER_BRANCH})",
                    txs.len()
                )));
            }
        }
        let (base_state, header, base, chain_cfg, mined_hashes) =
            self.resolve_state_at(block_tag)?;
        let crypto = Arc::clone(&self.crypto);

        bundles
            .into_par_iter()
            .map(|(label, txs)| {
                let t0 = Instant::now();
                let mut cur_state = Arc::clone(&base_state);
                let mut tx_results = Vec::with_capacity(txs.len());
                let mut total_gas = 0u64;

                for mut tx in txs {
                    tx.gas = Some(validate_simulation_gas(tx.gas, header.gas_limit)?);
                    let vm_db = ForkVmDb::new(
                        Arc::clone(&base),
                        Arc::clone(&cur_state),
                        chain_cfg,
                        Arc::clone(&mined_hashes),
                    );
                    let mut evm = Evm::new_for_l1_pooled(vm_db, Arc::clone(&crypto));
                    let res = evm
                        .simulate_tx_from_generic(&tx, &header, ExecutionGasCap::Lifted)
                        .map_err(|e| ForkError::Vm(e.to_string()))?;
                    let updates = evm
                        .get_state_transitions()
                        .map_err(|e| ForkError::Vm(e.to_string()))?;
                    cur_state = cur_state.with_updates(
                        updates,
                        #[cfg(feature = "ethrexdb")]
                        None,
                    );
                    match res {
                        ExecutionResult::Success {
                            gas_used,
                            output,
                            logs,
                            ..
                        } => {
                            total_gas = total_gas.saturating_add(gas_used);
                            tx_results.push(json!({
                                "success": true,
                                "gasUsed": format!("0x{gas_used:x}"),
                                "returnData": format!("0x{}", hex::encode(&output)),
                                "logsCount": logs.len(),
                            }));
                        }
                        ExecutionResult::Revert { gas_used, output } => {
                            total_gas = total_gas.saturating_add(gas_used);
                            tx_results.push(json!({
                                "success": false,
                                "gasUsed": format!("0x{gas_used:x}"),
                                "returnData": format!("0x{}", hex::encode(&output)),
                                "revertReason": decode_revert_reason(&output),
                            }));
                        }
                        ExecutionResult::Halt { reason, gas_used } => {
                            total_gas = total_gas.saturating_add(gas_used);
                            tx_results.push(json!({
                                "success": false,
                                "gasUsed": format!("0x{gas_used:x}"),
                                "haltReason": reason,
                            }));
                        }
                    }
                }

                Ok(BranchSimulationResult {
                    label,
                    tx_results,
                    total_gas_used: total_gas,
                    wall_time_us: t0.elapsed().as_micros() as u64,
                })
            })
            .collect()
    }
}

fn build_base_state(
    config: &ForkConfig,
    dev_accounts: &[DevAccount],
    pinned_dns: Option<&(String, Vec<SocketAddr>)>,
) -> Result<Arc<dyn ForkBaseState>, ForkError> {
    if let Some(ref datadir) = config.datadir {
        let local = LocalStoreBase::open(datadir, config.fork_block_number, config.chain_id)?;
        return Ok(Arc::new(local));
    }
    if let Some(ref fork_url) = config.fork_url {
        let rpc = VerifiedRpcBase::connect(
            fork_url.clone(),
            config.fork_block_number,
            config.verify_rpc,
            Some(&config.hardfork),
            config.chain_id,
            config.cache_dir.clone(),
            pinned_dns,
        )?;
        return Ok(Arc::new(rpc));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000);
    let genesis = GenesisBase::new(
        config.chain_id.unwrap_or(31337),
        &config.hardfork,
        config.gas_limit,
        config.base_fee,
        now,
        dev_accounts,
        config.initial_balance,
    )?;
    Ok(Arc::new(genesis))
}

#[allow(clippy::too_many_arguments)]
fn mine_one_block_locked(
    g: &mut EngineMutable,
    pending: Vec<PendingTx>,
    step_interval: Option<u64>,
    compute_state_root: bool,
    fail_on_tx_error: bool,
    run_system_calls: bool,
    seq: u64,
    crypto: &Arc<dyn Crypto>,
) -> Result<Arc<ForkBlockRecord>, ForkError> {
    let parent = g.world.head_header.clone();
    let parent_hash = g.world.head_hash;
    let pre_state = Arc::clone(&g.world.state);
    let next_number = parent.number.saturating_add(1);

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(parent.timestamp.saturating_add(1));

    let next_timestamp = if let Some(explicit) = g.world.env.next_block_timestamp.take() {
        explicit
    } else if let Some(interval) = step_interval {
        parent.timestamp.saturating_add(interval.max(1))
    } else {
        let shifted = (now_secs as i64).saturating_add(g.world.env.timestamp_offset_secs);
        (shifted.max(0) as u64).max(parent.timestamp.saturating_add(1))
    };

    let mut chain_cfg = g.base.chain_config();
    chain_cfg.chain_id = g.world.env.chain_id;
    let fork = chain_cfg.fork(next_timestamp);

    let base_fee = if let Some(explicit_fee) = g.world.env.next_block_base_fee.take() {
        Some(explicit_fee)
    } else if fork >= Fork::London {
        calculate_base_fee_per_gas(
            g.world.env.block_gas_limit,
            parent.gas_limit.max(1),
            parent.gas_used,
            parent.base_fee_per_gas.unwrap_or(1_000_000_000),
            ELASTICITY_MULTIPLIER,
        )
        .or(parent.base_fee_per_gas)
    } else {
        None
    };

    let excess_blob_gas = if fork >= Fork::Cancun {
        match chain_cfg.get_fork_blob_schedule(next_timestamp) {
            Some(schedule) => Some(calc_excess_blob_gas(&parent, schedule, fork).ok_or_else(
                || ForkError::Internal("the parent has no valid excess blob gas".into()),
            )?),
            None => Some(0),
        }
    } else {
        None
    };

    let withdrawals_root =
        (fork >= Fork::Shanghai).then_some(compute_withdrawals_root(&[], crypto.as_ref()));
    let parent_beacon_block_root = (fork >= Fork::Cancun).then_some(H256::zero());
    let requests_hash = (fork >= Fork::Prague).then_some(*DEFAULT_REQUESTS_HASH);
    let slot_number = (fork >= Fork::Amsterdam).then_some(next_number);

    let mut header = BlockHeader {
        parent_hash,
        ommers_hash: *DEFAULT_OMMERS_HASH,
        coinbase: g.world.env.coinbase,
        state_root: parent.state_root,
        transactions_root: *EMPTY_TRIE_HASH,
        receipts_root: *EMPTY_TRIE_HASH,
        logs_bloom: Default::default(),
        difficulty: U256::zero(),
        number: next_number,
        gas_limit: g.world.env.block_gas_limit,
        gas_used: 0,
        timestamp: next_timestamp,
        extra_data: Bytes::from_static(b"ethrex-fork"),
        prev_randao: g.world.env.prev_randao,
        nonce: 0,
        base_fee_per_gas: base_fee,
        withdrawals_root,
        blob_gas_used: (fork >= Fork::Cancun).then_some(0),
        excess_blob_gas,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash: (fork >= Fork::Amsterdam)
            .then_some(*ethrex_common::constants::EMPTY_BLOCK_ACCESS_LIST_HASH),
        slot_number,
        ..Default::default()
    };

    let mut executed_txs = Vec::with_capacity(pending.len());
    let mut executed_senders = Vec::with_capacity(pending.len());
    let mut executed_hashes = Vec::with_capacity(pending.len());
    let mut receipts = Vec::with_capacity(pending.len());
    let mut all_logs = Vec::new();
    let mut cumulative_gas = 0u64;
    let mut block_access_list = None;

    let need_evm = !pending.is_empty() || (run_system_calls && fork >= Fork::Cancun);

    let next_state = if !need_evm {
        Arc::clone(&g.world.state)
    } else {
        let vm_db = ForkVmDb::new(
            Arc::clone(&g.base),
            Arc::clone(&g.world.state),
            chain_cfg,
            Arc::clone(&g.world.mined_block_hashes),
        );
        let mut evm = Evm::new_for_l1_pooled(vm_db, Arc::clone(crypto));
        if fork >= Fork::Amsterdam {
            evm.enable_bal_recording();
            evm.set_bal_index(0);
        }

        // Run EIP-4788 (beacon root) & EIP-2935 (history blockhash) system calls on Cancun+/Prague+!
        if run_system_calls
            && fork >= Fork::Cancun
            && let Err(e) = evm.apply_system_calls(&header)
        {
            debug!(block = next_number, error = %e, "system call skipped (contract absent in base state)");
        }

        for (idx, pt) in pending.into_iter().enumerate() {
            if fork >= Fork::Amsterdam {
                evm.set_bal_index((idx + 1) as u32);
            }
            match evm.execute_tx(&pt.tx, &header, &mut cumulative_gas, pt.sender) {
                Ok((receipt, _report)) => {
                    all_logs.extend(receipt.logs.clone());
                    executed_txs.push(pt.tx);
                    executed_senders.push(pt.sender);
                    executed_hashes.push(pt.hash);
                    receipts.push(receipt);
                }
                Err(e) => {
                    if fail_on_tx_error {
                        return Err(ForkError::TxRejected(format!(
                            "transaction {:#x} rejected: {e}",
                            pt.hash
                        )));
                    }
                    debug!(tx_hash = %pt.hash, error = %e, "Skipping invalid pending tx during batch block mining");
                }
            }
        }

        block_access_list = evm.take_bal();
        let updates = evm
            .get_state_transitions()
            .map_err(|e| ForkError::Vm(format!("get_state_transitions: {e}")))?;

        #[cfg(feature = "ethrexdb")]
        let next_branch = if compute_state_root
            && !updates.is_empty()
            && let Some(ref br) = g.world.state.ethrexdb_branch
        {
            let next_h = br.block().number.max(next_number);
            let mut seed = [0u8; 16];
            seed[..8].copy_from_slice(&next_h.to_be_bytes());
            seed[8..].copy_from_slice(&seq.to_be_bytes());
            let lbl = H256(keccak_hash(seed));
            match crate::state::apply_updates_to_ethrexdb_branch(br, next_h, lbl, &updates) {
                Ok(b) => Some(b),
                Err(e) => {
                    warn!(error = %e, "ethrexdb StateBranch::apply failed during block mining");
                    None
                }
            }
        } else {
            None
        };
        #[cfg(not(feature = "ethrexdb"))]
        let _ = (compute_state_root, seq);

        let new_layer = g.world.state.with_updates(
            updates,
            #[cfg(feature = "ethrexdb")]
            next_branch,
        );

        #[cfg(feature = "ethrexdb")]
        if let Some(ref br) = new_layer.ethrexdb_branch {
            header.state_root = H256(br.state_root().0);
        }
        new_layer
    };

    header.gas_used = cumulative_gas;
    header.logs_bloom = bloom_from_logs(&all_logs, crypto.as_ref());
    header.transactions_root = compute_transactions_root(&executed_txs, crypto.as_ref());
    header.receipts_root = compute_receipts_root(&receipts, crypto.as_ref());

    let block_hash = header.hash();
    let block = Block {
        header: header.clone(),
        body: BlockBody {
            transactions: executed_txs.clone(),
            ommers: Vec::new(),
            withdrawals: withdrawals_root.map(|_| Vec::new()),
        },
    };

    let rec = Arc::new(ForkBlockRecord {
        block,
        block_hash,
        receipts: receipts.clone(),
        senders: executed_senders.clone(),
        tx_hashes: executed_hashes.clone(),
        pre_state,
        post_state: Arc::clone(&next_state),
        block_access_list,
    });

    // O(1) CoW in-place mutations via Arc::make_mut (zero clone unless a snapshot shares the map!)
    let tx_idx_map = Arc::make_mut(&mut g.world.tx_index);
    for (tx_idx, ((tx, sender), (hash, receipt))) in executed_txs
        .into_iter()
        .zip(executed_senders)
        .zip(executed_hashes.into_iter().zip(receipts))
        .enumerate()
    {
        tx_idx_map.insert(
            hash,
            Arc::new(ForkTxLocation {
                block_number: next_number,
                block_hash,
                block_timestamp: header.timestamp,
                tx_index: tx_idx,
                tx,
                sender,
                receipt,
            }),
        );
    }

    g.world.state = next_state;
    g.world.head_header = header;
    g.world.head_hash = block_hash;
    Arc::make_mut(&mut g.world.blocks_by_number).insert(next_number, Arc::clone(&rec));
    Arc::make_mut(&mut g.world.mined_block_hashes).insert(next_number, block_hash);
    Arc::make_mut(&mut g.world.block_number_by_hash).insert(block_hash, next_number);

    Ok(rec)
}

fn eip1559_signing_hash(tx: &EIP1559Transaction) -> H256 {
    let mut payload = Vec::new();
    payload.push(0x02u8);
    let mut rlp_list = Vec::new();
    tx.chain_id.encode(&mut rlp_list);
    tx.nonce.encode(&mut rlp_list);
    tx.max_priority_fee_per_gas.encode(&mut rlp_list);
    tx.max_fee_per_gas.encode(&mut rlp_list);
    tx.gas_limit.encode(&mut rlp_list);
    tx.to.encode(&mut rlp_list);
    tx.value.encode(&mut rlp_list);
    tx.data.encode(&mut rlp_list);
    tx.access_list.encode(&mut rlp_list);
    ethrex_rlp::encode::encode_length(rlp_list.len(), &mut payload);
    payload.extend_from_slice(&rlp_list);
    H256(keccak_hash(&payload))
}

fn log_matches(log: &Log, addresses: &[Address], topics: &[Option<Vec<H256>>]) -> bool {
    if !addresses.is_empty() && !addresses.contains(&log.address) {
        return false;
    }
    for (idx, filter_topic) in topics.iter().enumerate() {
        if let Some(allowed) = filter_topic
            && !allowed.is_empty()
        {
            match log.topics.get(idx) {
                Some(t) if allowed.contains(t) => {}
                _ => return false,
            }
        }
    }
    true
}

pub fn format_rpc_log(
    log: &Log,
    block_number: u64,
    block_hash: H256,
    tx_hash: H256,
    tx_index: u64,
    log_index: u64,
) -> Value {
    json!({
        "address": format!("{:#x}", log.address),
        "topics": log.topics.iter().map(|t| format!("{t:#x}")).collect::<Vec<_>>(),
        "data": format!("0x{}", hex::encode(&log.data)),
        "blockNumber": format!("0x{block_number:x}"),
        "transactionHash": format!("{tx_hash:#x}"),
        "transactionIndex": format!("0x{tx_index:x}"),
        "blockHash": format!("{block_hash:#x}"),
        "logIndex": format!("0x{log_index:x}"),
        "removed": false,
    })
}

fn collect_folded_stacks(node: &Value, prefix: &str, out: &mut Vec<String>) {
    let call_type = node.get("type").and_then(|v| v.as_str()).unwrap_or("CALL");
    let to = node.get("to").and_then(|v| v.as_str()).unwrap_or("CREATE");
    let input = node.get("input").and_then(|v| v.as_str()).unwrap_or("0x");
    let selector = if input.len() >= 10 {
        &input[..10]
    } else {
        input
    };
    let label = format!("{call_type}:{to}:{selector}");
    let full = if prefix.is_empty() {
        label
    } else {
        format!("{prefix};{label}")
    };
    let gas_used = node
        .get("gasUsed")
        .and_then(|v| v.as_str())
        .and_then(|s| crate::backend::parse_hex_u64(s).ok())
        .unwrap_or(0);
    if gas_used > 0 {
        out.push(format!("{full} {gas_used}"));
    }
    if let Some(calls) = node.get("calls").and_then(|v| v.as_array()) {
        for child in calls {
            collect_folded_stacks(child, &full, out);
        }
    }
}

fn format_prestate_result(res: PrestateResult) -> Result<Value, ForkError> {
    match res {
        PrestateResult::Prestate(map) => {
            serde_json::to_value(map).map_err(|e| ForkError::Internal(e.to_string()))
        }
        PrestateResult::Diff(diff) => {
            serde_json::to_value(diff).map_err(|e| ForkError::Internal(e.to_string()))
        }
    }
}

fn format_opcode_trace_result(res: &OpcodeTraceResult) -> Value {
    let logs: Vec<Value> = res
        .steps
        .iter()
        .map(|s| {
            let op = ethrex_common::tracing::opcode_name(s.op)
                .map(str::to_string)
                .unwrap_or_else(|| format!("0x{:02x}", s.op));
            json!({
                "pc": s.pc,
                "op": op,
                "gas": s.gas,
                "gasCost": s.gas_cost,
                "depth": s.depth,
                "refund": s.refund,
            })
        })
        .collect();
    json!({
        "gas": res.gas_used,
        "failed": !res.pass,
        "returnValue": format!("0x{}", hex::encode(&res.output)),
        "structLogs": logs,
    })
}
