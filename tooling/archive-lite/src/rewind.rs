#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Millisecond `O(log changes)` historical state rewind (`HistoricalStateView`) and read-only
//! historical `LEVM` execution (`ArchiveVmDatabase`), snapshot-consistent across concurrent reorgs.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountState, BlockHeader, ChainConfig, Code, CodeMetadata, GenericTransaction},
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_vm::backends::ExecutionGasCap;
use ethrex_vm::backends::levm::get_max_allowed_gas_limit;
use ethrex_vm::{Evm, EvmError, ExecutionResult, VmDatabase};
use serde::{Deserialize, Serialize};

use crate::error::ArchiveLiteError;
use crate::store::{ArchiveLiteStore, BlockHashLookup, SnapshotLookup};
use crate::types::TipStateReader;

/// Hard upper bound on gas for a single historical `eth_call_at` simulation (50M gas).
pub const MAX_CALL_GAS: u64 = 50_000_000;

/// Per-query / per-call historical rewind telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindStats {
    pub account_lookups: u64,
    pub storage_lookups: u64,
    pub segment_reads: u64,
    pub cache_hits: u64,
    pub tip_fallbacks: u64,
    pub elapsed_us: u64,
}

/// Output of a local historical `LEVM` `eth_call_at` execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoricalCallOutput {
    pub output: Bytes,
    pub gas_used: u64,
    pub stats: RewindStats,
}

/// Historical state query engine combining a live tip state reader (e.g. `EthrexDB v6`) with an
/// [`ArchiveLiteStore`] of compressed reverse state-diff segments.
#[derive(Clone)]
pub struct HistoricalStateView {
    archive: Arc<ArchiveLiteStore>,
    tip: Arc<dyn TipStateReader>,
    chain_config: ChainConfig,
}

impl HistoricalStateView {
    /// Create a new [`HistoricalStateView`] bound to `archive`, `tip`, and `chain_config`.
    pub fn new(
        archive: Arc<ArchiveLiteStore>,
        tip: Arc<dyn TipStateReader>,
        chain_config: ChainConfig,
    ) -> Self {
        Self {
            archive,
            tip,
            chain_config,
        }
    }

    pub fn archive(&self) -> &Arc<ArchiveLiteStore> {
        &self.archive
    }

    pub fn chain_config(&self) -> ChainConfig {
        self.chain_config
    }

    /// Resolve exact historical [`AccountState`] (including exact `storage_root`) at the post-state
    /// of `target_block` in `O(log k)`, atomically validated under a single archive snapshot lock.
    pub fn account_at(
        &self,
        target_block: u64,
        address: Address,
    ) -> Result<Option<AccountState>, ArchiveLiteError> {
        let mut stats = RewindStats::default();
        self.account_at_pinned(target_block, address, None, &mut stats)
    }

    fn account_at_pinned(
        &self,
        target_block: u64,
        address: Address,
        pinned_generation: Option<u64>,
        stats: &mut RewindStats,
    ) -> Result<Option<AccountState>, ArchiveLiteError> {
        let live_tip = self.tip.tip_block_number()?;
        let live_tip_hash = self.tip.tip_block_hash()?;
        stats.account_lookups = stats.account_lookups.saturating_add(1);

        match self.archive.lookup_account_snapshot(
            target_block,
            address,
            live_tip,
            live_tip_hash,
            pinned_generation,
        )? {
            SnapshotLookup::UseTip { generation } => {
                stats.tip_fallbacks = stats.tip_fallbacks.saturating_add(1);
                let val = self.tip.get_account_state(address)?;
                if self.archive.generation()? != generation {
                    return Err(ArchiveLiteError::TipMismatch(
                        "archive generation changed during tip account read".into(),
                    ));
                }
                Ok(val)
            }
            SnapshotLookup::RewindAt {
                generation,
                block_number,
                location,
            } => {
                let (diff, cache_hit) =
                    self.archive
                        .load_block_diff_at(block_number, location, generation)?;
                if cache_hit {
                    stats.cache_hits = stats.cache_hits.saturating_add(1);
                } else {
                    stats.segment_reads = stats.segment_reads.saturating_add(1);
                }
                let prev = diff.lookup_account(address).ok_or_else(|| {
                    ArchiveLiteError::Corruption(format!(
                        "index pointed to block #{block_number} for account {address:#x}, but entry missing in diff"
                    ))
                })?;
                Ok(prev.to_account_state())
            }
        }
    }

    /// Resolve exact historical storage slot value at the post-state of `target_block` in `O(log k)`,
    /// atomically validated under a single archive snapshot lock.
    pub fn storage_at(
        &self,
        target_block: u64,
        address: Address,
        slot: H256,
    ) -> Result<U256, ArchiveLiteError> {
        let mut stats = RewindStats::default();
        self.storage_at_pinned(target_block, address, slot, None, &mut stats)
    }

    fn storage_at_pinned(
        &self,
        target_block: u64,
        address: Address,
        slot: H256,
        pinned_generation: Option<u64>,
        stats: &mut RewindStats,
    ) -> Result<U256, ArchiveLiteError> {
        let live_tip = self.tip.tip_block_number()?;
        let live_tip_hash = self.tip.tip_block_hash()?;
        stats.storage_lookups = stats.storage_lookups.saturating_add(1);

        match self.archive.lookup_storage_snapshot(
            target_block,
            address,
            slot,
            live_tip,
            live_tip_hash,
            pinned_generation,
        )? {
            SnapshotLookup::UseTip { generation } => {
                stats.tip_fallbacks = stats.tip_fallbacks.saturating_add(1);
                let val = self.tip.get_storage_slot(address, slot)?;
                if self.archive.generation()? != generation {
                    return Err(ArchiveLiteError::TipMismatch(
                        "archive generation changed during tip storage read".into(),
                    ));
                }
                Ok(val)
            }
            SnapshotLookup::RewindAt {
                generation,
                block_number,
                location,
            } => {
                let (diff, cache_hit) =
                    self.archive
                        .load_block_diff_at(block_number, location, generation)?;
                if cache_hit {
                    stats.cache_hits = stats.cache_hits.saturating_add(1);
                } else {
                    stats.segment_reads = stats.segment_reads.saturating_add(1);
                }
                diff.lookup_storage(address, slot).ok_or_else(|| {
                    ArchiveLiteError::Corruption(format!(
                        "index pointed to block #{block_number} for slot ({address:#x}, {slot:#x}), but entry missing in diff"
                    ))
                })
            }
        }
    }

    /// Resolve immutable contract bytecode by `code_hash` from the live tip store or archive code
    /// store, cryptographically verifying `keccak256(code) == code_hash` and reconstructing fresh
    /// execution metadata (`JUMPDEST` bitmap) fail-closed from the verified bytes.
    pub fn code_by_hash(&self, code_hash: H256) -> Result<Code, ArchiveLiteError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if let Some(code) = self.tip.get_account_code(code_hash)? {
            let bytes = code.code_bytes();
            let actual = H256(keccak_hash(&bytes));
            if code.hash != code_hash || actual != code_hash {
                return Err(ArchiveLiteError::BytecodeIntegrity(format!(
                    "tip store returned mismatched bytecode for {code_hash:#x} (header hash={:#x}, keccak256={actual:#x})",
                    code.hash
                )));
            }
            return Ok(Code::from_bytecode(bytes, &NativeCrypto));
        }
        if let Some(code) = self.archive.get_code(code_hash)? {
            return Ok(code);
        }
        Err(ArchiveLiteError::BytecodeIntegrity(format!(
            "bytecode for code_hash {code_hash:#x} not found in tip store or archive code store"
        )))
    }

    /// Resolve canonical block hash for `BLOCKHASH` at historical `target_block`.
    ///
    /// Atomically validates `target_block` against the archive range and live tip before resolving.
    /// Returns `H256::zero()` strictly outside the Yellow Paper 256-block window
    /// `[target_block - 256, target_block - 1]`. If an in-window ancestor hash is unavailable from
    /// both the archive and the pinned tip reader, fails closed with [`ArchiveLiteError::BlockOutOfRange`]
    /// rather than silently returning `0x00..00`.
    pub fn block_hash_for_call(
        &self,
        target_block: u64,
        requested_block: u64,
    ) -> Result<H256, ArchiveLiteError> {
        let live_tip = self.tip.tip_block_number()?;
        let live_tip_hash = self.tip.tip_block_hash()?;
        let pinned_gen =
            self.archive
                .validate_snapshot(target_block, live_tip, live_tip_hash, None)?;
        self.block_hash_for_call_pinned(target_block, requested_block, Some(pinned_gen))
    }

    fn block_hash_for_call_pinned(
        &self,
        target_block: u64,
        requested_block: u64,
        pinned_generation: Option<u64>,
    ) -> Result<H256, ArchiveLiteError> {
        if requested_block >= target_block || target_block.saturating_sub(requested_block) > 256 {
            if let Some(expected_gen) = pinned_generation {
                let cur_gen = self.archive.generation()?;
                if cur_gen != expected_gen {
                    return Err(ArchiveLiteError::TipMismatch(format!(
                        "archive generation changed during BLOCKHASH lookup ({expected_gen} -> {cur_gen})"
                    )));
                }
            }
            return Ok(H256::zero());
        }
        match self
            .archive
            .block_hash_snapshot(requested_block, pinned_generation)?
        {
            BlockHashLookup::Found(hash) => Ok(hash),
            BlockHashLookup::NeedTipFallback { generation, anchor } => {
                let resolved = match anchor {
                    Some((base_block, base_hash)) if requested_block < base_block => self
                        .tip
                        .get_ancestor_block_hash(requested_block, base_block, base_hash)?,
                    _ => self.tip.get_canonical_block_hash(requested_block)?,
                };
                if self.archive.generation()? != generation {
                    return Err(ArchiveLiteError::TipMismatch(
                        "archive generation changed during BLOCKHASH ancestor walk".into(),
                    ));
                }
                resolved.ok_or_else(|| {
                    ArchiveLiteError::BlockOutOfRange(format!(
                        "in-window ancestor block hash #{requested_block} unavailable for BLOCKHASH at block #{target_block}"
                    ))
                })
            }
        }
    }

    /// Construct a read-only, generation-pinned [`ArchiveVmDatabase`] at `target_block` for
    /// historical `LEVM` execution.
    pub fn vm_db_at(&self, target_block: u64) -> Result<ArchiveVmDatabase, ArchiveLiteError> {
        let live_tip = self.tip.tip_block_number()?;
        let live_tip_hash = self.tip.tip_block_hash()?;
        let pinned_gen =
            self.archive
                .validate_snapshot(target_block, live_tip, live_tip_hash, None)?;
        Ok(ArchiveVmDatabase::new(
            self.clone(),
            target_block,
            pinned_gen,
        ))
    }

    /// Execute an `eth_call` transaction locally inside pure-Rust `LEVM` against the exact
    /// historical post-state of `target_block` (post-Merge `Paris+` blocks only).
    ///
    /// Pins a single archive generation for the entire execution so concurrent appends or reorgs
    /// fail closed rather than mixing state across forks.
    pub fn eth_call_at(
        &self,
        target_block: u64,
        header: &BlockHeader,
        mut tx: GenericTransaction,
    ) -> Result<HistoricalCallOutput, ArchiveLiteError> {
        let start = Instant::now();
        let live_tip = self.tip.tip_block_number()?;
        let live_tip_hash = self.tip.tip_block_hash()?;
        let pinned_gen =
            self.archive
                .validate_snapshot(target_block, live_tip, live_tip_hash, None)?;

        if header.number != target_block {
            return Err(ArchiveLiteError::InvalidInput(format!(
                "header.number #{} != target_block #{target_block}",
                header.number
            )));
        }
        // Always authenticate `header` hash against either the archived canonical hash OR (when
        // querying the live tip on an empty archive) the pinned live tip hash!
        let expected_hash = match self
            .archive
            .block_hash_snapshot(target_block, Some(pinned_gen))?
        {
            BlockHashLookup::Found(hash) => hash,
            BlockHashLookup::NeedTipFallback { .. } if target_block == live_tip => live_tip_hash,
            BlockHashLookup::NeedTipFallback { .. } => {
                return Err(ArchiveLiteError::BlockOutOfRange(format!(
                    "canonical block hash unavailable for block #{target_block}"
                )));
            }
        };
        let actual_hash = header.compute_block_hash(&NativeCrypto);
        if actual_hash != expected_hash {
            return Err(ArchiveLiteError::InvalidInput(format!(
                "header hash {actual_hash:#x} != canonical hash {expected_hash:#x} for block #{target_block}"
            )));
        }

        if !header.difficulty.is_zero() || header.base_fee_per_gas.is_none() {
            return Err(ArchiveLiteError::InvalidInput(format!(
                "block #{target_block} appears pre-Merge (difficulty={:#x}, baseFeePerGas={:?}); local LEVM eth_call_at supports post-Merge (Paris+) blocks only",
                header.difficulty, header.base_fee_per_gas
            )));
        }
        if let Some(tx_chain_id) = tx.chain_id
            && tx_chain_id != self.chain_config.chain_id
        {
            return Err(ArchiveLiteError::InvalidInput(format!(
                "transaction chainId {tx_chain_id} != configured chainId {}",
                self.chain_config.chain_id
            )));
        }

        let fork = self.chain_config.get_fork(header.timestamp);
        let default_gas =
            get_max_allowed_gas_limit(header.gas_limit, fork).clamp(21_000, MAX_CALL_GAS);
        let gas_limit = match tx.gas {
            Some(g) if g > MAX_CALL_GAS => {
                return Err(ArchiveLiteError::InvalidInput(format!(
                    "requested call gas limit {g} exceeds maximum ceiling {MAX_CALL_GAS}"
                )));
            }
            Some(g) => g,
            None => default_gas,
        };
        tx.gas = Some(gas_limit);

        let vm_db = ArchiveVmDatabase::new(self.clone(), target_block, pinned_gen);
        let mut evm = Evm::new_for_l1_pooled(vm_db.clone(), Arc::new(NativeCrypto));

        let result = match evm.simulate_tx_from_generic(&tx, header, ExecutionGasCap::Lifted) {
            Ok(res) => res,
            Err(evm_err) => {
                if let Some(typed_err) = vm_db.take_error() {
                    return Err(typed_err);
                }
                return Err(ArchiveLiteError::Vm(evm_err.to_string()));
            }
        };

        if let Some(typed_err) = vm_db.take_error() {
            return Err(typed_err);
        }
        // Final generation fence after EVM completion.
        let end_gen = self.archive.generation()?;
        if end_gen != pinned_gen {
            return Err(ArchiveLiteError::TipMismatch(format!(
                "archive generation changed during eth_call_at ({pinned_gen} -> {end_gen})"
            )));
        }

        let mut stats = vm_db.stats_snapshot();
        stats.elapsed_us = start.elapsed().as_micros() as u64;

        match result {
            ExecutionResult::Success {
                output, gas_used, ..
            } => Ok(HistoricalCallOutput {
                output,
                gas_used,
                stats,
            }),
            ExecutionResult::Revert { output, .. } => Err(ArchiveLiteError::Revert {
                reason: decode_revert_reason(&output),
                data: output,
            }),
            ExecutionResult::Halt { reason, .. } => {
                Err(ArchiveLiteError::Vm(format!("EVM halted: {reason}")))
            }
        }
    }
}

/// Read-only, generation-pinned [`VmDatabase`] at `target_block` via [`HistoricalStateView`].
#[derive(Clone)]
pub struct ArchiveVmDatabase {
    view: HistoricalStateView,
    target_block: u64,
    pinned_generation: u64,
    stats: Arc<Mutex<RewindStats>>,
    first_error: Arc<Mutex<Option<ArchiveLiteError>>>,
}

impl ArchiveVmDatabase {
    fn new(view: HistoricalStateView, target_block: u64, pinned_generation: u64) -> Self {
        Self {
            view,
            target_block,
            pinned_generation,
            stats: Arc::new(Mutex::new(RewindStats::default())),
            first_error: Arc::new(Mutex::new(None)),
        }
    }

    pub fn take_error(&self) -> Option<ArchiveLiteError> {
        self.first_error.lock().ok().and_then(|mut g| g.take())
    }

    pub fn stats_snapshot(&self) -> RewindStats {
        self.stats.lock().map(|g| *g).unwrap_or_default()
    }

    fn record_error(&self, err: ArchiveLiteError) -> EvmError {
        let msg = err.to_string();
        if let Ok(mut guard) = self.first_error.lock()
            && guard.is_none()
        {
            *guard = Some(err);
        }
        EvmError::DB(msg)
    }
}

impl VmDatabase for ArchiveVmDatabase {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let mut local = RewindStats::default();
        let res = self
            .view
            .account_at_pinned(
                self.target_block,
                address,
                Some(self.pinned_generation),
                &mut local,
            )
            .map_err(|e| self.record_error(e))?;
        if let Ok(mut s) = self.stats.lock() {
            s.account_lookups = s.account_lookups.saturating_add(local.account_lookups);
            s.segment_reads = s.segment_reads.saturating_add(local.segment_reads);
            s.cache_hits = s.cache_hits.saturating_add(local.cache_hits);
            s.tip_fallbacks = s.tip_fallbacks.saturating_add(local.tip_fallbacks);
        }
        Ok(res)
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let mut local = RewindStats::default();
        let val = self
            .view
            .storage_at_pinned(
                self.target_block,
                address,
                key,
                Some(self.pinned_generation),
                &mut local,
            )
            .map_err(|e| self.record_error(e))?;
        if let Ok(mut s) = self.stats.lock() {
            s.storage_lookups = s.storage_lookups.saturating_add(local.storage_lookups);
            s.segment_reads = s.segment_reads.saturating_add(local.segment_reads);
            s.cache_hits = s.cache_hits.saturating_add(local.cache_hits);
            s.tip_fallbacks = s.tip_fallbacks.saturating_add(local.tip_fallbacks);
        }
        Ok(Some(val))
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        self.view
            .block_hash_for_call_pinned(
                self.target_block,
                block_number,
                Some(self.pinned_generation),
            )
            .map_err(|e| self.record_error(e))
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.view.chain_config())
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        let cur_gen = self
            .view
            .archive()
            .generation()
            .map_err(|e| self.record_error(e))?;
        if cur_gen != self.pinned_generation {
            return Err(self.record_error(ArchiveLiteError::TipMismatch(format!(
                "archive generation changed during bytecode lookup ({} -> {cur_gen})",
                self.pinned_generation
            ))));
        }
        let code = self
            .view
            .code_by_hash(code_hash)
            .map_err(|e| self.record_error(e))?;
        let post_gen = self
            .view
            .archive()
            .generation()
            .map_err(|e| self.record_error(e))?;
        if post_gen != self.pinned_generation {
            return Err(self.record_error(ArchiveLiteError::TipMismatch(format!(
                "archive generation changed during bytecode lookup ({} -> {post_gen})",
                self.pinned_generation
            ))));
        }
        Ok(code)
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        let code = self.get_account_code(code_hash)?;
        Ok(CodeMetadata {
            length: code.len() as u64,
        })
    }
}

fn decode_revert_reason(data: &[u8]) -> String {
    if data.is_empty() {
        return "execution reverted".to_string();
    }
    if data.len() >= 68
        && data[..4] == [0x08, 0xc3, 0x79, 0xa0]
        && let Some(offset_bytes) = data.get(4..36)
        && U256::from_big_endian(offset_bytes) == U256::from(32u64)
        && let Some(len_bytes) = data.get(36..68)
        && let Ok(len) = usize::try_from(U256::from_big_endian(len_bytes))
        && let Some(end) = 68usize.checked_add(len)
        && let Some(msg_bytes) = data.get(68..end)
        && let Ok(msg) = std::str::from_utf8(msg_bytes)
    {
        return format!("execution reverted: {msg}");
    }
    if data.len() >= 36
        && data[..4] == [0x4e, 0x48, 0x7b, 0x71]
        && let Some(code_bytes) = data.get(4..36)
    {
        return format!(
            "execution reverted: panic code {:#x}",
            U256::from_big_endian(code_bytes)
        );
    }
    format!("execution reverted: 0x{}", hex::encode(data))
}
