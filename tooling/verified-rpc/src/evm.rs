#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Trustless local `eth_call` execution inside pure-Rust `LEVM` backed by [`VerifiedRpcClient`].
//!
//! Every account, storage slot, contract bytecode, and `BLOCKHASH` ancestor touched during
//! execution is demand-fetched from the untrusted upstream RPC and cryptographically verified
//! against the trusted block header before being handed to `LEVM`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountState, ChainConfig, Code, CodeMetadata, GenericTransaction},
};
use ethrex_crypto::NativeCrypto;
use ethrex_vm::backends::ExecutionGasCap;
use ethrex_vm::backends::levm::get_max_allowed_gas_limit;
use ethrex_vm::{Evm, EvmError, ExecutionResult, VmDatabase};
use serde::{Deserialize, Serialize};

use crate::client::{ProofCounters, ProofSummary, VerifiedRpcClient};
use crate::error::VerifiedRpcError;

/// Maximum gas limit accepted for a single local `verified_call` simulation (50M gas).
pub const MAX_CALL_GAS: u64 = 50_000_000;

/// Result of a trustless local [`VerifiedRpcClient::verified_call`] execution inside `LEVM`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedCallOutput {
    pub output: Bytes,
    pub gas_used: u64,
    pub proof_summary: ProofSummary,
}

/// [`VmDatabase`] implementation backed by [`VerifiedRpcClient`].
///
/// Demand-fetches and cryptographically verifies every touched account, storage slot, bytecode,
/// and `BLOCKHASH` ancestor on the fly, preserving the exact typed [`VerifiedRpcError`] on any
/// verification failure.
#[derive(Clone)]
pub struct VerifiedVmDatabase {
    client: VerifiedRpcClient,
    /// Per-execution verified `code_hash -> Address` mapping so shared cache eviction cannot
    /// break bytecode lookups mid-call.
    local_code_owners: Arc<Mutex<HashMap<H256, Address>>>,
    first_error: Arc<Mutex<Option<VerifiedRpcError>>>,
}

impl VerifiedVmDatabase {
    pub fn new(client: VerifiedRpcClient) -> Self {
        Self {
            client,
            local_code_owners: Arc::new(Mutex::new(HashMap::new())),
            first_error: Arc::new(Mutex::new(None)),
        }
    }

    /// Take the first typed [`VerifiedRpcError`] recorded during EVM execution, if any.
    pub fn take_error(&self) -> Option<VerifiedRpcError> {
        self.first_error.lock().ok().and_then(|mut g| g.take())
    }

    fn record_error(&self, err: VerifiedRpcError) -> EvmError {
        let msg = err.to_string();
        if let Ok(mut guard) = self.first_error.lock()
            && guard.is_none()
        {
            *guard = Some(err);
        }
        EvmError::DB(msg)
    }
}

impl VmDatabase for VerifiedVmDatabase {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let acct = self
            .client
            .verified_get_account(address)
            .map_err(|e| self.record_error(e))?;
        if let Some(a) = acct
            && a.code_hash != *EMPTY_KECCAK_HASH
            && let Ok(mut owners) = self.local_code_owners.lock()
        {
            owners.insert(a.code_hash, address);
        }
        Ok(acct)
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        self.client
            .verified_get_storage_at(address, key)
            .map(Some)
            .map_err(|e| self.record_error(e))
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        self.client
            .verified_get_block_hash(block_number)
            .map_err(|e| self.record_error(e))
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.client.chain_config())
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        let owner_hint = self
            .local_code_owners
            .lock()
            .ok()
            .and_then(|m| m.get(&code_hash).copied());
        self.client
            .verified_get_code_by_hash_with_hint(code_hash, owner_hint)
            .map_err(|e| self.record_error(e))
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        let code = self.get_account_code(code_hash)?;
        Ok(CodeMetadata {
            length: code.len() as u64,
        })
    }

    fn peek_account_code(&self, code_hash: H256) -> Option<Code> {
        self.client.peek_cached_code(code_hash)
    }
}

pub(crate) fn execute_verified_call(
    client: VerifiedRpcClient,
    mut tx: GenericTransaction,
) -> Result<VerifiedCallOutput, VerifiedRpcError> {
    if !client.is_header_authenticated() {
        return Err(VerifiedRpcError::HeaderMismatch(
            "verified_call requires an authenticated block header (--block-hash); state-root-only clients do not authenticate timestamp, coinbase, prev_randao, gas_limit, or parent_hash".into(),
        ));
    }
    let header = client.header().clone();
    // LEVM's fork selector starts at post-Merge Paris; reject pre-Merge headers (non-zero PoW
    // difficulty or missing EIP-1559 base_fee_per_gas) so historical pre-Merge calls cannot
    // silently execute under Paris rules (e.g., EIP-4399 PREVRANDAO vs DIFFICULTY).
    if !header.difficulty.is_zero() || header.base_fee_per_gas.is_none() {
        return Err(VerifiedRpcError::InvalidInput(format!(
            "block #{} is pre-Merge (difficulty={:#x}, baseFeePerGas={:?}); local LEVM verified_call supports post-Merge (Paris+) blocks only",
            header.number, header.difficulty, header.base_fee_per_gas
        )));
    }
    if let Some(tx_chain_id) = tx.chain_id
        && tx_chain_id != client.chain_config().chain_id
    {
        return Err(VerifiedRpcError::InvalidInput(format!(
            "transaction chainId {tx_chain_id} does not match configured chainId {}",
            client.chain_config().chain_id
        )));
    }
    let fork = client.chain_config().get_fork(header.timestamp);
    let fork_max_gas = get_max_allowed_gas_limit(header.gas_limit, fork);
    let default_gas = fork_max_gas.clamp(21_000, MAX_CALL_GAS);
    let gas_limit = match tx.gas {
        Some(g) if g > MAX_CALL_GAS => {
            return Err(VerifiedRpcError::InvalidInput(format!(
                "requested call gas limit {g} exceeds maximum ceiling {MAX_CALL_GAS}"
            )));
        }
        Some(g) => g,
        None => default_gas,
    };
    tx.gas = Some(gas_limit);

    let call_counters = Arc::new(Mutex::new(ProofCounters::default()));
    let scoped_client = client.with_call_counters(Arc::clone(&call_counters));
    let vm_db = VerifiedVmDatabase::new(scoped_client);
    let mut evm = Evm::new_for_l1_pooled(vm_db.clone(), Arc::new(NativeCrypto));

    let result = match evm.simulate_tx_from_generic(&tx, &header, ExecutionGasCap::Lifted) {
        Ok(res) => res,
        Err(evm_err) => {
            if let Some(typed_err) = vm_db.take_error() {
                return Err(typed_err);
            }
            return Err(VerifiedRpcError::Vm(evm_err.to_string()));
        }
    };

    // Defense-in-depth: never accept an EVM outcome if any DB verification call errored.
    if let Some(typed_err) = vm_db.take_error() {
        return Err(typed_err);
    }

    let proof_summary = call_counters
        .lock()
        .map(|c| c.to_summary())
        .unwrap_or_default();

    match result {
        ExecutionResult::Success {
            output, gas_used, ..
        } => Ok(VerifiedCallOutput {
            output,
            gas_used,
            proof_summary,
        }),
        ExecutionResult::Revert { output, .. } => Err(VerifiedRpcError::Revert {
            reason: decode_revert_reason(&output),
            data: output,
        }),
        ExecutionResult::Halt { reason, .. } => {
            Err(VerifiedRpcError::Vm(format!("EVM halted: {reason}")))
        }
    }
}

/// Decode standard Solidity `Error(string)` and `Panic(uint256)` revert payloads for diagnostics.
pub fn decode_revert_reason(data: &[u8]) -> String {
    if data.is_empty() {
        return "execution reverted".to_string();
    }
    // Error(string) selector = 0x08c379a0
    if data.len() >= 68
        && data[..4] == [0x08, 0xc3, 0x79, 0xa0]
        && let Some(offset_bytes) = data.get(4..36)
    {
        let offset = U256::from_big_endian(offset_bytes);
        if offset == U256::from(32u64)
            && let Some(len_bytes) = data.get(36..68)
        {
            let len_u256 = U256::from_big_endian(len_bytes);
            if let Ok(len) = usize::try_from(len_u256)
                && let Some(end) = 68usize.checked_add(len)
                && let Some(msg_bytes) = data.get(68..end)
                && let Ok(msg) = std::str::from_utf8(msg_bytes)
            {
                return format!("execution reverted: {msg}");
            }
        }
    }
    // Panic(uint256) selector = 0x4e487b71
    if data.len() >= 36
        && data[..4] == [0x4e, 0x48, 0x7b, 0x71]
        && let Some(code_bytes) = data.get(4..36)
    {
        let code = U256::from_big_endian(code_bytes);
        return format!("execution reverted: panic code {code:#x}");
    }
    format!("execution reverted: 0x{}", hex::encode(data))
}
