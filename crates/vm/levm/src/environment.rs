use ethrex_common::{
    Address, H256, U256,
    types::{BlockHeader, ChainConfig, Fork, ForkBlobSchedule},
};

use crate::constants::{
    BLOB_BASE_FEE_UPDATE_FRACTION, BLOB_BASE_FEE_UPDATE_FRACTION_PRAGUE, MAX_BLOB_COUNT,
    MAX_BLOB_COUNT_ELECTRA, TARGET_BLOB_GAS_PER_BLOCK, TARGET_BLOB_GAS_PER_BLOCK_PECTRA,
};
use ethrex_common::seeded_hash::{SeededHashMap, SeededState};

/// Number of inline slots stored directly in [`TransientStorage`] before spilling to a
/// seeded hash map. Covers >99% of Mainnet transactions (reentrancy locks, Uniswap v4
/// flash-accounting deltas, permit/hook slots) with zero heap allocation and zero hashing.
pub(crate) const TRANSIENT_INLINE_CAP: usize = 8;
/// Sentinel indicating the storage previously spilled to `overflow`, but rollback/removal has
/// emptied `overflow`. `TLOAD` returns zero without probing `overflow`, while `TSTORE` inserts
/// directly into the already-allocated `overflow` map without repeating the 8-entry inline
/// migration on repeated spill-and-revert cycles.
pub(crate) const TRANSIENT_SPILLED_EMPTY: u8 = u8::MAX - 1;
const TRANSIENT_SPILLED: u8 = u8::MAX;

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct TransientInlineEntry {
    pub(crate) address: Address,
    pub(crate) key: U256,
    pub(crate) value: U256,
    pub(crate) journal_epoch: u32,
}

/// [EIP-1153]: https://eips.ethereum.org/EIPS/eip-1153#reference-implementation
///
/// Hybrid transient storage: stores up to 8 distinct `(Address, U256)` entries inline with
/// per-entry `journal_epoch` deduplication, lazily spilling to a seeded `SeededHashMap` on the
/// 9th distinct key so adversarial contracts cannot degrade lookup time.
#[derive(Debug, Clone)]
pub struct TransientStorage {
    pub(crate) inline: [TransientInlineEntry; TRANSIENT_INLINE_CAP],
    /// `0..=TRANSIENT_INLINE_CAP` while inline; `TRANSIENT_SPILLED` (`u8::MAX`) while spilled with
    /// live entries in `overflow`; `TRANSIENT_SPILLED_EMPTY` (`u8::MAX - 1`) after rollback or
    /// removal empties `overflow` (so `TLOAD` returns zero directly without `op_tload_lookup`
    /// while subsequent `TSTORE`s write straight into `overflow` without re-migrating 8 inline
    /// entries). Reset to `0` on `clear()`.
    pub(crate) inline_len: u8,
    overflow: SeededHashMap<(Address, U256), (U256, u32)>,
}

impl Default for TransientStorage {
    #[inline]
    fn default() -> Self {
        Self {
            inline: [TransientInlineEntry::default(); TRANSIENT_INLINE_CAP],
            inline_len: 0,
            overflow: SeededHashMap::default(),
        }
    }
}

impl TransientStorage {
    #[inline]
    pub fn hasher(&self) -> &SeededState {
        self.overflow.hasher()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        if self.inline_len == 0 || self.inline_len == TRANSIENT_SPILLED_EMPTY {
            return true;
        }
        if self.inline_len == TRANSIENT_SPILLED {
            return self.overflow.is_empty();
        }
        false
    }

    #[inline(always)]
    pub fn is_inline(&self) -> bool {
        self.inline_len < TRANSIENT_SPILLED_EMPTY
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.overflow.capacity()
    }

    #[inline]
    pub fn clear(&mut self) {
        self.inline_len = 0;
        if !self.overflow.is_empty() {
            self.overflow.clear();
        }
    }

    #[inline]
    pub fn shrink_to(&mut self, min_capacity: usize) {
        self.overflow.shrink_to(min_capacity);
    }

    /// Reads the value for `(address, key)`, or `U256::zero()` if absent.
    #[inline(always)]
    pub fn get_value(&self, address: &Address, key: &U256) -> U256 {
        let len = self.inline_len;
        if len == 0 || len == TRANSIENT_SPILLED_EMPTY {
            return U256::zero();
        }
        if len < TRANSIENT_SPILLED_EMPTY {
            let n = usize::from(len).min(TRANSIENT_INLINE_CAP);
            #[expect(clippy::indexing_slicing, reason = "n <= TRANSIENT_INLINE_CAP")]
            for entry in &self.inline[..n] {
                if entry.key == *key && entry.address == *address {
                    return entry.value;
                }
            }
            return U256::zero();
        }
        self.get_overflow(address, key)
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn get_overflow(&self, address: &Address, key: &U256) -> U256 {
        self.overflow
            .get(&(*address, *key))
            .map(|(v, _)| *v)
            .unwrap_or_default()
    }

    /// Fast inline-only write with `journal_epoch` deduplication.
    ///
    /// Returns `Some(undo_entry)` when handled inline (`undo_entry` is `Some(prev)` if the caller
    /// must push `((address, key), prev)` to `transient_journal`, or `None` if no journal push is
    /// needed because the write was a no-op or already journaled in `epoch`).
    /// Returns `None` when spilled (or about to spill on a 9th key) so the caller delegates to
    /// [`Self::set_slow`].
    #[inline(always)]
    pub(crate) fn try_set_inline(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
        record_journal: bool,
        epoch: u32,
    ) -> Option<Option<Option<U256>>> {
        let len = self.inline_len;
        if len >= TRANSIENT_SPILLED_EMPTY {
            return None;
        }
        let n = usize::from(len).min(TRANSIENT_INLINE_CAP);
        #[expect(clippy::indexing_slicing, reason = "n <= TRANSIENT_INLINE_CAP")]
        for entry in &mut self.inline[..n] {
            if entry.key == key && entry.address == address {
                let prev = entry.value;
                if prev == value {
                    return Some(None);
                }
                entry.value = value;
                if record_journal {
                    if epoch != u32::MAX && entry.journal_epoch == epoch {
                        return Some(None);
                    }
                    entry.journal_epoch = epoch;
                    return Some(Some(Some(prev)));
                }
                return Some(None);
            }
        }
        // Key absent: writing zero is an observable no-op (absent reads as zero).
        if value.is_zero() {
            return Some(None);
        }
        if n < TRANSIENT_INLINE_CAP {
            #[expect(clippy::indexing_slicing, reason = "n < TRANSIENT_INLINE_CAP")]
            {
                self.inline[n] = TransientInlineEntry {
                    address,
                    key,
                    value,
                    journal_epoch: if record_journal { epoch } else { 0 },
                };
            }
            // Safe: n < TRANSIENT_INLINE_CAP (8) < u8::MAX.
            #[expect(clippy::arithmetic_side_effects, reason = "len < 8")]
            {
                self.inline_len = len + 1;
            }
            return Some(if record_journal { Some(None) } else { None });
        }
        // 9th distinct key: spill to overflow map in `set_slow`.
        None
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn set_slow(
        &mut self,
        address: Address,
        key: U256,
        value: U256,
        record_journal: bool,
        epoch: u32,
    ) -> Option<Option<U256>> {
        if self.inline_len < TRANSIENT_SPILLED_EMPTY {
            self.spill_inline_to_overflow();
        }
        match self.overflow.entry((address, key)) {
            std::collections::hash_map::Entry::Occupied(mut occ) => {
                let (cur_val, cur_epoch) = occ.get_mut();
                let prev = *cur_val;
                if prev == value {
                    return None;
                }
                *cur_val = value;
                if record_journal {
                    if epoch != u32::MAX && *cur_epoch == epoch {
                        return None;
                    }
                    *cur_epoch = epoch;
                    Some(Some(prev))
                } else {
                    None
                }
            }
            std::collections::hash_map::Entry::Vacant(vac) => {
                if value.is_zero() {
                    return None;
                }
                vac.insert((value, if record_journal { epoch } else { 0 }));
                self.inline_len = TRANSIENT_SPILLED;
                if record_journal { Some(None) } else { None }
            }
        }
    }

    fn spill_inline_to_overflow(&mut self) {
        let n = usize::from(self.inline_len).min(TRANSIENT_INLINE_CAP);
        if self.overflow.capacity() < 16 {
            self.overflow.reserve(16);
        }
        #[expect(clippy::indexing_slicing, reason = "n <= TRANSIENT_INLINE_CAP")]
        for entry in &self.inline[..n] {
            self.overflow.insert(
                (entry.address, entry.key),
                (entry.value, entry.journal_epoch),
            );
        }
        self.inline_len = TRANSIENT_SPILLED;
    }

    /// Restores a key to `value` (with `journal_epoch = 0`) during checkpoint rollback.
    #[inline]
    pub(crate) fn restore_entry(&mut self, key: (Address, U256), prev: Option<U256>) {
        if self.inline_len < TRANSIENT_SPILLED_EMPTY {
            let n = usize::from(self.inline_len).min(TRANSIENT_INLINE_CAP);
            match prev {
                Some(val) => {
                    #[expect(clippy::indexing_slicing, reason = "n <= TRANSIENT_INLINE_CAP")]
                    for entry in &mut self.inline[..n] {
                        if entry.key == key.1 && entry.address == key.0 {
                            entry.value = val;
                            entry.journal_epoch = 0;
                            return;
                        }
                    }
                    if n < TRANSIENT_INLINE_CAP {
                        #[expect(clippy::indexing_slicing, reason = "n < TRANSIENT_INLINE_CAP")]
                        {
                            self.inline[n] = TransientInlineEntry {
                                address: key.0,
                                key: key.1,
                                value: val,
                                journal_epoch: 0,
                            };
                        }
                        #[expect(clippy::arithmetic_side_effects, reason = "inline_len < 8")]
                        {
                            self.inline_len += 1;
                        }
                    } else {
                        self.spill_inline_to_overflow();
                        self.overflow.insert(key, (val, 0));
                    }
                }
                None =>
                {
                    #[expect(clippy::indexing_slicing, reason = "i < n <= TRANSIENT_INLINE_CAP")]
                    for i in 0..n {
                        if self.inline[i].key == key.1 && self.inline[i].address == key.0 {
                            #[expect(clippy::arithmetic_side_effects, reason = "n >= 1")]
                            let last = n - 1;
                            self.inline[i] = self.inline[last];
                            #[expect(clippy::arithmetic_side_effects, reason = "inline_len >= 1")]
                            {
                                self.inline_len -= 1;
                            }
                            return;
                        }
                    }
                }
            }
        } else {
            match prev {
                Some(val) => {
                    self.overflow.insert(key, (val, 0));
                    self.inline_len = TRANSIENT_SPILLED;
                }
                None => {
                    self.overflow.remove(&key);
                    if self.overflow.is_empty() {
                        self.inline_len = TRANSIENT_SPILLED_EMPTY;
                    }
                }
            }
        }
    }

    /// Drains all currently stored entries into `journal` (used by `clear_transient_storage`
    /// when a backup checkpoint is active).
    pub(crate) fn drain_into_journal(
        &mut self,
        journal: &mut Vec<((Address, U256), Option<U256>)>,
    ) {
        if self.inline_len < TRANSIENT_SPILLED_EMPTY {
            let n = usize::from(self.inline_len).min(TRANSIENT_INLINE_CAP);
            #[expect(clippy::indexing_slicing, reason = "n <= TRANSIENT_INLINE_CAP")]
            for entry in &self.inline[..n] {
                journal.push(((entry.address, entry.key), Some(entry.value)));
            }
            self.inline_len = 0;
        } else {
            for (key, (val, _)) in self.overflow.drain() {
                journal.push((key, Some(val)));
            }
            self.inline_len = 0;
        }
    }

    /// Direct insertion helper (without journaling), primarily for unit tests and inspection.
    pub fn insert(&mut self, key: (Address, U256), value: U256) -> Option<U256> {
        if self.inline_len < TRANSIENT_SPILLED_EMPTY {
            let n = usize::from(self.inline_len).min(TRANSIENT_INLINE_CAP);
            #[expect(clippy::indexing_slicing, reason = "n <= TRANSIENT_INLINE_CAP")]
            for entry in &mut self.inline[..n] {
                if entry.key == key.1 && entry.address == key.0 {
                    let prev = entry.value;
                    entry.value = value;
                    entry.journal_epoch = 0;
                    return Some(prev);
                }
            }
            if n < TRANSIENT_INLINE_CAP {
                #[expect(clippy::indexing_slicing, reason = "n < TRANSIENT_INLINE_CAP")]
                {
                    self.inline[n] = TransientInlineEntry {
                        address: key.0,
                        key: key.1,
                        value,
                        journal_epoch: 0,
                    };
                }
                #[expect(clippy::arithmetic_side_effects, reason = "inline_len < 8")]
                {
                    self.inline_len += 1;
                }
                return None;
            }
            self.spill_inline_to_overflow();
        }
        self.inline_len = TRANSIENT_SPILLED;
        self.overflow.insert(key, (value, 0)).map(|(v, _)| v)
    }

    #[cfg(test)]
    pub(crate) fn is_spilled(&self) -> bool {
        self.inline_len >= TRANSIENT_SPILLED_EMPTY
    }

    #[cfg(test)]
    pub(crate) fn is_spilled_empty(&self) -> bool {
        self.inline_len == TRANSIENT_SPILLED_EMPTY
    }

    /// Direct removal helper (without journaling), primarily for unit tests.
    pub fn remove(&mut self, key: &(Address, U256)) -> Option<U256> {
        if self.inline_len < TRANSIENT_SPILLED_EMPTY {
            let n = usize::from(self.inline_len).min(TRANSIENT_INLINE_CAP);
            #[expect(clippy::indexing_slicing, reason = "i < n <= TRANSIENT_INLINE_CAP")]
            for i in 0..n {
                if self.inline[i].key == key.1 && self.inline[i].address == key.0 {
                    let prev = self.inline[i].value;
                    #[expect(clippy::arithmetic_side_effects, reason = "n >= 1")]
                    let last = n - 1;
                    self.inline[i] = self.inline[last];
                    #[expect(clippy::arithmetic_side_effects, reason = "inline_len >= 1")]
                    {
                        self.inline_len -= 1;
                    }
                    return Some(prev);
                }
            }
            return None;
        }
        let removed = self.overflow.remove(key).map(|(v, _)| v);
        if self.overflow.is_empty() {
            self.inline_len = TRANSIENT_SPILLED_EMPTY;
        }
        removed
    }
}

#[derive(Debug, Default, Clone)]
/// Environmental information that the execution agent must provide.
pub struct Environment {
    /// The sender address of the external transaction.
    pub origin: Address,
    /// Gas limit of the Transaction
    pub gas_limit: u64,
    pub config: EVMConfig,
    pub block_number: u64,
    /// Coinbase is the block's beneficiary - the address that receives the block rewards and fees.
    pub coinbase: Address,
    pub timestamp: u64,
    pub prev_randao: Option<H256>,
    pub difficulty: U256,
    pub slot_number: U256,
    pub chain_id: U256,
    pub base_fee_per_gas: U256,
    /// `U256::MAX` when [`Self::base_blob_fee_overflow`] is set.
    pub base_blob_fee_per_gas: U256,
    /// When true, the block's blob base fee does not fit in 256 bits, which a fee of exactly
    /// `U256::MAX` does: `BLOBBASEFEE` pushes the one and fails the transaction at the other.
    pub base_blob_fee_overflow: bool,
    pub gas_price: U256, // Effective gas price
    pub block_excess_blob_gas: Option<u64>,
    pub block_blob_gas_used: Option<u64>,
    pub tx_blob_hashes: Vec<H256>,
    pub tx_max_priority_fee_per_gas: Option<U256>,
    pub tx_max_fee_per_gas: Option<U256>,
    pub tx_max_fee_per_blob_gas: Option<U256>,
    pub tx_nonce: u64,
    pub block_gas_limit: u64,
    pub is_privileged: bool,
    pub fee_token: Option<Address>,
    /// When true, skip balance deduction in `deduct_caller`. Used by the prewarmer
    /// to avoid early reverts on insufficient balance so that warming touches more storage.
    pub disable_balance_check: bool,
    /// When true, skip the sender nonce-mismatch validation. Used by the simulation
    /// RPCs (eth_call, eth_estimateGas, eth_createAccessList): call objects may omit
    /// the nonce, and no client enforces it there. The account nonce still increments
    /// during execution. `debug_traceCall` relies on it too (geth's
    /// `ToMessage(_, skipNonceCheck=true)`): the synthetic call may run on top of a
    /// mid-block state (`txIndex`) whose nonce differs from the value the caller
    /// supplied, so enforcing the check would spuriously reject the trace.
    /// `eth_simulateV1` sets it when `validation: false`, the mode in which the
    /// method behaves like `eth_call`.
    pub disable_nonce_check: bool,
    /// When true, emit informational ETH-transfer logs from the
    /// `TRACE_TRANSFER_ADDRESS` sentinel (`eth_simulateV1` traceTransfers).
    /// Independent of the fork: an Amsterdam+ block carries these alongside its
    /// consensus EIP-7708 logs rather than in place of them.
    pub trace_eth_transfers: bool,
    /// When true, skip the gas limits that gate a transaction's *admission* rather than
    /// its execution: the block-level gas allowance and the EIP-7825 per-transaction cap.
    /// Used by every simulation RPC (eth_call, eth_estimateGas, eth_createAccessList,
    /// debug_traceCall), whose callers routinely pass a `gas` above either bound — tools
    /// commonly pass the block gas limit — and still expect an answer, since nothing is
    /// being submitted.
    /// This exists so `block_gas_limit` can keep the block's real value: that field is
    /// observable through the GASLIMIT opcode and feeds the EIP-8037 cost-per-state-byte
    /// formula, so raising it to bypass the allowance corrupts both.
    pub disable_gas_allowance_check: bool,
    /// When true, skip the EIP-3607 validation that rejects a sender carrying code.
    /// Used by every simulation RPC (eth_call, eth_estimateGas, eth_createAccessList,
    /// debug_traceCall). EIP-3607 exists because a contract has no private key, so no
    /// valid signature should exist for its address; a simulated call carries no
    /// signature at all and its `from` is just an assertion by the caller, so the rule
    /// has nothing to protect there. Enforcing it breaks the common practice of
    /// simulating a call whose sender is a contract, such as a smart contract wallet
    /// previewing its own transaction. Transaction admission keeps enforcing it: the
    /// mempool rejects such a sender outright, and block execution never sets this flag.
    pub disable_sender_eoa_check: bool,
    /// When true, the EIP-8037 cap on the execution dimension (Amsterdam+) is lifted: the
    /// whole gas limit is execution gas and no state-gas reservoir is funded from it, so a
    /// simulation given more than the per-transaction execution cap can actually spend it.
    /// Set by `eth_call` and `debug_traceCall` only, as geth does, since nothing they run is
    /// ever submitted. `eth_estimateGas` and `eth_createAccessList` keep the cap, because
    /// their answers must hold for a transaction that can be included. Block execution
    /// never sets it.
    pub disable_execution_gas_cap: bool,
    /// When true, the tx is a pre-execution system contract call (EIP-2935, EIP-4788,
    /// EIP-7002, EIP-7251 etc.). Skips the block-level gas-allowance check since system
    /// calls are allowed to exceed `block_gas_limit` (their 30M cap is a separate rule).
    pub is_system_call: bool,
}

/// This struct holds special configuration variables specific to the
/// EVM. In most cases, at least at the time of writing (February
/// 2025), you want to use the default blob_schedule values for the
/// specified Fork. The "intended" way to do this is by using the `EVMConfig::canonical_values(fork: Fork)` function.
///
/// However, that function should NOT be used IF you want to use a
/// custom `ForkBlobSchedule`, like it's described in [EIP-7840](https://eips.ethereum.org/EIPS/eip-7840)
/// Values are determined by [EIP-7691](https://eips.ethereum.org/EIPS/eip-7691#specification)
#[derive(Debug, Clone, Copy)]
pub struct EVMConfig {
    pub fork: Fork,
    pub blob_schedule: ForkBlobSchedule,
}

impl EVMConfig {
    pub fn new(fork: Fork, blob_schedule: ForkBlobSchedule) -> EVMConfig {
        EVMConfig {
            fork,
            blob_schedule,
        }
    }

    pub fn new_from_chain_config(chain_config: &ChainConfig, block_header: &BlockHeader) -> Self {
        let fork = chain_config.fork(block_header.timestamp);

        let blob_schedule = chain_config
            .get_fork_blob_schedule(block_header.timestamp)
            .unwrap_or_else(|| EVMConfig::canonical_values(fork));

        EVMConfig::new(fork, blob_schedule)
    }

    /// This function is used for running the EF tests. If you don't
    /// have acces to a EVMConfig (mainly in the form of a
    /// genesis.json file) you can use this function to get the
    /// "Default" ForkBlobSchedule for that specific Fork.
    /// NOTE: This function could potentially be expanded to include
    /// other types of "default"s.
    pub fn canonical_values(fork: Fork) -> ForkBlobSchedule {
        let max_blobs_per_block = Self::max_blobs_per_block(fork);
        let target = Self::get_target_blob_gas_per_block_(fork);
        let base_fee_update_fraction: u64 = Self::get_blob_base_fee_update_fraction_value(fork);

        ForkBlobSchedule {
            target,
            max: max_blobs_per_block,
            base_fee_update_fraction,
        }
    }

    fn max_blobs_per_block(fork: Fork) -> u32 {
        if fork >= Fork::Prague {
            MAX_BLOB_COUNT_ELECTRA
        } else {
            MAX_BLOB_COUNT
        }
    }

    fn get_blob_base_fee_update_fraction_value(fork: Fork) -> u64 {
        if fork >= Fork::Prague {
            BLOB_BASE_FEE_UPDATE_FRACTION_PRAGUE
        } else {
            BLOB_BASE_FEE_UPDATE_FRACTION
        }
    }

    fn get_target_blob_gas_per_block_(fork: Fork) -> u32 {
        if fork >= Fork::Prague {
            TARGET_BLOB_GAS_PER_BLOCK_PECTRA
        } else {
            TARGET_BLOB_GAS_PER_BLOCK
        }
    }
}

impl Default for EVMConfig {
    /// The default EVMConfig depends on the default Fork.
    fn default() -> Self {
        let fork = core::default::Default::default();
        EVMConfig {
            fork,
            blob_schedule: Self::canonical_values(fork),
        }
    }
}
