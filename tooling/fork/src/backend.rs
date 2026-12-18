#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::{
    Address, Bloom, H256, U256,
    constants::{DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{
        AccountState, Block, BlockBody, BlockHeader, ChainConfig, Code, CodeMetadata, Receipt,
        compute_receipts_root, compute_transactions_root, compute_withdrawals_root,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_crypto::keccak::keccak_hash;
use ethrex_storage::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::accounts::DevAccount;
use crate::error::ForkError;
use crate::predeploys::{chain_config_for_hardfork, genesis_predeploys};
use crate::security::{parse_http_rpc_url, redact_url};
use crate::verify::{verify_account_proof, verify_bytecode, verify_storage_proof};

/// Maximum upstream JSON-RPC HTTP response size (64 MiB) to prevent OOM from malicious RPCs.
const MAX_UPSTREAM_RPC_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum persistent disk cache file size loaded on startup (256 MiB).
const MAX_DISK_CACHE_BYTES: u64 = 256 * 1024 * 1024;
/// Hard in-memory entry caps for `VerifiedRpcBase` caches.
const MAX_RPC_CACHE_ACCOUNTS: usize = 200_000;
const MAX_RPC_CACHE_SLOTS: usize = 1_000_000;
const MAX_RPC_CACHE_CODES: usize = 50_000;
const MAX_RPC_CACHE_BLOCK_HASHES: usize = 100_000;

static CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Portable, zero-`unsafe`, kernel-authenticated effective UID lookup for Unix (works on Linux,
/// macOS, BSD, and `/proc`-less containers via `UnixStream::pair()` + `peer_cred()`, with
/// `/proc/self` fallback).
#[cfg(unix)]
pub(crate) fn current_process_uid() -> Option<u32> {
    if let Ok((a, _b)) = tokio::net::UnixStream::pair()
        && let Ok(cred) = a.peer_cred()
    {
        return Some(cred.uid());
    }
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

/// Immutable base state beneath the O(1) copy-on-write fork overlay.
///
/// Implementations are strictly read-only:
/// - [`GenesisBase`]: `< 5 ms` clean devnet with pre-funded dev accounts and CREATE2 proxy.
/// - [`LocalStoreBase`]: `< 50 ms` zero-copy read-only mount of an EthrexDB or RocksDB datadir.
/// - [`VerifiedRpcBase`]: Remote JSON-RPC fork with `eth_getProof` MPT verification + NVMe cache.
pub trait ForkBaseState: Send + Sync {
    fn backend_kind(&self) -> &'static str;
    fn fork_url(&self) -> Option<&str> {
        None
    }
    fn chain_config(&self) -> ChainConfig;
    fn base_header(&self) -> BlockHeader;
    fn base_block_hash(&self) -> H256 {
        self.base_header().hash()
    }

    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, ForkError>;
    fn get_storage_slot(&self, address: Address, slot: H256) -> Result<U256, ForkError>;
    fn get_account_code(&self, address: Address, code_hash: H256) -> Result<Code, ForkError>;
    fn get_code_by_hash(&self, code_hash: H256) -> Result<Option<Code>, ForkError>;
    fn get_block_hash(&self, block_number: u64) -> Result<Option<H256>, ForkError>;
    fn get_block_by_number(&self, block_number: u64) -> Result<Option<Block>, ForkError>;
    fn get_block_by_hash(&self, block_hash: H256) -> Result<Option<Block>, ForkError>;
    fn get_receipts_by_block_hash(
        &self,
        block_hash: H256,
    ) -> Result<Option<Vec<Receipt>>, ForkError> {
        let _ = block_hash;
        Ok(None)
    }

    /// Optional exhaustive enumeration of all non-zero storage slots present in the base state
    /// for `address`.
    ///
    /// Returns `Some(slots)` when the backend can exhaustively list inherited storage slots (e.g.
    /// `GenesisBase`), or `None` when exhaustive enumeration is unavailable (e.g. remote RPC or
    /// flat DB backends).
    fn enumerate_storage_slots(&self, _address: Address) -> Option<Vec<H256>> {
        None
    }

    /// Returns `true` when `AccountState::storage_root` returned by `get_account_state` is
    /// authoritative (i.e. `EMPTY_TRIE_HASH` proves zero inherited storage slots). Returns `false`
    /// on unverified remote RPC forks (`--no-verify-rpc`) where `storage_root` is synthesized as
    /// `EMPTY_TRIE_HASH`.
    fn has_authoritative_storage_root(&self) -> bool {
        true
    }

    /// Restricted, lock-retaining read-only `ethrexdb` handle when backed by `EthrexDbHybrid`,
    /// enabling `7.5 ns` `ReadOnlyStateBranch` forks with real inline Merkle roots and `eth_getProof`.
    #[cfg(feature = "ethrexdb")]
    fn read_only_ethrexdb(&self) -> Option<ethrex_storage::ReadOnlyEthrexDb> {
        None
    }
}

/// Mode 3: Instant `< 5 ms` clean local devnet genesis state.
pub struct GenesisBase {
    chain_config: ChainConfig,
    header: BlockHeader,
    accounts: SeededHashMap<Address, AccountState>,
    codes: SeededHashMap<H256, Code>,
    genesis_block: Block,
}

impl GenesisBase {
    pub fn new(
        chain_id: u64,
        hardfork: &str,
        gas_limit: u64,
        base_fee_per_gas: u64,
        timestamp: u64,
        dev_accounts: &[DevAccount],
        initial_balance: U256,
    ) -> Result<Self, ForkError> {
        let chain_config = chain_config_for_hardfork(chain_id, hardfork)?;
        let mut accounts: SeededHashMap<Address, AccountState> = SeededHashMap::default();
        let mut codes: SeededHashMap<H256, Code> = SeededHashMap::default();

        for acct in dev_accounts {
            accounts.insert(
                acct.address,
                AccountState {
                    nonce: 0,
                    balance: initial_balance,
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                },
            );
        }

        for (addr, bytecode) in genesis_predeploys(&chain_config, timestamp) {
            let hash = H256(keccak_hash(bytecode.as_ref()));
            let code = Code::from_bytecode_unchecked(bytecode, hash);
            codes.insert(hash, code);
            accounts.insert(
                addr,
                AccountState {
                    nonce: 1,
                    balance: U256::zero(),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: hash,
                },
            );
        }

        let withdrawals_root = chain_config
            .is_shanghai_activated(timestamp)
            .then_some(compute_withdrawals_root(&[], &NativeCrypto));
        let parent_beacon_block_root = chain_config
            .is_cancun_activated(timestamp)
            .then_some(H256::zero());
        let blob_gas_used = chain_config.is_cancun_activated(timestamp).then_some(0);
        let excess_blob_gas = chain_config.is_cancun_activated(timestamp).then_some(0);
        let requests_hash = chain_config
            .is_prague_activated(timestamp)
            .then_some(*DEFAULT_REQUESTS_HASH);
        let block_access_list_hash = chain_config
            .is_amsterdam_activated(timestamp)
            .then_some(*ethrex_common::constants::EMPTY_BLOCK_ACCESS_LIST_HASH);
        let slot_number = chain_config.is_amsterdam_activated(timestamp).then_some(0);

        let header = BlockHeader {
            parent_hash: H256::zero(),
            ommers_hash: *DEFAULT_OMMERS_HASH,
            coinbase: Address::zero(),
            state_root: *EMPTY_TRIE_HASH,
            transactions_root: compute_transactions_root(&[], &NativeCrypto),
            receipts_root: compute_receipts_root(&[], &NativeCrypto),
            logs_bloom: Bloom::zero(),
            difficulty: U256::zero(),
            number: 0,
            gas_limit,
            gas_used: 0,
            timestamp,
            extra_data: Bytes::from_static(b"ethrex-fork"),
            prev_randao: H256::zero(),
            nonce: 0,
            base_fee_per_gas: Some(base_fee_per_gas),
            withdrawals_root,
            blob_gas_used,
            excess_blob_gas,
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
            slot_number,
            ..Default::default()
        };

        let genesis_block = Block {
            header: header.clone(),
            body: BlockBody {
                transactions: Vec::new(),
                ommers: Vec::new(),
                withdrawals: withdrawals_root.map(|_| Vec::new()),
            },
        };

        Ok(Self {
            chain_config,
            header,
            accounts,
            codes,
            genesis_block,
        })
    }
}

impl ForkBaseState for GenesisBase {
    fn backend_kind(&self) -> &'static str {
        "genesis-in-memory"
    }

    fn chain_config(&self) -> ChainConfig {
        self.chain_config
    }

    fn base_header(&self) -> BlockHeader {
        self.header.clone()
    }

    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, ForkError> {
        Ok(self.accounts.get(&address).copied())
    }

    fn enumerate_storage_slots(&self, _address: Address) -> Option<Vec<H256>> {
        // Genesis accounts start with empty storage tries.
        Some(Vec::new())
    }

    fn get_storage_slot(&self, _address: Address, _slot: H256) -> Result<U256, ForkError> {
        Ok(U256::zero())
    }

    fn get_account_code(&self, _address: Address, code_hash: H256) -> Result<Code, ForkError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        Ok(self.codes.get(&code_hash).cloned().unwrap_or_default())
    }

    fn get_code_by_hash(&self, code_hash: H256) -> Result<Option<Code>, ForkError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Some(Code::default()));
        }
        Ok(self.codes.get(&code_hash).cloned())
    }

    fn get_block_hash(&self, block_number: u64) -> Result<Option<H256>, ForkError> {
        if block_number == 0 {
            Ok(Some(self.header.hash()))
        } else {
            Ok(None)
        }
    }

    fn get_block_by_number(&self, block_number: u64) -> Result<Option<Block>, ForkError> {
        if block_number == 0 {
            Ok(Some(self.genesis_block.clone()))
        } else {
            Ok(None)
        }
    }

    fn get_block_by_hash(&self, block_hash: H256) -> Result<Option<Block>, ForkError> {
        if block_hash == self.header.hash() {
            Ok(Some(self.genesis_block.clone()))
        } else {
            Ok(None)
        }
    }
}

/// Mode 1: `< 50 ms` zero-copy read-only mount of an existing EthrexDB or RocksDB datadir.
///
/// Opens the underlying database strictly `O_RDONLY` under `flock(LOCK_SH | LOCK_NB)`.
/// Zero bytes are copied and zero bytes can ever be written to the datadir.
pub struct LocalStoreBase {
    store: Store,
    base_header: BlockHeader,
    chain_config: ChainConfig,
    is_ethrexdb: bool,
}

impl LocalStoreBase {
    pub fn open(
        datadir: impl AsRef<Path>,
        fork_block_number: Option<u64>,
        chain_id_override: Option<u64>,
    ) -> Result<Self, ForkError> {
        let path = datadir.as_ref();
        let store = Store::open_read_only(path).map_err(|e| {
            ForkError::Storage(format!("failed to mount {} read-only: {e}", path.display()))
        })?;

        let latest = store
            .get_latest_block_number()
            .map_err(|e| ForkError::Storage(format!("read latest block number: {e}")))?;
        let target_num = fork_block_number.unwrap_or(latest);
        if target_num > latest {
            return Err(ForkError::NotFound(format!(
                "block #{target_num} exceeds durable canonical head #{latest} in datadir {} (omit --fork-block-number to fork at head)",
                path.display()
            )));
        }
        let canonical_hash = store
            .get_canonical_block_hash_sync(target_num)
            .map_err(|e| ForkError::Storage(format!("read canonical hash {target_num}: {e}")))?
            .ok_or_else(|| {
                ForkError::NotFound(format!(
                    "canonical hash for block #{target_num} not found in datadir {} (latest retained head=#{latest}; omit --fork-block-number to fork at head)",
                    path.display()
                ))
            })?;
        let base_header = store
            .get_block_header_by_hash(canonical_hash)
            .map_err(|e| ForkError::Storage(format!("read header {target_num}: {e}")))?
            .ok_or_else(|| {
                ForkError::NotFound(format!(
                    "block header {target_num} ({canonical_hash:#x}) not found in datadir {} (latest retained head=#{latest}; omit --fork-block-number to fork at head)",
                    path.display()
                ))
            })?;
        let computed_hash = base_header.compute_block_hash(&NativeCrypto);
        if base_header.number != target_num || computed_hash != canonical_hash {
            return Err(ForkError::Storage(format!(
                "canonical header mismatch at block #{target_num} in datadir {} (canonical {canonical_hash:#x}, header #{} {computed_hash:#x})",
                path.display(),
                base_header.number
            )));
        }

        let mut chain_config = store.get_chain_config();
        if let Some(cid) = chain_id_override {
            chain_config.chain_id = cid;
        }

        #[cfg(feature = "ethrexdb")]
        let is_ethrexdb = if let Some(db) = store.read_only_ethrexdb() {
            let db_head = db.head_block();
            let db_hash = H256::from(db_head.hash.0);
            let db_root = H256::from(db_head.state_root.0);
            if base_header.number != db_head.number
                || computed_hash != db_hash
                || base_header.state_root != db_root
            {
                return Err(ForkError::InvalidParams(format!(
                    "EthrexDB local datadir mount only supports forking at durable head #{} ({:#x}, root {:#x}); requested block #{target_num} ({:#x}, root {:#x}) does not match",
                    db_head.number, db_hash, db_root, computed_hash, base_header.state_root
                )));
            }
            true
        } else {
            false
        };
        #[cfg(not(feature = "ethrexdb"))]
        let is_ethrexdb = false;

        if !is_ethrexdb {
            if !store.has_state_root(base_header.state_root).map_err(|e| {
                ForkError::Storage(format!("check state root for #{target_num}: {e}"))
            })? {
                return Err(ForkError::NotFound(format!(
                    "state root {:#x} for block #{target_num} is not available in datadir {}",
                    base_header.state_root,
                    path.display()
                )));
            }
            if base_header.number > 0
                && store
                    .get_block_body_by_hash_sync(computed_hash)
                    .map_err(|e| ForkError::Storage(format!("check body for #{target_num}: {e}")))?
                    .is_none()
            {
                return Err(ForkError::NotFound(format!(
                    "block body for #{target_num} is not available in datadir {}",
                    path.display()
                )));
            }
        }

        info!(
            datadir = %path.display(),
            backend = if is_ethrexdb { "ethrexdb-readonly-lock-sh" } else { "rocksdb-readonly" },
            fork_block = base_header.number,
            fork_hash = %computed_hash,
            state_root = %base_header.state_root,
            chain_id = chain_config.chain_id,
            "Mounted local datadir strictly read-only"
        );

        Ok(Self {
            store,
            base_header,
            chain_config,
            is_ethrexdb,
        })
    }
}

impl ForkBaseState for LocalStoreBase {
    fn backend_kind(&self) -> &'static str {
        if self.is_ethrexdb {
            "ethrexdb-readonly-lock-sh"
        } else {
            "rocksdb-readonly"
        }
    }

    fn chain_config(&self) -> ChainConfig {
        self.chain_config
    }

    fn base_header(&self) -> BlockHeader {
        self.base_header.clone()
    }

    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, ForkError> {
        self.store
            .get_account_state_by_root(self.base_header.state_root, address)
            .map_err(|e| ForkError::Storage(format!("get_account_state {address:#x}: {e}")))
    }

    fn get_storage_slot(&self, address: Address, slot: H256) -> Result<U256, ForkError> {
        let val = self
            .store
            .get_storage_at(self.base_header.number, address, slot)
            .map_err(|e| {
                ForkError::Storage(format!("get_storage_at {address:#x} {slot:#x}: {e}"))
            })?;
        Ok(val.unwrap_or_default())
    }

    fn get_account_code(&self, _address: Address, code_hash: H256) -> Result<Code, ForkError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        let code = self
            .store
            .get_account_code(code_hash)
            .map_err(|e| ForkError::Storage(format!("get_account_code {code_hash:#x}: {e}")))?
            .ok_or_else(|| {
                ForkError::Storage(format!(
                    "missing bytecode for non-empty code_hash {code_hash:#x} in mounted datadir"
                ))
            })?;
        Ok(code)
    }

    fn get_code_by_hash(&self, code_hash: H256) -> Result<Option<Code>, ForkError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Some(Code::default()));
        }
        let code = self
            .store
            .get_account_code(code_hash)
            .map_err(|e| ForkError::Storage(format!("get_account_code {code_hash:#x}: {e}")))?
            .ok_or_else(|| {
                ForkError::Storage(format!(
                    "missing bytecode for non-empty code_hash {code_hash:#x} in mounted datadir"
                ))
            })?;
        Ok(Some(code))
    }

    fn get_block_hash(&self, block_number: u64) -> Result<Option<H256>, ForkError> {
        if block_number > self.base_header.number {
            return Ok(None);
        }
        self.store
            .get_canonical_block_hash_sync(block_number)
            .map_err(|e| {
                ForkError::Storage(format!("get_canonical_block_hash {block_number}: {e}"))
            })
    }

    fn get_block_by_number(&self, block_number: u64) -> Result<Option<Block>, ForkError> {
        if block_number > self.base_header.number {
            return Ok(None);
        }
        let Some(header) = self
            .store
            .get_block_header(block_number)
            .map_err(|e| ForkError::Storage(format!("get_block_header {block_number}: {e}")))?
        else {
            return Ok(None);
        };
        let body = futures::executor::block_on(self.store.get_block_body_by_hash(header.hash()))
            .map_err(|e| ForkError::Storage(format!("get_block_body {block_number}: {e}")))?
            .unwrap_or_default();
        Ok(Some(Block { header, body }))
    }

    fn get_block_by_hash(&self, block_hash: H256) -> Result<Option<Block>, ForkError> {
        let Some(header) = self
            .store
            .get_block_header_by_hash(block_hash)
            .map_err(|e| ForkError::Storage(format!("get_block_header_by_hash: {e}")))?
        else {
            return Ok(None);
        };
        if header.number > self.base_header.number {
            return Ok(None);
        }
        let body = futures::executor::block_on(self.store.get_block_body_by_hash(block_hash))
            .map_err(|e| ForkError::Storage(format!("get_block_body_by_hash: {e}")))?
            .unwrap_or_default();
        Ok(Some(Block { header, body }))
    }

    fn get_receipts_by_block_hash(
        &self,
        block_hash: H256,
    ) -> Result<Option<Vec<Receipt>>, ForkError> {
        let receipts = self
            .store
            .get_receipts_for_block_sync(&block_hash)
            .map_err(|e| ForkError::Storage(format!("get_receipts_for_block: {e}")))?;
        if receipts.is_empty() {
            Ok(None)
        } else {
            Ok(Some(receipts))
        }
    }

    #[cfg(feature = "ethrexdb")]
    fn read_only_ethrexdb(&self) -> Option<ethrex_storage::ReadOnlyEthrexDb> {
        self.store.read_only_ethrexdb()
    }
}

/// Persistent on-disk cache record for a remote RPC fork block.
#[derive(Default, Serialize, Deserialize)]
struct DiskRpcCache {
    /// True only when written by a cryptographically verified (`verify_rpc = true`) session whose
    /// `storage_root` values are authoritative MPT-verified roots.
    #[serde(default)]
    verified: bool,
    accounts: BTreeMap<String, Option<CachedAccount>>,
    storage: BTreeMap<String, String>,
    codes: BTreeMap<String, String>,
    block_hashes: BTreeMap<u64, String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedAccount {
    nonce: u64,
    balance: String,
    storage_root: String,
    code_hash: String,
}

struct RpcCacheInner {
    accounts: SeededHashMap<Address, Option<AccountState>>,
    storage: SeededHashMap<(Address, H256), U256>,
    codes: SeededHashMap<H256, Code>,
    block_hashes: BTreeMap<u64, H256>,
    dirty: bool,
}

/// Mode 2: Cryptographically verified remote RPC fork with persistent NVMe cache.
///
/// When `verify_rpc` is `true` (default), every account and storage slot is fetched via
/// `eth_getProof` and verified against `base_header.state_root` using `ethrex-trie`, and every
/// bytecode is verified against `keccak256(code) == account.code_hash`.
pub struct VerifiedRpcBase {
    fork_url: String,
    verify_rpc: bool,
    chain_config: ChainConfig,
    base_header: BlockHeader,
    client: reqwest::blocking::Client,
    cache: RwLock<RpcCacheInner>,
    cache_file: Option<PathBuf>,
}

impl VerifiedRpcBase {
    pub fn connect(
        fork_url: String,
        fork_block_number: Option<u64>,
        verify_rpc: bool,
        hardfork_override: Option<&str>,
        chain_id_override: Option<u64>,
        cache_dir: Option<PathBuf>,
        pinned_dns: Option<&(String, Vec<SocketAddr>)>,
    ) -> Result<Self, ForkError> {
        let _ = parse_http_rpc_url(&fork_url)?;
        let mut builder = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .pool_max_idle_per_host(32)
            .tcp_nodelay(true);
        if let Some((host, addrs)) = pinned_dns {
            builder = builder.resolve_to_addrs(host, addrs);
        }
        let client = builder
            .build()
            .map_err(|e| ForkError::UpstreamRpc(format!("build HTTP client: {e}")))?;

        let chain_id_hex: String = rpc_call_sync(&client, &fork_url, "eth_chainId", json!([]))?;
        let upstream_chain_id = parse_hex_u64(&chain_id_hex)?;
        let chain_id = chain_id_override.unwrap_or(upstream_chain_id);

        let block_tag = match fork_block_number {
            Some(n) => json!(format!("0x{n:x}")),
            None => json!("latest"),
        };
        let raw_block: Value = rpc_call_sync(
            &client,
            &fork_url,
            "eth_getBlockByNumber",
            json!([block_tag, false]),
        )?;
        if raw_block.is_null() {
            return Err(ForkError::NotFound(format!(
                "upstream block {block_tag} not found at {}",
                redact_url(&fork_url)
            )));
        }

        let base_header = parse_rpc_block_header(&raw_block)?;
        if verify_rpc {
            let claimed_hash_str = raw_block
                .get("hash")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    ForkError::RpcIntegrity(format!(
                        "upstream block #{num} missing required 'hash' field (hint: pass --no-verify-rpc to bypass)",
                        num = base_header.number
                    ))
                })?;
            let claimed_hash = parse_hex_h256(claimed_hash_str)?;
            let computed_hash = base_header.hash();
            if claimed_hash != computed_hash {
                return Err(ForkError::RpcIntegrity(format!(
                    "upstream block #{num} header hash mismatch: RPC claimed {claimed_hash:#x}, computed {computed_hash:#x} (hint: pass --no-verify-rpc for non-standard chains)",
                    num = base_header.number
                )));
            }
        }
        let hardfork = hardfork_override.unwrap_or("osaka");
        let chain_config = chain_config_for_hardfork(chain_id, hardfork)?;

        let mode_dir = if verify_rpc { "verified" } else { "unverified" };
        let cache_file = cache_dir.map(|dir| {
            dir.join(format!("{chain_id}"))
                .join(mode_dir)
                .join(format!("{:#x}.json", base_header.hash()))
        });

        let mut cache_inner = RpcCacheInner {
            accounts: SeededHashMap::default(),
            storage: SeededHashMap::default(),
            codes: SeededHashMap::default(),
            block_hashes: BTreeMap::new(),
            dirty: false,
        };
        cache_inner
            .block_hashes
            .insert(base_header.number, base_header.hash());

        if let Some(ref path) = cache_file
            && let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.file_type().is_file()
            && meta.len() <= MAX_DISK_CACHE_BYTES
            && {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    current_process_uid().is_none_or(|uid| meta.uid() == uid)
                }
                #[cfg(not(unix))]
                {
                    true
                }
            }
            && let Ok(bytes) = std::fs::read(path)
            && let Ok(disk) = serde_json::from_slice::<DiskRpcCache>(&bytes)
            && (!verify_rpc || disk.verified)
        {
            for (addr_s, acct_opt) in disk.accounts {
                if let Ok(addr) = parse_hex_address(&addr_s) {
                    let parsed = acct_opt.and_then(|ca| {
                        Some(AccountState {
                            nonce: ca.nonce,
                            balance: parse_hex_u256(&ca.balance).ok()?,
                            storage_root: parse_hex_h256(&ca.storage_root).ok()?,
                            code_hash: parse_hex_h256(&ca.code_hash).ok()?,
                        })
                    });
                    cache_inner.accounts.insert(addr, parsed);
                }
            }
            for (k, v) in disk.storage {
                if let Some((a, s)) = k.split_once(':')
                    && let (Ok(addr), Ok(slot), Ok(val)) =
                        (parse_hex_address(a), parse_hex_h256(s), parse_hex_u256(&v))
                {
                    cache_inner.storage.insert((addr, slot), val);
                }
            }
            for (h_s, c_s) in disk.codes {
                if let (Ok(h), Ok(raw)) = (parse_hex_h256(&h_s), parse_hex_bytes(&c_s))
                    && verify_bytecode(h, &raw).is_ok()
                {
                    cache_inner
                        .codes
                        .insert(h, Code::from_bytecode_unchecked(raw, h));
                }
            }
            for (num, bh_s) in disk.block_hashes {
                if let Ok(bh) = parse_hex_h256(&bh_s) {
                    cache_inner.block_hashes.insert(num, bh);
                }
            }
            debug!(path = %path.display(), "Loaded persistent verified RPC fork cache");
        }

        info!(
            fork_url = %redact_url(&fork_url),
            verify_rpc,
            fork_block = base_header.number,
            state_root = %base_header.state_root,
            chain_id,
            "Connected to remote RPC fork"
        );

        Ok(Self {
            fork_url,
            verify_rpc,
            chain_config,
            base_header,
            client,
            cache: RwLock::new(cache_inner),
            cache_file,
        })
    }

    pub fn flush_cache(&self) {
        let Some(ref path) = self.cache_file else {
            return;
        };
        let Ok(mut guard) = self.cache.write() else {
            return;
        };
        if !guard.dirty {
            return;
        }
        let mut disk = DiskRpcCache {
            verified: self.verify_rpc,
            ..Default::default()
        };
        for (addr, acct) in &guard.accounts {
            disk.accounts.insert(
                format!("{addr:#x}"),
                acct.map(|a| CachedAccount {
                    nonce: a.nonce,
                    balance: format!("{:#x}", a.balance),
                    storage_root: format!("{:#x}", a.storage_root),
                    code_hash: format!("{:#x}", a.code_hash),
                }),
            );
        }
        for ((addr, slot), val) in &guard.storage {
            disk.storage
                .insert(format!("{addr:#x}:{slot:#x}"), format!("{val:#x}"));
        }
        for (hash, code) in &guard.codes {
            disk.codes.insert(
                format!("{hash:#x}"),
                format!("0x{}", hex::encode(code.code())),
            );
        }
        for (num, bh) in &guard.block_hashes {
            disk.block_hashes.insert(*num, format!("{bh:#x}"));
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        if let Ok(bytes) = serde_json::to_vec(&disk) {
            let seq = CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = path.with_extension(format!("tmp.{}.{seq}", std::process::id()));
            let write_ok = {
                use std::io::Write;
                let mut opts = std::fs::OpenOptions::new();
                opts.create_new(true).write(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                opts.open(&tmp)
                    .and_then(|mut f| f.write_all(&bytes))
                    .is_ok()
            };
            if write_ok {
                if std::fs::rename(&tmp, path).is_ok() {
                    guard.dirty = false;
                } else {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn fetch_account_and_slots(
        &self,
        address: Address,
        slots: &[H256],
    ) -> Result<(Option<AccountState>, Vec<(H256, U256)>), ForkError> {
        let block_hex = format!("0x{:x}", self.base_header.number);
        let addr_hex = format!("{address:#x}");

        if self.verify_rpc {
            let slot_hexes: Vec<String> = slots.iter().map(|s| format!("{s:#x}")).collect();
            let proof_val: Value = rpc_call_sync(
                &self.client,
                &self.fork_url,
                "eth_getProof",
                json!([addr_hex, slot_hexes, block_hex]),
            )
            .map_err(|e| {
                ForkError::RpcIntegrity(format!(
                    "{e} (hint: pass --no-verify-rpc if targeting an upstream RPC that does not serve eth_getProof)"
                ))
            })?;
            let acct_proof_nodes =
                parse_hex_bytes_vec(proof_val.get("accountProof").ok_or_else(|| {
                    ForkError::RpcIntegrity("missing accountProof field".into())
                })?)?;
            let proven_acct =
                verify_account_proof(self.base_header.state_root, address, &acct_proof_nodes)?;

            let mut out_slots = Vec::with_capacity(slots.len());
            if !slots.is_empty() {
                let storage_root = proven_acct
                    .map(|a| a.storage_root)
                    .unwrap_or(*EMPTY_TRIE_HASH);
                let sp_arr = proof_val
                    .get("storageProof")
                    .and_then(|v| v.as_array())
                    .ok_or_else(|| ForkError::RpcIntegrity("missing storageProof array".into()))?;
                if sp_arr.len() != slots.len() {
                    return Err(ForkError::RpcIntegrity(format!(
                        "storageProof count mismatch: expected {}, got {}",
                        slots.len(),
                        sp_arr.len()
                    )));
                }
                for (slot, entry) in slots.iter().zip(sp_arr.iter()) {
                    let proof_nodes =
                        parse_hex_bytes_vec(entry.get("proof").ok_or_else(|| {
                            ForkError::RpcIntegrity("missing storage proof nodes".into())
                        })?)?;
                    let proven_val = verify_storage_proof(storage_root, *slot, &proof_nodes)?;
                    out_slots.push((*slot, proven_val));
                }
            }
            return Ok((proven_acct, out_slots));
        }

        // Unverified fallback (`--no-verify-rpc`) for broken upstream nodes lacking `eth_getProof`.
        let bal_hex: String = rpc_call_sync(
            &self.client,
            &self.fork_url,
            "eth_getBalance",
            json!([addr_hex, block_hex]),
        )?;
        let nonce_hex: String = rpc_call_sync(
            &self.client,
            &self.fork_url,
            "eth_getTransactionCount",
            json!([addr_hex, block_hex]),
        )?;
        let code_hex: String = rpc_call_sync(
            &self.client,
            &self.fork_url,
            "eth_getCode",
            json!([addr_hex, block_hex]),
        )?;
        let balance = parse_hex_u256(&bal_hex)?;
        let nonce = parse_hex_u64(&nonce_hex)?;
        let code_bytes = parse_hex_bytes(&code_hex)?;
        let code_hash = if code_bytes.is_empty() {
            *EMPTY_KECCAK_HASH
        } else {
            let h = H256(keccak_hash(&code_bytes));
            if let Ok(mut guard) = self.cache.write() {
                guard
                    .codes
                    .insert(h, Code::from_bytecode_unchecked(code_bytes, h));
                guard.dirty = true;
            }
            h
        };
        let acct = if nonce == 0 && balance.is_zero() && code_hash == *EMPTY_KECCAK_HASH {
            None
        } else {
            Some(AccountState {
                nonce,
                balance,
                storage_root: *EMPTY_TRIE_HASH,
                code_hash,
            })
        };
        let mut out_slots = Vec::with_capacity(slots.len());
        for &slot in slots {
            let v_hex: String = rpc_call_sync(
                &self.client,
                &self.fork_url,
                "eth_getStorageAt",
                json!([addr_hex, format!("{slot:#x}"), block_hex]),
            )?;
            out_slots.push((slot, parse_hex_u256(&v_hex)?));
        }
        Ok((acct, out_slots))
    }
}

impl Drop for VerifiedRpcBase {
    fn drop(&mut self) {
        self.flush_cache();
    }
}

impl ForkBaseState for VerifiedRpcBase {
    fn backend_kind(&self) -> &'static str {
        if self.verify_rpc {
            "verified-rpc-mpt"
        } else {
            "unverified-rpc"
        }
    }

    fn has_authoritative_storage_root(&self) -> bool {
        self.verify_rpc
    }

    fn fork_url(&self) -> Option<&str> {
        Some(&self.fork_url)
    }

    fn chain_config(&self) -> ChainConfig {
        self.chain_config
    }

    fn base_header(&self) -> BlockHeader {
        self.base_header.clone()
    }

    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, ForkError> {
        if let Ok(guard) = self.cache.read()
            && let Some(cached) = guard.accounts.get(&address)
        {
            return Ok(*cached);
        }
        let (acct, _) = self.fetch_account_and_slots(address, &[])?;
        if let Ok(mut guard) = self.cache.write()
            && guard.accounts.len() < MAX_RPC_CACHE_ACCOUNTS
        {
            guard.accounts.insert(address, acct);
            guard.dirty = true;
        }
        Ok(acct)
    }

    fn get_storage_slot(&self, address: Address, slot: H256) -> Result<U256, ForkError> {
        if let Ok(guard) = self.cache.read()
            && let Some(&val) = guard.storage.get(&(address, slot))
        {
            return Ok(val);
        }
        let (acct, slots) = self.fetch_account_and_slots(address, &[slot])?;
        let val = slots.first().map(|(_, v)| *v).unwrap_or_default();
        if let Ok(mut guard) = self.cache.write() {
            if guard.accounts.len() < MAX_RPC_CACHE_ACCOUNTS {
                guard.accounts.entry(address).or_insert(acct);
            }
            if guard.storage.len() < MAX_RPC_CACHE_SLOTS {
                guard.storage.insert((address, slot), val);
                guard.dirty = true;
            }
        }
        Ok(val)
    }

    fn get_account_code(&self, address: Address, code_hash: H256) -> Result<Code, ForkError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if let Ok(guard) = self.cache.read()
            && let Some(code) = guard.codes.get(&code_hash)
        {
            return Ok(code.clone());
        }
        let block_hex = format!("0x{:x}", self.base_header.number);
        let code_hex: String = rpc_call_sync(
            &self.client,
            &self.fork_url,
            "eth_getCode",
            json!([format!("{address:#x}"), block_hex]),
        )?;
        let raw = parse_hex_bytes(&code_hex)?;
        if self.verify_rpc {
            verify_bytecode(code_hash, &raw)?;
        }
        let code = Code::from_bytecode_unchecked(raw, code_hash);
        if let Ok(mut guard) = self.cache.write()
            && guard.codes.len() < MAX_RPC_CACHE_CODES
        {
            guard.codes.insert(code_hash, code.clone());
            guard.dirty = true;
        }
        Ok(code)
    }

    fn get_code_by_hash(&self, code_hash: H256) -> Result<Option<Code>, ForkError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Some(Code::default()));
        }
        Ok(self
            .cache
            .read()
            .ok()
            .and_then(|g| g.codes.get(&code_hash).cloned()))
    }

    fn get_block_hash(&self, block_number: u64) -> Result<Option<H256>, ForkError> {
        if block_number > self.base_header.number {
            return Ok(None);
        }
        if self.base_header.number > 0 && block_number == self.base_header.number - 1 {
            return Ok(Some(self.base_header.parent_hash));
        }
        if let Ok(guard) = self.cache.read()
            && let Some(&h) = guard.block_hashes.get(&block_number)
        {
            return Ok(Some(h));
        }
        let raw_block: Value = rpc_call_sync(
            &self.client,
            &self.fork_url,
            "eth_getBlockByNumber",
            json!([format!("0x{block_number:x}"), false]),
        )?;
        if raw_block.is_null() {
            return Ok(None);
        }
        let hdr = parse_rpc_block_header(&raw_block)?;
        let h = hdr.hash();
        if self.verify_rpc {
            let claimed_str = raw_block
                .get("hash")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    ForkError::RpcIntegrity(format!(
                        "upstream block #{block_number} missing required 'hash' field"
                    ))
                })?;
            let claimed = parse_hex_h256(claimed_str)?;
            if claimed != h {
                return Err(ForkError::RpcIntegrity(format!(
                    "upstream block #{block_number} header hash mismatch: claimed {claimed:#x}, computed {h:#x}"
                )));
            }
        }
        if let Ok(mut guard) = self.cache.write()
            && guard.block_hashes.len() < MAX_RPC_CACHE_BLOCK_HASHES
        {
            guard.block_hashes.insert(block_number, h);
            guard.dirty = true;
        }
        Ok(Some(h))
    }

    fn get_block_by_number(&self, block_number: u64) -> Result<Option<Block>, ForkError> {
        if block_number > self.base_header.number {
            return Ok(None);
        }
        if block_number == self.base_header.number {
            return Ok(Some(Block {
                header: self.base_header.clone(),
                body: BlockBody::default(),
            }));
        }
        let raw_block: Value = rpc_call_sync(
            &self.client,
            &self.fork_url,
            "eth_getBlockByNumber",
            json!([format!("0x{block_number:x}"), false]),
        )?;
        if raw_block.is_null() {
            return Ok(None);
        }
        let header = parse_rpc_block_header(&raw_block)?;
        Ok(Some(Block {
            header,
            body: BlockBody::default(),
        }))
    }

    fn get_block_by_hash(&self, block_hash: H256) -> Result<Option<Block>, ForkError> {
        if block_hash == self.base_header.hash() {
            return Ok(Some(Block {
                header: self.base_header.clone(),
                body: BlockBody::default(),
            }));
        }
        let raw_block: Value = rpc_call_sync(
            &self.client,
            &self.fork_url,
            "eth_getBlockByHash",
            json!([format!("{block_hash:#x}"), false]),
        )?;
        if raw_block.is_null() {
            return Ok(None);
        }
        let header = parse_rpc_block_header(&raw_block)?;
        if self.verify_rpc && header.hash() != block_hash {
            return Err(ForkError::RpcIntegrity(format!(
                "upstream eth_getBlockByHash mismatch: requested {block_hash:#x}, got header hashing to {:#x}",
                header.hash()
            )));
        }
        if header.number > self.base_header.number {
            return Ok(None);
        }
        Ok(Some(Block {
            header,
            body: BlockBody::default(),
        }))
    }
}

fn rpc_call_sync<T: for<'de> Deserialize<'de>>(
    client: &reqwest::blocking::Client,
    url: &str,
    method: &str,
    params: Value,
) -> Result<T, ForkError> {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let resp = client.post(url).json(&body).send().map_err(|e| {
        ForkError::UpstreamRpc(format!(
            "{method} HTTP error ({}): {}",
            redact_url(url),
            e.without_url()
        ))
    })?;
    let mut raw_body = Vec::new();
    resp.take((MAX_UPSTREAM_RPC_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut raw_body)
        .map_err(|e| ForkError::UpstreamRpc(format!("{method} body read error: {e}")))?;
    if raw_body.len() > MAX_UPSTREAM_RPC_RESPONSE_BYTES {
        return Err(ForkError::ResourceLimit(format!(
            "{method} upstream response exceeded {MAX_UPSTREAM_RPC_RESPONSE_BYTES} byte limit"
        )));
    }
    let val: Value = serde_json::from_slice(&raw_body)
        .map_err(|e| ForkError::UpstreamRpc(format!("{method} JSON decode error: {e}")))?;
    if let Some(err) = val.get("error") {
        return Err(ForkError::UpstreamRpc(format!(
            "{method} returned error: {err}"
        )));
    }
    let result = val
        .get("result")
        .cloned()
        .ok_or_else(|| ForkError::UpstreamRpc(format!("{method} missing result field")))?;
    serde_json::from_value(result)
        .map_err(|e| ForkError::UpstreamRpc(format!("{method} result deserialize: {e}")))
}

fn parse_rpc_block_header(v: &Value) -> Result<BlockHeader, ForkError> {
    let str_field = |name: &str| -> Result<&str, ForkError> {
        v.get(name)
            .and_then(|x| x.as_str())
            .ok_or_else(|| ForkError::UpstreamRpc(format!("block header missing '{name}'")))
    };
    let opt_str = |name: &str| -> Option<&str> { v.get(name).and_then(|x| x.as_str()) };

    let parent_hash = parse_hex_h256(str_field("parentHash")?)?;
    let ommers_hash = opt_str("sha3Uncles")
        .map(parse_hex_h256)
        .transpose()?
        .unwrap_or(*DEFAULT_OMMERS_HASH);
    let coinbase = opt_str("miner")
        .map(parse_hex_address)
        .transpose()?
        .unwrap_or_default();
    let state_root = parse_hex_h256(str_field("stateRoot")?)?;
    let transactions_root = opt_str("transactionsRoot")
        .map(parse_hex_h256)
        .transpose()?
        .unwrap_or(*EMPTY_TRIE_HASH);
    let receipts_root = opt_str("receiptsRoot")
        .map(parse_hex_h256)
        .transpose()?
        .unwrap_or(*EMPTY_TRIE_HASH);
    let logs_bloom = opt_str("logsBloom")
        .map(parse_hex_bytes)
        .transpose()?
        .and_then(|b| (b.len() == 256).then(|| Bloom::from_slice(&b)))
        .unwrap_or_default();
    let difficulty = opt_str("difficulty")
        .map(parse_hex_u256)
        .transpose()?
        .unwrap_or_default();
    let number = parse_hex_u64(str_field("number")?)?;
    let gas_limit = parse_hex_u64(str_field("gasLimit")?)?;
    let gas_used = opt_str("gasUsed")
        .map(parse_hex_u64)
        .transpose()?
        .unwrap_or(0);
    let timestamp = parse_hex_u64(str_field("timestamp")?)?;
    let extra_data = opt_str("extraData")
        .map(parse_hex_bytes)
        .transpose()?
        .unwrap_or_default();
    let prev_randao = opt_str("mixHash")
        .map(parse_hex_h256)
        .transpose()?
        .unwrap_or_default();
    let nonce = opt_str("nonce")
        .map(parse_hex_u64)
        .transpose()?
        .unwrap_or(0);
    let base_fee_per_gas = opt_str("baseFeePerGas").map(parse_hex_u64).transpose()?;
    let withdrawals_root = opt_str("withdrawalsRoot").map(parse_hex_h256).transpose()?;
    let blob_gas_used = opt_str("blobGasUsed").map(parse_hex_u64).transpose()?;
    let excess_blob_gas = opt_str("excessBlobGas").map(parse_hex_u64).transpose()?;
    let parent_beacon_block_root = opt_str("parentBeaconBlockRoot")
        .map(parse_hex_h256)
        .transpose()?;
    let requests_hash = opt_str("requestsHash").map(parse_hex_h256).transpose()?;
    let block_access_list_hash = opt_str("blockAccessListHash")
        .map(parse_hex_h256)
        .transpose()?;
    let slot_number = opt_str("slotNumber").map(parse_hex_u64).transpose()?;

    Ok(BlockHeader {
        parent_hash,
        ommers_hash,
        coinbase,
        state_root,
        transactions_root,
        receipts_root,
        logs_bloom,
        difficulty,
        number,
        gas_limit,
        gas_used,
        timestamp,
        extra_data,
        prev_randao,
        nonce,
        base_fee_per_gas,
        withdrawals_root,
        blob_gas_used,
        excess_blob_gas,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
        slot_number,
        ..Default::default()
    })
}

pub fn parse_hex_u64(s: &str) -> Result<u64, ForkError> {
    let trimmed = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 16)
        .map_err(|e| ForkError::InvalidParams(format!("invalid hex u64 '{s}': {e}")))
}

pub fn parse_hex_u256(s: &str) -> Result<U256, ForkError> {
    let trimmed = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if trimmed.is_empty() {
        return Ok(U256::zero());
    }
    U256::from_str_radix(trimmed, 16)
        .map_err(|e| ForkError::InvalidParams(format!("invalid hex U256 '{s}': {e}")))
}

pub fn parse_hex_h256(s: &str) -> Result<H256, ForkError> {
    let trimmed = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    let padded = if trimmed.len() < 64 {
        format!("{trimmed:0>64}")
    } else {
        trimmed.to_string()
    };
    let bytes = hex::decode(&padded)
        .map_err(|e| ForkError::InvalidParams(format!("invalid hex H256 '{s}': {e}")))?;
    if bytes.len() != 32 {
        return Err(ForkError::InvalidParams(format!(
            "H256 expected 32 bytes, got {}",
            bytes.len()
        )));
    }
    Ok(H256::from_slice(&bytes))
}

pub fn parse_hex_address(s: &str) -> Result<Address, ForkError> {
    let trimmed = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    let bytes = hex::decode(trimmed)
        .map_err(|e| ForkError::InvalidParams(format!("invalid hex Address '{s}': {e}")))?;
    if bytes.len() != 20 {
        return Err(ForkError::InvalidParams(format!(
            "Address expected 20 bytes, got {}",
            bytes.len()
        )));
    }
    Ok(Address::from_slice(&bytes))
}

pub fn parse_hex_bytes(s: &str) -> Result<Bytes, ForkError> {
    let trimmed = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    if trimmed.is_empty() {
        return Ok(Bytes::new());
    }
    let normalized = if !trimmed.len().is_multiple_of(2) {
        format!("0{trimmed}")
    } else {
        trimmed.to_string()
    };
    let raw = hex::decode(&normalized)
        .map_err(|e| ForkError::InvalidParams(format!("invalid hex bytes '{s}': {e}")))?;
    Ok(Bytes::from(raw))
}

fn parse_hex_bytes_vec(v: &Value) -> Result<Vec<Bytes>, ForkError> {
    let arr = v
        .as_array()
        .ok_or_else(|| ForkError::RpcIntegrity("expected array of hex byte strings".into()))?;
    arr.iter()
        .map(|item| {
            let s = item
                .as_str()
                .ok_or_else(|| ForkError::RpcIntegrity("proof entry is not a string".into()))?;
            parse_hex_bytes(s)
        })
        .collect()
}

/// Helper to build [`CodeMetadata`] cleanly.
pub fn code_metadata_for(code: &Code) -> CodeMetadata {
    CodeMetadata {
        length: code.len() as u64,
    }
}
