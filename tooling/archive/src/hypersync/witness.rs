//! Pillar 1: Instant Virtual Archive — cryptographically verified remote historical state view
//! and authenticated witness protocol.
//!
//! Every account, storage slot, absence proof, and bytecode fetched from a remote witness provider
//! is independently verified against the canonical block's `state_root` (anchored to Ethereum
//! consensus) BEFORE being cached or returned to local EVM execution (`eth_call` / `eth_getProof`).
//! A malicious provider can slow or refuse requests, but can never forge state values or proofs.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, BlockNumber},
    utils::keccak,
};
use ethrex_rlp::decode::RLPDecode;
use ethrex_storage::{Store, archive::HistoricalStateView, error::StoreError};
use ethrex_trie::EMPTY_TRIE_HASH;
use serde::{Deserialize, Serialize};

use crate::verify::prove_path;

/// Default bounded in-memory verified state entries kept per [`VerifiedWitnessCache`].
pub const DEFAULT_VERIFIED_CACHE_CAPACITY: usize = 65_536;

/// Request for an authenticated historical account + storage witness at `(block_number, state_root)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalWitnessRequest {
    pub block_number: BlockNumber,
    pub state_root: H256,
    pub address: Address,
    /// Storage keys (unhashed) whose proofs are requested alongside the account proof.
    pub storage_keys: Vec<H256>,
    /// Whether to include contract bytecode when `code_hash != EMPTY_KECCAK_HASH`.
    pub include_code: bool,
}

/// Cryptographically verifiable EIP-1186 witness returned by a witness provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoricalWitnessResponse {
    pub block_number: BlockNumber,
    pub address: Address,
    /// Raw RLP-encoded MPT nodes from `state_root` down to `keccak(address)`.
    pub account_proof: Vec<Vec<u8>>,
    /// Per requested storage key: `(storage_key, raw RLP MPT nodes from storage_root)`.
    pub storage_proofs: Vec<(H256, Vec<Vec<u8>>)>,
    /// Optional raw contract bytecode (independently verified against `keccak(code) == code_hash`).
    pub code: Option<Vec<u8>>,
}

/// Verified outcome extracted from a [`HistoricalWitnessResponse`].
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedWitness {
    pub account: Option<AccountState>,
    pub storage_slots: Vec<(H256, Option<U256>)>,
    pub code: Option<Vec<u8>>,
}

/// Independently verifies a [`HistoricalWitnessResponse`] against `expected_state_root` from raw
/// proof bytes alone (zero trust in the provider).
///
/// Enforces:
/// 1. Account proof verifies against `expected_state_root` for `keccak(address)` (supporting both
///    inclusion and explicit exclusion `None`).
/// 2. If the account does not exist or has `storage_root == EMPTY_TRIE_HASH`, every requested
///    storage slot resolves to `None` without trusting arbitrary remote values.
/// 3. For existing accounts with non-empty storage, every storage proof verifies against the
///    cryptographically proven `account.storage_root` for `keccak(storage_key)`.
/// 4. If `code` is supplied, `keccak(code)` MUST equal the proven `account.code_hash`.
pub fn verify_historical_witness(
    expected_state_root: H256,
    expected_address: Address,
    requested_slots: &[H256],
    response: &HistoricalWitnessResponse,
) -> Result<VerifiedWitness, StoreError> {
    if response.address != expected_address {
        return Err(StoreError::Custom(format!(
            "witness address mismatch: expected {expected_address:#x}, got {:#x}",
            response.address
        )));
    }
    let hashed_addr = keccak(expected_address.to_fixed_bytes());
    let proven_acct_rlp = prove_path(
        expected_state_root,
        hashed_addr.as_bytes(),
        &response.account_proof,
    )
    .map_err(|e| StoreError::Custom(format!("invalid account MPT witness: {e}")))?;

    let account = proven_acct_rlp
        .map(|bytes| AccountState::decode(&bytes).map_err(StoreError::from))
        .transpose()?;

    // Verify optional bytecode against proven `code_hash`.
    let verified_code = match (&account, &response.code) {
        (Some(acct), Some(code)) => {
            let actual_hash = keccak(code);
            if actual_hash != acct.code_hash {
                return Err(StoreError::Custom(format!(
                    "witness bytecode hash mismatch for {expected_address:#x}: expected {:#x}, got {actual_hash:#x}",
                    acct.code_hash
                )));
            }
            Some(code.clone())
        }
        (None, Some(code)) if !code.is_empty() => {
            return Err(StoreError::Custom(format!(
                "witness supplied non-empty bytecode for absent account {expected_address:#x}"
            )));
        }
        _ => None,
    };

    // Index returned storage proofs by storage key.
    let mut proof_map: HashMap<H256, &[Vec<u8>]> =
        HashMap::with_capacity(response.storage_proofs.len());
    for (slot_key, nodes) in &response.storage_proofs {
        proof_map.insert(*slot_key, nodes.as_slice());
    }

    let mut verified_slots = Vec::with_capacity(requested_slots.len());
    for &slot_key in requested_slots {
        let val = match &account {
            None => None,
            Some(acct) if acct.storage_root == EMPTY_TRIE_HASH => None,
            Some(acct) => {
                let nodes = proof_map.get(&slot_key).ok_or_else(|| {
                    StoreError::Custom(format!(
                        "witness omitted required storage proof for {expected_address:#x} slot {slot_key:#x}"
                    ))
                })?;
                let hashed_slot = keccak(slot_key.to_fixed_bytes());
                let raw = prove_path(acct.storage_root, hashed_slot.as_bytes(), nodes).map_err(
                    |e| {
                        StoreError::Custom(format!(
                            "invalid storage MPT witness for {expected_address:#x} slot {slot_key:#x}: {e}"
                        ))
                    },
                )?;
                raw.map(|b| U256::decode(&b).map_err(StoreError::from))
                    .transpose()?
            }
        };
        verified_slots.push((slot_key, val));
    }

    Ok(VerifiedWitness {
        account,
        storage_slots: verified_slots,
        code: verified_code,
    })
}

/// Abstract provider of untrusted historical state witnesses (local archive, HTTP mirror, or
/// multi-provider failover pool). Every response MUST be verified by [`verify_historical_witness`].
pub trait WitnessProvider: Send + Sync {
    fn fetch_witness(
        &self,
        req: &HistoricalWitnessRequest,
    ) -> Result<HistoricalWitnessResponse, StoreError>;
}

/// Multi-provider failover wrapper that tries providers in priority order and rejects any provider
/// returning a cryptographically invalid witness by failing over to the next provider.
pub struct FailoverWitnessProvider {
    providers: Vec<Arc<dyn WitnessProvider>>,
}

impl FailoverWitnessProvider {
    pub fn new(providers: Vec<Arc<dyn WitnessProvider>>) -> Result<Self, StoreError> {
        if providers.is_empty() {
            return Err(StoreError::Custom(
                "FailoverWitnessProvider requires at least one provider".into(),
            ));
        }
        Ok(Self { providers })
    }

    /// Fetches and cryptographically verifies a witness across providers with automatic failover
    /// on transport failure OR cryptographic proof forgery.
    pub fn fetch_verified(
        &self,
        req: &HistoricalWitnessRequest,
    ) -> Result<VerifiedWitness, StoreError> {
        let mut last_err = String::new();
        for (idx, provider) in self.providers.iter().enumerate() {
            match provider.fetch_witness(req) {
                Ok(resp) => match verify_historical_witness(
                    req.state_root,
                    req.address,
                    &req.storage_keys,
                    &resp,
                ) {
                    Ok(verified) => return Ok(verified),
                    Err(e) => {
                        last_err =
                            format!("provider[{idx}] returned invalid cryptographic witness: {e}");
                    }
                },
                Err(e) => {
                    last_err = format!("provider[{idx}] transport error: {e}");
                }
            }
        }
        Err(StoreError::Custom(format!(
            "all {} witness providers failed for block {} addr {:#x}: {last_err}",
            self.providers.len(),
            req.block_number,
            req.address
        )))
    }
}

/// Provider serving historical witnesses directly from a local archived [`Store`] (used both for
/// provider-side RPC/HTTP witness endpoints and deterministic integration testing).
pub struct LocalStoreWitnessProvider {
    store: Store,
}

impl LocalStoreWitnessProvider {
    pub fn new(store: Store) -> Self {
        Self { store }
    }
}

impl WitnessProvider for LocalStoreWitnessProvider {
    fn fetch_witness(
        &self,
        req: &HistoricalWitnessRequest,
    ) -> Result<HistoricalWitnessResponse, StoreError> {
        let tries = self
            .store
            .tries_at(req.block_number, req.state_root)?
            .ok_or_else(|| {
                StoreError::Custom(format!(
                    "local archive has no historical tries at block {} (state {:#x})",
                    req.block_number, req.state_root
                ))
            })?;
        let state_trie = tries.state_trie()?.ok_or_else(|| {
            StoreError::Custom(format!(
                "local archive cannot open state trie at block {} (state {:#x})",
                req.block_number, req.state_root
            ))
        })?;
        let hashed_addr = keccak(req.address.to_fixed_bytes());
        let account_proof = state_trie
            .get_proof(hashed_addr.as_bytes())
            .map_err(|e| StoreError::Custom(format!("account proof generation failed: {e}")))?;
        let proven_acct = prove_path(req.state_root, hashed_addr.as_bytes(), &account_proof)
            .map_err(|e| StoreError::Custom(format!("local account proof self-check failed: {e}")))?
            .map(|b| AccountState::decode(&b).map_err(StoreError::from))
            .transpose()?;

        let mut storage_proofs = Vec::with_capacity(req.storage_keys.len());
        if let Some(ref acct) = proven_acct
            && acct.storage_root != EMPTY_TRIE_HASH
            && !req.storage_keys.is_empty()
        {
            let storage_trie = tries
                .storage_trie(hashed_addr, acct.storage_root)?
                .ok_or_else(|| {
                    StoreError::Custom(format!(
                        "local archive cannot open storage trie for {:#x} at block {}",
                        req.address, req.block_number
                    ))
                })?;
            for &slot_key in &req.storage_keys {
                let hashed_slot = keccak(slot_key.to_fixed_bytes());
                let sp = storage_trie
                    .get_proof(hashed_slot.as_bytes())
                    .map_err(|e| StoreError::Custom(format!("storage proof failed: {e}")))?;
                storage_proofs.push((slot_key, sp));
            }
        }
        let code = if req.include_code {
            if let Some(ref acct) = proven_acct {
                self.store
                    .get_account_code(acct.code_hash)?
                    .map(|c| c.code().to_vec())
            } else {
                None
            }
        } else {
            None
        };
        Ok(HistoricalWitnessResponse {
            block_number: req.block_number,
            address: req.address,
            account_proof,
            storage_proofs,
            code,
        })
    }
}

/// Bounded FIFO/LRU-style cache of cryptographically verified historical accounts, storage slots,
/// and bytecodes (shared across RPC requests for instant warm responses).
pub struct VerifiedWitnessCache {
    capacity: usize,
    inner: Mutex<VerifiedCacheInner>,
}

#[derive(Default)]
struct VerifiedCacheInner {
    accounts: HashMap<(H256, Address), Option<AccountState>>,
    account_order: VecDeque<(H256, Address)>,
    slots: HashMap<(H256, Address, H256), Option<U256>>,
    slot_order: VecDeque<(H256, Address, H256)>,
    codes: HashMap<H256, Vec<u8>>,
    hits: u64,
    misses: u64,
}

impl VerifiedWitnessCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(64),
            inner: Mutex::new(VerifiedCacheInner::default()),
        }
    }

    pub fn get_account(&self, state_root: H256, address: Address) -> Option<Option<AccountState>> {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(v) = g.accounts.get(&(state_root, address)).cloned() {
            g.hits += 1;
            Some(v)
        } else {
            g.misses += 1;
            None
        }
    }

    pub fn insert_account(&self, state_root: H256, address: Address, val: Option<AccountState>) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (state_root, address);
        if !g.accounts.contains_key(&key) {
            if g.account_order.len() >= self.capacity
                && let Some(old) = g.account_order.pop_front()
            {
                g.accounts.remove(&old);
            }
            g.account_order.push_back(key);
        }
        g.accounts.insert(key, val);
    }

    pub fn get_slot(&self, state_root: H256, address: Address, slot: H256) -> Option<Option<U256>> {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(v) = g.slots.get(&(state_root, address, slot)).cloned() {
            g.hits += 1;
            Some(v)
        } else {
            g.misses += 1;
            None
        }
    }

    pub fn insert_slot(&self, state_root: H256, address: Address, slot: H256, val: Option<U256>) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (state_root, address, slot);
        if !g.slots.contains_key(&key) {
            if g.slot_order.len() >= self.capacity
                && let Some(old) = g.slot_order.pop_front()
            {
                g.slots.remove(&old);
            }
            g.slot_order.push_back(key);
        }
        g.slots.insert(key, val);
    }

    pub fn insert_verified_code(&self, code_hash: H256, code: Vec<u8>) {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.codes.len() < self.capacity {
            g.codes.insert(code_hash, code);
        }
    }

    pub fn get_verified_code(&self, code_hash: H256) -> Option<Vec<u8>> {
        let g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.codes.get(&code_hash).cloned()
    }

    pub fn stats(&self) -> (u64, u64) {
        let g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (g.hits, g.misses)
    }
}

/// [`HistoricalStateView`] backed by an untrusted remote witness provider whose every response is
/// verified cryptographically against `(block_number, state_root)` before caching or returning.
pub struct RemoteVerifiedHistoricalStateView {
    block_number: BlockNumber,
    state_root: H256,
    provider: Arc<FailoverWitnessProvider>,
    cache: Arc<VerifiedWitnessCache>,
}

impl RemoteVerifiedHistoricalStateView {
    pub fn new(
        block_number: BlockNumber,
        state_root: H256,
        provider: Arc<FailoverWitnessProvider>,
        cache: Arc<VerifiedWitnessCache>,
    ) -> Self {
        Self {
            block_number,
            state_root,
            provider,
            cache,
        }
    }

    /// Fetches and cryptographically verifies bytecode for `address` against `state_root`.
    pub fn verified_code_at(&self, address: Address) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(acct) = self.account_state(address)? else {
            return Ok(None);
        };
        if let Some(code) = self.cache.get_verified_code(acct.code_hash) {
            return Ok(Some(code));
        }
        let req = HistoricalWitnessRequest {
            block_number: self.block_number,
            state_root: self.state_root,
            address,
            storage_keys: Vec::new(),
            include_code: true,
        };
        let verified = self.provider.fetch_verified(&req)?;
        if let Some(code) = verified.code {
            self.cache
                .insert_verified_code(acct.code_hash, code.clone());
            return Ok(Some(code));
        }
        Ok(None)
    }
}

impl HistoricalStateView for RemoteVerifiedHistoricalStateView {
    fn account_state(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        if let Some(cached) = self.cache.get_account(self.state_root, address) {
            return Ok(cached);
        }
        let req = HistoricalWitnessRequest {
            block_number: self.block_number,
            state_root: self.state_root,
            address,
            storage_keys: Vec::new(),
            include_code: false,
        };
        let verified = self.provider.fetch_verified(&req)?;
        self.cache
            .insert_account(self.state_root, address, verified.account);
        Ok(verified.account)
    }

    fn account_info(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        self.account_state(address)
    }

    fn storage_at(&self, address: Address, storage_key: H256) -> Result<Option<U256>, StoreError> {
        if let Some(cached) = self.cache.get_slot(self.state_root, address, storage_key) {
            return Ok(cached);
        }
        let req = HistoricalWitnessRequest {
            block_number: self.block_number,
            state_root: self.state_root,
            address,
            storage_keys: vec![storage_key],
            include_code: false,
        };
        let verified = self.provider.fetch_verified(&req)?;
        self.cache
            .insert_account(self.state_root, address, verified.account);
        let val = verified
            .storage_slots
            .into_iter()
            .next()
            .and_then(|(_, v)| v);
        self.cache
            .insert_slot(self.state_root, address, storage_key, val);
        Ok(val)
    }
}

/// Hybrid [`HistoricalStateView`] routing each account query to 100% local verified storage when
/// its first-nibble shard (`0x0..0xF`) has been promoted, and falling back seamlessly to
/// [`RemoteVerifiedHistoricalStateView`] for shards still downloading/verifying in background.
pub struct HybridHyperSyncView {
    local: Option<Box<dyn HistoricalStateView>>,
    remote: Arc<RemoteVerifiedHistoricalStateView>,
    verified_local_shards_mask: u16,
}

impl HybridHyperSyncView {
    pub fn new(
        local: Option<Box<dyn HistoricalStateView>>,
        remote: Arc<RemoteVerifiedHistoricalStateView>,
        verified_local_shards_mask: u16,
    ) -> Self {
        Self {
            local,
            remote,
            verified_local_shards_mask,
        }
    }

    #[inline]
    fn route_local(&self, address: Address) -> bool {
        if self.local.is_none() {
            return false;
        }
        let hashed = keccak(address.to_fixed_bytes());
        let first_nibble = hashed.as_bytes()[0] >> 4;
        (self.verified_local_shards_mask & (1u16 << first_nibble)) != 0
    }
}

impl HistoricalStateView for HybridHyperSyncView {
    fn account_state(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        if self.route_local(address)
            && let Some(ref local) = self.local
        {
            return local.account_state(address);
        }
        self.remote.account_state(address)
    }

    fn account_info(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        if self.route_local(address)
            && let Some(ref local) = self.local
        {
            return local.account_info(address);
        }
        self.remote.account_info(address)
    }

    fn storage_at(&self, address: Address, storage_key: H256) -> Result<Option<U256>, StoreError> {
        if self.route_local(address)
            && let Some(ref local) = self.local
        {
            return local.storage_at(address, storage_key);
        }
        self.remote.storage_at(address, storage_key)
    }
}
