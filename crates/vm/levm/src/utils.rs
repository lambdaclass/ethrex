use crate::{
    EVMConfig, Environment,
    account::{AccountStatus, LevmAccount},
    call_frame::CallFrameBackup,
    constants::*,
    db::gen_db::GeneralizedDatabase,
    errors::{ExceptionalHalt, InternalError, TxValidationError, VMError},
    gas_cost::{
        self, ACCOUNT_WRITE_AMSTERDAM, BLOB_GAS_PER_BLOB, CREATE_BASE_COST,
        PER_AUTH_BASE_COST_AMSTERDAM, STANDARD_TOKEN_COST, WARM_ADDRESS_ACCESS_COST,
        cold_account_access_cost, floor_tokens_in_access_list, total_cost_floor_per_token,
        tx_base_cost,
    },
    precompiles,
    vm::{Substate, VM, VMType},
};
use ExceptionalHalt::OutOfGas;
use bytes::Bytes;
use ethrex_common::types::Log;
use ethrex_common::{
    Address, H256, U256,
    evm::calculate_create_address,
    types::{
        Account, Code, FakeExponentialError, Fork, Transaction, fake_exponential, tx_fields::*,
    },
    utils::{keccak, u256_to_big_endian},
};
use ethrex_common::{types::TxKind, utils::u256_from_big_endian_const};
use rustc_hash::{FxHashMap, FxHashSet};
pub type Storage = FxHashMap<U256, H256>;

// ================== Address related functions ======================
/// Converts address (H160) to word (U256)
pub fn address_to_word(address: Address) -> U256 {
    let mut word = [0u8; 32];

    for (word_byte, address_byte) in word.iter_mut().skip(12).zip(address.as_bytes().iter()) {
        *word_byte = *address_byte;
    }

    u256_from_big_endian_const(word)
}

/// Calculates the address of a new contract using the CREATE2 opcode as follows
///
/// initialization_code = memory[offset:offset+size]
///
/// address = keccak256(0xff || sender_address || salt || keccak256(initialization_code))[12:]
pub fn calculate_create2_address(
    sender_address: Address,
    initialization_code: &[u8],
    salt: U256,
) -> Result<Address, InternalError> {
    let init_code_hash = keccak(initialization_code);

    let generated_address = Address::from_slice(
        keccak(
            [
                &[0xff],
                sender_address.as_bytes(),
                &salt.to_big_endian(),
                init_code_hash.as_bytes(),
            ]
            .concat(),
        )
        .as_bytes()
        .get(12..)
        .ok_or(InternalError::Slicing)?,
    );
    Ok(generated_address)
}

// ================== Backup related functions =======================

/// Restore the state of the cache to the state it in the callframe backup.
/// Also restores BAL recorder state changes (but not touched_addresses) per EIP-7928.
pub fn restore_cache_state(
    db: &mut GeneralizedDatabase,
    callframe_backup: CallFrameBackup,
) -> Result<(), VMError> {
    for (address, account) in callframe_backup.original_accounts_info {
        if let Some(current_account) = db.current_accounts_state.get_mut(&address) {
            let needs_dirty = current_account.is_unmodified() && !account.is_unmodified();
            current_account.info = account.info;
            current_account.status = account.status;
            current_account.has_storage = account.has_storage;
            current_account.exists = account.exists;
            if needs_dirty {
                db.dirty_accounts.push(address);
            }
        }
    }

    for (address, mut storage) in callframe_backup.displaced_account_storage {
        storage.scrub_tx_flags_preserving_dirty();
        if let Some(current_account) = db.current_accounts_state.get_mut(&address) {
            let old_dirty = current_account.storage.dirty_slots.len();
            let new_dirty = storage.dirty_slots.len();
            current_account.storage = storage;
            db.pending_dirty_slots = db
                .pending_dirty_slots
                .saturating_sub(old_dirty)
                .saturating_add(new_dirty);
        }
    }

    for ((address, key), value) in callframe_backup.original_account_storage_slots {
        // This call to `get_account_mut` should never return None, because we are looking up accounts
        // that had their storage modified, which means they should be in the cache. That's why
        // we return an internal error in case we haven't found it.
        let account = db
            .current_accounts_state
            .get_mut(&address)
            .ok_or(InternalError::AccountNotFound)?;

        let prev_len = account.storage.dirty_slots.len();
        account.storage.write_slot(key, value, value);
        if account.storage.dirty_slots.len() > prev_len {
            db.pending_dirty_slots = db.pending_dirty_slots.saturating_add(1);
        }
    }

    // Evict codes the reverted frame(s) deployed: a stale by-hash cache entry
    // would serve a later read of the same hash (from a pre-existing account)
    // without hitting the store, hiding the read from execution-witness
    // recording (EIP-8025). Only hashes that were NOT cached before the frame
    // are tracked, so committed or store-loaded codes are never evicted; codes the
    // block access list provided meanwhile are kept (see `evict_reverted_code`).
    for code_hash in callframe_backup.inserted_code_hashes {
        db.evict_reverted_code(&code_hash);
    }

    // Restore BAL recorder to checkpoint (but keep touched_addresses per EIP-7928)
    if let Some(checkpoint) = callframe_backup.bal_checkpoint
        && let Some(recorder) = db.bal_recorder.as_mut()
    {
        recorder.restore(checkpoint);
    }

    Ok(())
}

// ================= Blob hash related functions =====================

/// What [`get_base_fee_per_blob_gas`] gives for a blob base fee past 2**256. No transaction
/// can pay for blob gas at it: a single blob costs more than any balance, or any EIP-8141
/// `max_fee`, can hold. `BLOBBASEFEE` cannot push it and fails the transaction. A block with
/// neither executes as at any other fee.
pub const BLOB_BASE_FEE_OUT_OF_RANGE: U256 = U256::MAX;

/// The blob base fee of a block whose excess blob gas is `block_excess_blob_gas`, or
/// [`BLOB_BASE_FEE_OUT_OF_RANGE`] when it does not fit in 256 bits.
pub fn get_base_fee_per_blob_gas(
    block_excess_blob_gas: Option<u64>,
    evm_config: &EVMConfig,
) -> Result<U256, VMError> {
    let base_fee_update_fraction = evm_config.blob_schedule.base_fee_update_fraction;
    let excess_blob_gas = block_excess_blob_gas.unwrap_or_default();

    match fake_exponential(
        MIN_BASE_FEE_PER_BLOB_GAS.into(),
        excess_blob_gas.into(),
        base_fee_update_fraction,
    ) {
        Err(FakeExponentialError::ResultOverflow) => Ok(BLOB_BASE_FEE_OUT_OF_RANGE),
        result => result.map_err(|err| InternalError::FakeExponentialError(err).into()),
    }
}

/// Gets the max blob gas cost for a transaction that a user is
/// willing to pay.
#[inline]
pub fn get_max_blob_gas_price(
    tx_blob_hashes: &[H256],
    tx_max_fee_per_blob_gas: Option<U256>,
) -> Result<U256, VMError> {
    if tx_blob_hashes.is_empty() {
        return Ok(U256::zero());
    }
    let blobhash_amount: u64 = tx_blob_hashes
        .len()
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;

    let blob_gas_used: u64 = blobhash_amount
        .checked_mul(BLOB_GAS_PER_BLOB)
        .unwrap_or_default();

    // No balance covers a cost past 2**256.
    let max_blob_gas_cost = tx_max_fee_per_blob_gas
        .unwrap_or_default()
        .checked_mul(blob_gas_used.into())
        .ok_or(TxValidationError::InsufficientAccountFunds)?;

    Ok(max_blob_gas_cost)
}
/// Calculate the actual blob gas cost.
#[inline]
pub fn calculate_blob_gas_cost(
    tx_blob_hashes: &[H256],
    base_blob_fee_per_gas: U256,
) -> Result<U256, VMError> {
    if tx_blob_hashes.is_empty() {
        return Ok(U256::zero());
    }
    let blobhash_amount: u64 = tx_blob_hashes
        .len()
        .try_into()
        .map_err(|_| InternalError::TypeConversion)?;

    let blob_gas_used: u64 = blobhash_amount
        .checked_mul(BLOB_GAS_PER_BLOB)
        .unwrap_or_default();

    let blob_gas_used: U256 = blob_gas_used.into();
    // No balance covers a cost past 2**256.
    let blob_fee: U256 = blob_gas_used
        .checked_mul(base_blob_fee_per_gas)
        .ok_or(TxValidationError::InsufficientAccountFunds)?;

    Ok(blob_fee)
}

// ==================== Word related functions =======================
pub fn word_to_address(word: U256) -> Address {
    Address::from_slice(&u256_to_big_endian(word)[12..])
}

// ================== EIP-7702 related functions =====================

/// Whether `code` is a delegation indicator whose target execution follows at
/// `fork`: an EIP-7702 designation (`0xef0100 || address`), and from Hegota also an
/// EIP-7851 ECDSA-disabled delegation (`0xef0101 || address`).
pub fn code_has_delegation(code: &[u8], fork: Fork) -> Result<bool, VMError> {
    Ok(ethrex_common::types::is_delegation_indicator(code, fork))
}

/// Gets the address inside the bytecode if it has been
/// delegated as the EIP7702 determines.
pub fn get_authorized_address_from_code(code: &[u8]) -> Result<Address, VMError> {
    if ethrex_common::types::is_eip7702_delegation(code)
        || ethrex_common::types::is_ecdsa_disabled_delegation(code)
    {
        let address_bytes = &code
            .get(SET_CODE_DELEGATION_BYTES.len()..)
            .ok_or(InternalError::Slicing)?;
        // It shouldn't panic when doing Address::from_slice()
        // because both predicates above check the length
        let address = Address::from_slice(address_bytes);
        Ok(address)
    } else {
        // if we end up here, it means that the address wasn't previously delegated.
        Err(InternalError::AccountNotDelegated.into())
    }
}

#[cfg(not(target_os = "zkvm"))]
mod eip7702_auth_cache {
    use ethrex_common::seeded_hash::SeededHashMap;
    use ethrex_common::{Address, U256};
    use std::collections::VecDeque;
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    use std::sync::{LazyLock, Mutex, OnceLock};

    const SHARDS: usize = 16;
    /// Demand-verified positive recovery tier per shard (16 * 192 = 3,072 entries) using
    /// second-chance hit promotion so hot authorities resist eviction.
    const PROTECTED_PER_SHARD: usize = 192;
    /// Bounded admission tier per shard (16 * 64 = 1,024 entries) for speculative prewarm and
    /// negative (`None`) recoveries so neither can evict demand-verified successes.
    const PROBATIONARY_PER_SHARD: usize = 64;

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    pub(super) struct AuthCacheKey {
        pub(super) chain_id: U256,
        pub(super) address: Address,
        pub(super) nonce: u64,
        pub(super) y_parity: u8,
        pub(super) r_signature: U256,
        pub(super) s_signature: U256,
    }

    #[derive(Clone, Copy)]
    struct ProtectedEntry {
        address: Address,
        visited: bool,
    }

    #[derive(Default)]
    struct Shard {
        protected: SeededHashMap<AuthCacheKey, ProtectedEntry>,
        protected_order: VecDeque<AuthCacheKey>,
        probationary: SeededHashMap<AuthCacheKey, Option<Address>>,
        probationary_order: VecDeque<AuthCacheKey>,
    }

    impl Shard {
        fn insert_protected(&mut self, key: AuthCacheKey, address: Address) {
            if let Some(entry) = self.protected.get_mut(&key) {
                entry.visited = true;
                return;
            }
            if self.protected.len() >= PROTECTED_PER_SHARD {
                // Second-chance clock eviction: demote visited entries once, evict first unvisited.
                while let Some(candidate) = self.protected_order.pop_front() {
                    let Some(entry) = self.protected.get_mut(&candidate) else {
                        continue;
                    };
                    if entry.visited {
                        entry.visited = false;
                        self.protected_order.push_back(candidate);
                    } else {
                        self.protected.remove(&candidate);
                        break;
                    }
                }
            }
            self.protected.insert(
                key,
                ProtectedEntry {
                    address,
                    visited: false,
                },
            );
            self.protected_order.push_back(key);
        }

        fn remove_probationary(&mut self, key: &AuthCacheKey) -> Option<Option<Address>> {
            let removed = self.probationary.remove(key)?;
            // `probationary_order` is strictly bounded by `PROBATIONARY_PER_SHARD` (64), so
            // unlinking on every removal keeps `probationary_order.len() == probationary.len()`.
            if let Some(pos) = self.probationary_order.iter().position(|k| k == key) {
                self.probationary_order.remove(pos);
            }
            Some(removed)
        }

        fn insert_probationary(&mut self, key: AuthCacheKey, value: Option<Address>) {
            if self.protected.contains_key(&key) || self.probationary.contains_key(&key) {
                return;
            }
            if self.probationary.len() >= PROBATIONARY_PER_SHARD {
                while let Some(evicted) = self.probationary_order.pop_front() {
                    if self.probationary.remove(&evicted).is_some() {
                        break;
                    }
                }
            }
            self.probationary.insert(key, value);
            self.probationary_order.push_back(key);
        }
    }

    static SHARD_HASHER: OnceLock<RandomState> = OnceLock::new();
    static CACHE: LazyLock<[Mutex<Shard>; SHARDS]> =
        LazyLock::new(|| std::array::from_fn(|_| Mutex::new(Shard::default())));

    #[inline]
    fn shard_for(key: &AuthCacheKey) -> Option<&'static Mutex<Shard>> {
        let hash = SHARD_HASHER.get_or_init(RandomState::new).hash_one(key);
        let idx = usize::try_from(hash & 0x0f).ok()?;
        CACHE.get(idx)
    }

    /// Read-only cache probe (used by speculative helpers so probes never alter eviction order).
    pub(super) fn peek(key: &AuthCacheKey) -> Option<Option<Address>> {
        let shard = shard_for(key)?;
        let guard = shard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.protected.get(key) {
            return Some(Some(entry.address));
        }
        guard.probationary.get(key).copied()
    }

    /// Demand lookup: marks protected hits as visited and promotes probationary positive hits into
    /// the protected tier (unlinking the probationary deque entry immediately).
    pub(super) fn get_demand(key: &AuthCacheKey) -> Option<Option<Address>> {
        let shard = shard_for(key)?;
        let mut guard = shard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.protected.get_mut(key) {
            entry.visited = true;
            return Some(Some(entry.address));
        }
        let hit = guard.probationary.get(key).copied()?;
        if let Some(addr) = hit {
            let _ = guard.remove_probationary(key);
            guard.insert_protected(*key, addr);
        }
        Some(hit)
    }

    pub(super) fn insert(key: AuthCacheKey, value: Option<Address>, speculative: bool) {
        let Some(shard) = shard_for(&key) else {
            return;
        };
        let mut guard = shard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match (speculative, value) {
            (false, Some(addr)) => {
                let _ = guard.remove_probationary(&key);
                guard.insert_protected(key, addr);
            }
            _ => {
                guard.insert_probationary(key, value);
            }
        }
    }
}

/// Checks whether `auth_tuple` already has a known recovery result without performing ECDSA
/// recovery: returns `Some(None)` for tuples failing the EIP-7702 signature range checks,
/// `Some(cached)` on a process-level cache hit, and `None` when recovery has not run yet.
pub fn eip7702_cached_authority(auth_tuple: &AuthorizationTuple) -> Option<Option<Address>> {
    if auth_tuple.s_signature > *SECP256K1_ORDER_OVER2 || U256::zero() >= auth_tuple.s_signature {
        return Some(None);
    }
    if auth_tuple.r_signature > *SECP256K1_ORDER || U256::zero() >= auth_tuple.r_signature {
        return Some(None);
    }
    let y_parity: u8 = if auth_tuple.y_parity.is_zero() {
        0
    } else if auth_tuple.y_parity == U256::one() {
        1
    } else {
        return Some(None);
    };
    #[cfg(not(target_os = "zkvm"))]
    {
        let key = eip7702_auth_cache::AuthCacheKey {
            chain_id: auth_tuple.chain_id,
            address: auth_tuple.address,
            nonce: auth_tuple.nonce,
            y_parity,
            r_signature: auth_tuple.r_signature,
            s_signature: auth_tuple.s_signature,
        };
        eip7702_auth_cache::peek(&key)
    }
    #[cfg(target_os = "zkvm")]
    {
        let _ = y_parity;
        None
    }
}

/// Speculative background EIP-7702 authority recovery: inserts into the bounded probationary
/// cache tier so speculative work can never evict demand-verified successes.
pub fn eip7702_recover_address_speculative(
    auth_tuple: &AuthorizationTuple,
    crypto: &dyn ethrex_crypto::Crypto,
) -> Result<Option<Address>, VMError> {
    eip7702_recover_address_inner(auth_tuple, crypto, true)
}

pub fn eip7702_recover_address(
    auth_tuple: &AuthorizationTuple,
    crypto: &dyn ethrex_crypto::Crypto,
) -> Result<Option<Address>, VMError> {
    eip7702_recover_address_inner(auth_tuple, crypto, false)
}

/// `MAGIC || rlp([chain_id, address, nonce])`, the message an EIP-7702 authorization signs,
/// encoded on the stack: a list header of at most 2 bytes over a chain id of at most 33 bytes, an
/// address of 21 and a nonce of at most 9, so 66 bytes at most. Returns the bytes and their
/// length.
fn eip7702_authorization_message(
    auth_tuple: &AuthorizationTuple,
) -> Result<([u8; 66], usize), VMError> {
    let chain_id = auth_tuple.chain_id.to_big_endian();
    let chain_id = without_leading_zeros(&chain_id);
    let nonce = auth_tuple.nonce.to_be_bytes();
    let nonce = without_leading_zeros(&nonce);
    let payload = rlp_uint_length(chain_id)
        .checked_add(21)
        .and_then(|length| length.checked_add(rlp_uint_length(nonce)))
        .ok_or(InternalError::Overflow)?;
    let payload_byte = u8::try_from(payload).map_err(|_| InternalError::TypeConversion)?;

    let mut message = [0u8; 66];
    let mut writer = StackWriter {
        buf: &mut message,
        at: 0,
    };
    writer.put(&[MAGIC])?;
    if payload <= 55 {
        writer.put(&[0xc0_u8
            .checked_add(payload_byte)
            .ok_or(InternalError::Overflow)?])?;
    } else {
        writer.put(&[0xf8, payload_byte])?;
    }
    writer.put_uint(chain_id)?;
    // An address is a 20-byte string: `0x80 + 20`, then its bytes.
    writer.put(&[0x94])?;
    writer.put(auth_tuple.address.as_bytes())?;
    writer.put_uint(nonce)?;
    let length = writer.at;
    Ok((message, length))
}

/// `bytes` without its leading zero bytes: the minimal big-endian form of an unsigned integer.
fn without_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len());
    bytes.get(first..).unwrap_or_default()
}

/// Length of the RLP encoding of the unsigned integer whose minimal big-endian bytes are `be`.
fn rlp_uint_length(be: &[u8]) -> usize {
    match be {
        [byte] if *byte < 0x80 => 1,
        _ => be.len().saturating_add(1),
    }
}

/// Writes RLP pieces into a fixed buffer, refusing any that would not fit.
struct StackWriter<'a> {
    buf: &'a mut [u8],
    at: usize,
}

impl StackWriter<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<(), VMError> {
        let end = self
            .at
            .checked_add(bytes.len())
            .ok_or(InternalError::Overflow)?;
        self.buf
            .get_mut(self.at..end)
            .ok_or(InternalError::Slicing)?
            .copy_from_slice(bytes);
        self.at = end;
        Ok(())
    }

    /// The RLP encoding of the unsigned integer whose minimal big-endian bytes are `be`.
    fn put_uint(&mut self, be: &[u8]) -> Result<(), VMError> {
        match be {
            [byte] if *byte < 0x80 => self.put(&[*byte]),
            _ => {
                let length = u8::try_from(be.len()).map_err(|_| InternalError::TypeConversion)?;
                self.put(&[0x80_u8.checked_add(length).ok_or(InternalError::Overflow)?])?;
                self.put(be)
            }
        }
    }
}

/// Authorization lists from this length on are recovered in parallel by a caller running on a
/// rayon pool, which takes part in the work itself.
#[cfg(all(feature = "rayon", not(target_os = "zkvm")))]
const PARALLEL_AUTHORITY_RECOVERY_MIN: usize = 8;

/// Authorization lists from this length on are recovered on scoped threads by a caller outside
/// any rayon pool (block execution), at least this many authorizations per thread so a thread
/// pays for its start.
#[cfg(all(feature = "rayon", not(target_os = "zkvm")))]
const THREADED_AUTHORITY_RECOVERY_CHUNK: usize = 64;

/// Most threads, the caller included, one authorization list is recovered on.
#[cfg(all(feature = "rayon", not(target_os = "zkvm")))]
const MAX_AUTHORITY_RECOVERY_THREADS: usize = 8;

/// Authorizations a thread claims at a time when recovering a list on scoped threads.
#[cfg(all(feature = "rayon", not(target_os = "zkvm")))]
const AUTHORITY_RECOVERY_CLAIM: usize = 16;

/// The authority each authorization of `auth_list` yields on a chain whose id is `chain_id`, in
/// list order, recovered in parallel; `None` for one the transaction skips before recovering
/// (a chain id other than 0 and `chain_id`, or a nonce of `u64::MAX`) and for an invalid
/// signature, exactly as [`eip7702_recover_address`] decides one at a time. Returns `Ok(None)`
/// when the list is too short to gain from it, and the cancellation error as soon as `cancelled`
/// holds.
///
/// On a rayon pool's worker the list is split over the pool, the caller taking part. Block
/// execution runs outside any pool, and the pool may then be busy with warming tasks that run
/// for a whole block and never pick up another job, so it recovers on scoped threads instead,
/// taking part itself.
#[cfg(all(feature = "rayon", not(target_os = "zkvm")))]
pub fn eip7702_recover_authorities_in_parallel(
    auth_list: &[AuthorizationTuple],
    chain_id: U256,
    crypto: &dyn ethrex_crypto::Crypto,
    speculative: bool,
    cancelled: Option<&(dyn Fn() -> bool + Sync)>,
) -> Result<Option<Vec<Option<Address>>>, VMError> {
    use rayon::prelude::*;
    let recover_one = |auth_tuple: &AuthorizationTuple| -> Result<Option<Address>, VMError> {
        if cancelled.is_some_and(|cancelled| cancelled()) {
            return Err(execution_cancelled());
        }
        if (!auth_tuple.chain_id.is_zero() && auth_tuple.chain_id != chain_id)
            || auth_tuple.nonce == u64::MAX
        {
            return Ok(None);
        }
        eip7702_recover_address_inner(auth_tuple, crypto, speculative)
    };
    if rayon::current_thread_index().is_some() {
        if auth_list.len() < PARALLEL_AUTHORITY_RECOVERY_MIN || rayon::current_num_threads() <= 1 {
            return Ok(None);
        }
        return auth_list
            .par_iter()
            .map(recover_one)
            .collect::<Result<Vec<_>, _>>()
            .map(Some);
    }
    if auth_list.len() < THREADED_AUTHORITY_RECOVERY_CHUNK {
        return Ok(None);
    }
    let threads = auth_list
        .len()
        .div_ceil(THREADED_AUTHORITY_RECOVERY_CHUNK)
        .clamp(2, MAX_AUTHORITY_RECOVERY_THREADS)
        .min(std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get));
    if threads < 2 {
        return Ok(None);
    }
    // The caller and its helpers claim small batches from a shared counter, the caller taking
    // part, so a helper that gets no core leaves its share to the others: on a saturated host the
    // recovery is never slower than one done one at a time by the caller.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || {
        let mut done = Vec::new();
        loop {
            let start = next.fetch_add(
                AUTHORITY_RECOVERY_CLAIM,
                std::sync::atomic::Ordering::Relaxed,
            );
            let Some(batch) = auth_list.get(start..) else {
                break;
            };
            let Some(batch) = batch.get(..AUTHORITY_RECOVERY_CLAIM.min(batch.len())) else {
                break;
            };
            if batch.is_empty() {
                break;
            }
            done.push((
                start,
                batch
                    .iter()
                    .map(recover_one)
                    .collect::<Result<Vec<_>, VMError>>(),
            ));
        }
        done
    };
    let work = &work;
    std::thread::scope(|scope| {
        let mut helpers = Vec::with_capacity(threads);
        for _ in 1..threads {
            match std::thread::Builder::new().spawn_scoped(scope, work) {
                Ok(helper) => helpers.push(helper),
                // No thread for this helper: the caller and the helpers already running claim
                // its share.
                Err(_) => break,
            }
        }
        let mut done = work();
        for helper in helpers {
            match helper.join() {
                Ok(helper_done) => done.extend(helper_done),
                Err(payload) => std::panic::resume_unwind(payload),
            }
        }
        done.sort_unstable_by_key(|(start, _)| *start);
        let mut authorities = Vec::with_capacity(auth_list.len());
        for (_, batch) in done {
            authorities.extend(batch?);
        }
        Ok(Some(authorities))
    })
}

/// The error a cancelled execution stops with.
fn execution_cancelled() -> VMError {
    VMError::from(InternalError::Custom("execution cancelled".to_string()))
}

fn eip7702_recover_address_inner(
    auth_tuple: &AuthorizationTuple,
    crypto: &dyn ethrex_crypto::Crypto,
    speculative: bool,
) -> Result<Option<Address>, VMError> {
    if auth_tuple.s_signature > *SECP256K1_ORDER_OVER2 || U256::zero() >= auth_tuple.s_signature {
        return Ok(None);
    }
    if auth_tuple.r_signature > *SECP256K1_ORDER || U256::zero() >= auth_tuple.r_signature {
        return Ok(None);
    }
    if auth_tuple.y_parity != U256::one() && auth_tuple.y_parity != U256::zero() {
        return Ok(None);
    }

    let y_parity: u8 =
        TryInto::<u8>::try_into(auth_tuple.y_parity).map_err(|_| InternalError::TypeConversion)?;

    #[cfg(not(target_os = "zkvm"))]
    let use_cache = crypto.uses_global_recovery_cache();

    #[cfg(not(target_os = "zkvm"))]
    let cache_key = if use_cache {
        let key = eip7702_auth_cache::AuthCacheKey {
            chain_id: auth_tuple.chain_id,
            address: auth_tuple.address,
            nonce: auth_tuple.nonce,
            y_parity,
            r_signature: auth_tuple.r_signature,
            s_signature: auth_tuple.s_signature,
        };
        let cached = if speculative {
            eip7702_auth_cache::peek(&key)
        } else {
            eip7702_auth_cache::get_demand(&key)
        };
        if let Some(cached) = cached {
            return Ok(cached);
        }
        Some(key)
    } else {
        None
    };

    let (message, length) = eip7702_authorization_message(auth_tuple)?;
    let msg = crypto.keccak256(message.get(..length).ok_or(InternalError::Slicing)?);

    let mut sig = [0u8; 65];
    sig[..32].copy_from_slice(&auth_tuple.r_signature.to_big_endian());
    sig[32..64].copy_from_slice(&auth_tuple.s_signature.to_big_endian());
    sig[64] = y_parity;

    let (recovered, deterministic_outcome) = match crypto.recover_signer(&sig, &msg) {
        Ok(address) => (Some(address), true),
        Err(
            ethrex_crypto::CryptoError::InvalidSignature
            | ethrex_crypto::CryptoError::InvalidRecoveryId
            | ethrex_crypto::CryptoError::RecoveryFailed,
        ) => (None, true),
        Err(_) => (None, false),
    };
    #[cfg(not(target_os = "zkvm"))]
    if deterministic_outcome && let Some(key) = cache_key {
        eip7702_auth_cache::insert(key, recovered, speculative);
    }
    #[cfg(target_os = "zkvm")]
    let _ = (deterministic_outcome, speculative);
    Ok(recovered)
}

/// Gets code of an account, returning early if it's not a delegated account, otherwise
/// Returns tuple (is_delegated, eip7702_cost, code_address, code).
/// Notice that it also inserts the delegated account to the "accessed accounts" set.
///
/// Where:
/// - `is_delegated`: True if account is a delegated account.
/// - `eip7702_cost`: Cost of accessing the delegated account (if any)
/// - `code_address`: Code address (if delegated, returns the delegated address)
/// - `code`: Bytecode of the code_address, what the EVM will execute.
pub fn eip7702_get_code(
    db: &mut GeneralizedDatabase,
    accrued_substate: &mut Substate,
    address: Address,
    fork: Fork,
    vm_type: VMType,
) -> Result<(bool, u64, Address, Code), VMError> {
    let (is_delegation, cost, code_address, bytecode) =
        eip7702_get_code_opt(db, accrued_substate, address, fork, vm_type)?;
    Ok((
        is_delegation,
        cost,
        code_address,
        bytecode.unwrap_or_default(),
    ))
}

/// Like [`eip7702_get_code`], returning `None` instead of constructing a fresh `Code::default()`
/// when the resolved target has no bytecode (avoids an unnecessary `EMPTY_JUMPDESTS` atomic
/// refcount bump on every simple ETH transfer).
pub(crate) fn eip7702_get_code_opt(
    db: &mut GeneralizedDatabase,
    accrued_substate: &mut Substate,
    address: Address,
    fork: Fork,
    vm_type: VMType,
) -> Result<(bool, u64, Address, Option<Code>), VMError> {
    eip7702_get_code_opt_with_code_hash(db, accrued_substate, address, fork, vm_type, None)
}

/// Like [`eip7702_get_code_opt`], accepting an optional pre-fetched `code_hash` for `address`
/// (when the caller already loaded `address` in the same step, e.g. `transfer_value` on a
/// nonzero-value tx) to skip a redundant `db.get_account(address)` lookup.
pub(crate) fn eip7702_get_code_opt_with_code_hash(
    db: &mut GeneralizedDatabase,
    accrued_substate: &mut Substate,
    address: Address,
    fork: Fork,
    vm_type: VMType,
    prefetched_code_hash: Option<H256>,
) -> Result<(bool, u64, Address, Option<Code>), VMError> {
    let (bytecode, delegation) = match prefetched_code_hash {
        Some(code_hash) => {
            eip7702_peek_delegation_with_code_hash(db, accrued_substate, address, code_hash, fork)?
        }
        None => eip7702_peek_delegation(db, accrued_substate, address, fork)?,
    };
    let Some((auth_address, access_cost)) = delegation else {
        return Ok((false, 0, address, bytecode));
    };

    let authorized_bytecode =
        eip7702_load_delegate(db, accrued_substate, auth_address, fork, vm_type)?;
    Ok((true, access_cost, auth_address, authorized_bytecode))
}

/// Second half of [`eip7702_get_code`]: warm `delegate`, the account a delegation
/// designation names, and read the code a call through the designation executes
/// (`None` when it executes empty code, see [`delegate_runs_empty_code`]). Only call
/// it once the access to `delegate` is paid
/// for: reading it before would put an account the caller may not reach into the
/// execution witness.
pub(crate) fn eip7702_load_delegate(
    db: &mut GeneralizedDatabase,
    accrued_substate: &mut Substate,
    delegate: Address,
    fork: Fork,
    vm_type: VMType,
) -> Result<Option<Code>, VMError> {
    let runs_empty_code = delegate_runs_empty_code(db, &delegate, fork, vm_type);
    accrued_substate.add_accessed_address(delegate);
    let auth_account = db.get_account(delegate)?;
    if !auth_account.has_code() {
        return Ok(None);
    }
    let auth_code_hash = auth_account.info.code_hash;
    // The code is read even when it does not run, as the access the delegation pays for.
    let code = db.get_code(auth_code_hash)?;
    if code.is_empty() || runs_empty_code {
        return Ok(None);
    }
    Ok(Some(code.clone()))
}

/// Whether a call that resolves a delegation to `delegate` executes empty code,
/// whatever code `delegate` holds in state.
///
/// - An active precompile (EIP-7702, Precompiles): the delegation is followed to
///   empty code and the precompile does not run.
/// - From Hegota, a protocol verifier (EIP-8141): an address, not an account, so a
///   call reaching it through a delegation is not a call to it.
///
/// Either way the delegation keeps its access charge, warms the delegate and
/// records it in the block access list, and the delegate's code is read as the
/// access the delegation pays for.
pub(crate) fn delegate_runs_empty_code(
    db: &GeneralizedDatabase,
    delegate: &Address,
    fork: Fork,
    vm_type: VMType,
) -> bool {
    precompiles::is_precompile_with_moves(delegate, fork, vm_type, db.precompile_moves.as_deref())
        || (fork >= Fork::Hegota && ethrex_common::types::is_protocol_verifier(delegate))
}

/// A call target's code (`None` when it has none or is delegated) and, when it is an EIP-7702
/// delegation, the delegate address with its access cost.
pub type PeekedCode = (Option<Code>, Option<(Address, u64)>);

/// Whether a delegation designation in the code at `address` is followed. From
/// Hegota a protocol verifier (EIP-8141) is an address, not an account: a
/// designation stored at its address is not followed, so a message call to it
/// halts as any other does.
pub fn follows_delegation(address: &Address, fork: Fork) -> bool {
    fork < Fork::Hegota || !ethrex_common::types::is_protocol_verifier(address)
}

/// First half of [`eip7702_get_code`]: read `address`'s code and detect a
/// delegation designation WITHOUT touching the delegate account.
///
/// Returns `address`'s code (or `None` when empty or delegated — callers never execute the
/// 23-byte delegation indicator, so avoiding `.clone()` saves atomic refcount churn) and, when
/// delegated, the delegate address with its warm/cold access cost (computed from the current
/// substate, not recorded). CALL-family opcodes use this to gas-check the delegation access
/// cost before reading the delegate (EELS order); reading it earlier would leak the delegate
/// account into execution witnesses on OOG.
pub fn eip7702_peek_delegation(
    db: &mut GeneralizedDatabase,
    substate: &Substate,
    address: Address,
    fork: Fork,
) -> Result<PeekedCode, VMError> {
    let account = db.get_account(address)?;
    // An account without code (an EOA or a precompile) cannot carry a delegation
    // designation. Calls to precompiles take this path every time, so skip the
    // code-cache lookup and the clone and drop of the empty `Code` entry, and
    // return no code at all.
    if !account.has_code() {
        return Ok((None, None));
    }
    let code_hash = account.info.code_hash;
    eip7702_peek_delegation_with_code_hash(db, substate, address, code_hash, fork)
}

#[inline]
fn eip7702_peek_delegation_with_code_hash(
    db: &mut GeneralizedDatabase,
    substate: &Substate,
    address: Address,
    code_hash: H256,
    fork: Fork,
) -> Result<PeekedCode, VMError> {
    if code_hash == *ethrex_common::constants::EMPTY_KECCAK_HASH {
        return Ok((None, None));
    }
    let bytecode = db.get_code(code_hash)?;
    if !follows_delegation(&address, fork) || !code_has_delegation(bytecode.code(), fork)? {
        return Ok((
            if bytecode.is_empty() {
                None
            } else {
                Some(bytecode.clone())
            },
            None,
        ));
    }
    let auth_address = get_authorized_address_from_code(bytecode.code())?;
    let access_cost = if substate.is_address_accessed(&auth_address) {
        WARM_ADDRESS_ACCESS_COST
    } else {
        // EIP-8038 (glamsterdam-devnet-6): cold account access is repriced
        // 2600 -> 3000 at Amsterdam, so the 7702 delegate-access cost must be
        // fork-dependent rather than the flat COLD_ADDRESS_ACCESS_COST.
        cold_account_access_cost(fork)
    };
    Ok((None, Some((auth_address, access_cost))))
}

/// Precomputed intrinsic-gas components for a transaction.
///
/// Computed once per tx in the prepare-execution hook and reused by
/// [`VM::validate_min_gas_limit`](crate::hooks::default_hook::validate_min_gas_limit)
/// and [`VM::add_intrinsic_gas`]. Previously the full calldata / access-list /
/// auth-list walk ran 2-3x per tx (once in each function, plus the pre-Amsterdam
/// floor's own `tx_calldata`).
#[derive(Clone, Copy, Debug)]
pub struct IntrinsicGas {
    /// Regular (EIP-8037) intrinsic-gas arm.
    pub regular: u64,
    /// State (EIP-8037, Amsterdam+) intrinsic-gas arm; always 0 pre-Amsterdam.
    pub state: u64,
    /// `gas_cost::tx_calldata` over `current_call_frame.calldata`. Reused by the
    /// pre-Amsterdam floor check (same byte string, same point in execution).
    pub calldata_cost: u64,
}

/// Field-splitting implementation of [`VM::add_intrinsic_gas`] so `DefaultHook::prepare_execution`
/// can deduct intrinsic gas without dropping its disjoint
/// [`crate::db::gen_db::LoadedAccountSplit`] borrow on `vm.db`.
#[expect(
    clippy::too_many_arguments,
    reason = "disjoint field borrow helper avoiding redundant sender HashMap lookup"
)]
#[inline]
pub(crate) fn add_intrinsic_gas_fields(
    current_call_frame: &mut crate::call_frame::CallFrame,
    env: &Environment,
    tx: &Transaction,
    state_gas_used: &mut i64,
    intrinsic_state_gas: &mut u64,
    state_gas_reservoir: &mut u64,
    state_gas_reservoir_initial: &mut u64,
    state_gas_storage_set: u64,
    intrinsic: &IntrinsicGas,
) -> Result<(), VMError> {
    // Intrinsic gas is the gas consumed by the transaction before the execution of the opcodes. Section 6.2 in the Yellow Paper.
    let regular_gas = intrinsic.regular;
    let state_gas = intrinsic.state;

    let total_gas = regular_gas.checked_add(state_gas).ok_or(OutOfGas)?;

    current_call_frame
        .increase_consumed_gas(total_gas)
        .map_err(|_| TxValidationError::IntrinsicGasTooLow)?;

    // state_gas_used is i64; intrinsic state gas is bounded by tx gas limit (< i64::MAX).
    *state_gas_used = state_gas_used
        .checked_add(i64::try_from(state_gas).map_err(|_| InternalError::Overflow)?)
        .ok_or(InternalError::Overflow)?;
    // Remember the intrinsic split so we can leave it in state_gas_used on top-level
    // error (matches EELS `tx_env.intrinsic_state_gas`, which is kept separate from
    // `tx_output.state_gas_used` and never refunded).
    debug_assert_eq!(*intrinsic_state_gas, 0, "intrinsic_state_gas set twice");
    *intrinsic_state_gas = state_gas;

    // EIP-8037 (Amsterdam+): compute state gas reservoir from excess gas_limit.
    // execution_gas = what remains after all intrinsic gas; regular_gas_budget = how much
    // regular execution gas is allowed (capped at TX_MAX_GAS_LIMIT_AMSTERDAM); the difference becomes
    // the reservoir for drawing state gas without consuming regular gas_remaining.
    if env.config.fork >= Fork::Amsterdam {
        if env.is_system_call {
            // EIP-8037: system
            // transactions get a dedicated state-gas reservoir of
            // `state_gas_storage_set * SYSTEM_MAX_SSTORES_PER_CALL` ON TOP of
            // the full SYS_CALL_GAS_LIMIT regular budget — so SSTORE-heavy
            // system contracts (EIP-2935, EIP-4788) cannot OOG on state-gas
            // growth alone. Skip the regular reservoir computation so we don't
            // pre-consume `gas_remaining`; EELS sets `intrinsic_regular_gas=0`
            // and `gas=SYSTEM_TRANSACTION_GAS` for the message
            // (amsterdam/fork.py::process_unchecked_system_transaction).
            let sys_reservoir = state_gas_storage_set.saturating_mul(SYSTEM_MAX_SSTORES_PER_CALL);
            *state_gas_reservoir = sys_reservoir;
            *state_gas_reservoir_initial = sys_reservoir;
        } else {
            let gas_limit = tx.gas_limit();
            let execution_gas = gas_limit.saturating_sub(total_gas);
            let regular_gas_budget = TX_MAX_GAS_LIMIT_AMSTERDAM.saturating_sub(regular_gas);
            // A simulation that lifted the cap (eth_call, debug_traceCall) spends its
            // whole gas limit on execution and funds no reservoir, as geth does.
            let gas_left = if env.disable_execution_gas_cap {
                execution_gas
            } else {
                regular_gas_budget.min(execution_gas)
            };
            let reservoir = execution_gas.saturating_sub(gas_left);
            if reservoir > 0 {
                // Pre-consume reservoir from gas_remaining so GAS opcode returns <= TX_MAX_GAS_LIMIT_AMSTERDAM
                let reservoir_i64 =
                    i64::try_from(reservoir).map_err(|_| InternalError::Overflow)?;
                current_call_frame.gas_remaining = current_call_frame
                    .gas_remaining
                    .checked_sub(reservoir_i64)
                    .ok_or(InternalError::Overflow)?;
                *state_gas_reservoir = reservoir;
            }
            // Capture initial reservoir for block-dimensional regular gas computation.
            *state_gas_reservoir_initial = reservoir;
        }

        // EIP-8037: seed the top frame's state-gas entry baseline to the post-intrinsic
        // value of `state_gas_used` (the intrinsic state gas was already added above).
        // A top-level revert/halt refill (`refill_frame_state_gas`) then rolls back only
        // the execution portion and preserves the intrinsic state gas (which EELS keeps
        // separate as `tx_env.intrinsic_state_gas` and never refunds).
        current_call_frame.state_gas_used_at_entry = *state_gas_used;
    }

    Ok(())
}

impl<'a> VM<'a> {
    /// Applies the EIP-7702 authorizations and charges their state-dependent costs at
    /// the top frame, mirroring EELS `set_delegation`
    /// (`amsterdam/vm/eoa_delegation.py::set_delegation`).
    ///
    /// Amsterdam+ (EIP-8037/8038): the per-auth intrinsic regular charge is only
    /// `REGULAR_PER_AUTH_BASE_COST`; the state-dependent charges are levied here, in the
    /// atomic prepare region (so an OOG rolls the whole region back and burns all gas
    /// rather than rejecting the tx). Per valid authorization, in EELS order:
    /// - `NEW_ACCOUNT` (state) when the authority's account leaf does not yet exist;
    /// - `ACCOUNT_WRITE` (regular) when this is the transaction's first write to
    ///   the authority's leaf (the sender's leaf was written at inclusion, and the
    ///   recipient's when `value > 0`, so those pay nothing here — a self-sponsored
    ///   authority and repeated authorizations on one authority pay `ACCOUNT_WRITE` at
    ///   most once);
    /// - `AUTH_BASE` (state) when a net-new delegation indicator is written (the
    ///   authority was not delegated before the tx and none was set for it earlier in
    ///   the tx). Charged at most once per authority and never credited back.
    ///
    /// On any `OutOfGas` from a charge, `fail_prepare_region` rolls back the region and
    /// this returns `Ok` (the full-gas revert is emitted by `run_execution`); it never
    /// propagates an `Err` (that would wrongly invalidate the block).
    ///
    /// Pre-Amsterdam keeps the legacy per-auth model: `PER_EMPTY_ACCOUNT_COST` was
    /// charged at intrinsic and `REFUND_AUTH_PER_EXISTING_ACCOUNT` is credited here for
    /// an authority that already exists in the trie.
    pub fn eip7702_set_access_code(&mut self) -> Result<(), VMError> {
        let amsterdam = self.env.config.fork >= Fork::Amsterdam;

        // Pre-Amsterdam existing-authority refund accumulator.
        let mut refunded_gas: u64 = 0;

        // EELS `delegated_before_tx`: whether each authority was already delegated at
        // tx start. The first time an authority is seen its code is still the pre-tx
        // code (auth processing runs before execution), so we cache it then.
        let mut delegated_before_tx: FxHashMap<Address, bool> = FxHashMap::default();

        // EELS `set_delegation` bookkeeping (Amsterdam+ only):
        // - `written_accounts`: leaves this tx has already written. The sender's leaf
        //   was written at inclusion (nonce bump + fee deduction); the recipient's when
        //   value is transferred. An authority already in this set pays no ACCOUNT_WRITE.
        // - `delegation_set_for`: authorities a delegation indicator was set for earlier
        //   in this tx (so AUTH_BASE is charged at most once per authority).
        let mut written_accounts: FxHashSet<Address> = FxHashSet::default();
        let mut delegation_set_for: FxHashSet<Address> = FxHashSet::default();
        if amsterdam {
            written_accounts.insert(self.env.origin);
            if !self.tx.value().is_zero() {
                written_accounts.insert(self.current_call_frame.to);
            }
        }

        // IMPORTANT:
        // If any of the below steps fail, immediately stop processing that tuple and continue to the next tuple in the list. It will in the case of multiple tuples for the same authority, set the code using the address in the last valid occurrence.
        // If transaction execution results in failure (any exceptional condition or code reverting), setting delegation designations is not rolled back (unless the atomic prepare region OOGs, which rolls back everything).
        let auth_list = self
            .tx
            .authorization_list()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let speculative =
            self.speculative || self.cancel_check.is_some() || self.cancel_atomic.is_some();
        // A long list's authorities are recovered in parallel up front; the loop below still
        // applies each authorization in order, exactly as when it recovers them one at a time.
        // Amsterdam charges an authorization's gas as it is applied, so the prepare region can
        // run out of gas at the first one; recovering the whole list up front would then pay
        // for authorizations never applied, so Amsterdam recovers each as it reaches it.
        #[cfg(all(feature = "rayon", not(target_os = "zkvm")))]
        let recovered = if amsterdam {
            None
        } else {
            let combined_cancel = || {
                self.cancel_atomic.is_some_and(|a| a.poll_with_progress())
                    || self.cancel_check.is_some_and(|check| check())
            };
            let auth_cancel: Option<&(dyn Fn() -> bool + Sync)> = if self.cancel_atomic.is_some() {
                Some(&combined_cancel)
            } else {
                self.cancel_check
            };
            eip7702_recover_authorities_in_parallel(
                auth_list,
                self.env.chain_id,
                self.crypto,
                speculative,
                auth_cancel,
            )?
        };
        #[cfg(not(all(feature = "rayon", not(target_os = "zkvm"))))]
        let recovered: Option<Vec<Option<Address>>> = None;
        for (index, auth_tuple) in auth_list.iter().enumerate() {
            if self.is_cancelled() {
                return Err(execution_cancelled());
            }
            let chain_id_not_equals_this_chain_id = auth_tuple.chain_id != self.env.chain_id;
            let chain_id_not_zero = !auth_tuple.chain_id.is_zero();

            // 1. Verify the chain id is either 0 or the chain’s current ID.
            if chain_id_not_zero && chain_id_not_equals_this_chain_id {
                continue;
            }

            // 2. Verify the nonce is less than 2**64 - 1.
            // NOTE: nonce is a u64, it's always less than or equal to u64::MAX
            if auth_tuple.nonce == u64::MAX {
                continue;
            }

            // 3. authority = ecrecover(keccak(MAGIC || rlp([chain_id, address, nonce])), y_parity, r, s)
            //      s value must be less than or equal to secp256k1n/2, as specified in EIP-2.
            let authority = match &recovered {
                Some(recovered) => *recovered.get(index).ok_or(InternalError::Slicing)?,
                None if speculative => {
                    eip7702_recover_address_speculative(auth_tuple, self.crypto)?
                }
                None => eip7702_recover_address(auth_tuple, self.crypto)?,
            };
            let Some(authority_address) = authority else {
                continue;
            };

            // 4. Add authority to accessed_addresses (as defined in EIP-2929).
            let authority_account = self.db.get_account(authority_address)?;
            let authority_exists = authority_account.exists;
            let authority_info = authority_account.info.clone();
            let authority_code = self.db.get_code(authority_info.code_hash)?;
            self.substate.add_accessed_address(authority_address);

            // 5. Verify the code of authority is either empty or already delegated.
            // Check this BEFORE recording to BAL so we can release the borrow on authority_code.
            let authority_code_is_empty = authority_code.is_empty();
            let delegated_now = code_has_delegation(authority_code.code(), self.env.config.fork)?;
            // EIP-7851: the ECDSA key of an ECDSA-disabled authority authorizes nothing.
            let ecdsa_disabled = self.env.config.fork >= Fork::Hegota
                && ethrex_common::types::is_ecdsa_disabled_delegation(authority_code.code());
            let empty_or_delegated = authority_code_is_empty || delegated_now;
            // First sighting of an authority captures its pre-tx delegation state
            // (EELS `delegated_before_tx` from `get_pre_state_account`).
            let pre_delegated = *delegated_before_tx
                .entry(authority_address)
                .or_insert(delegated_now);

            // Record authority as touched for BAL per EIP-7928, even if validation fails later.
            // This ensures authority appears in BAL with empty change set when:
            // - Authority was loaded (above)
            // - But validation fails (checks below)
            if let Some(recorder) = self.db.bal_recorder.as_mut() {
                recorder.record_touched_address(authority_address);
            }

            if !empty_or_delegated || ecdsa_disabled {
                continue;
            }

            // 6. Verify the nonce of authority is equal to nonce. In case authority does not exist in the trie, verify that nonce is equal to 0.
            // If it doesn't exist, it means the nonce is zero. The get_account() function will return Account::default()
            // If it has nonce, the account.info.nonce should equal auth_tuple.nonce
            self.db.observe_nonce(authority_address);
            if authority_info.nonce != auth_tuple.nonce {
                continue;
            }

            if amsterdam {
                // EELS `set_delegation` charges, in order:
                // (a) NEW_ACCOUNT (state) when the authority leaf is absent. Uses `exists`
                //     (EELS `account_exists`), NOT `!is_empty()`; a repeated authority
                //     that a prior tuple already materialized reads `exists == true`.
                if !authority_exists && self.increase_state_gas(self.state_gas_new_account).is_err()
                {
                    self.fail_prepare_region();
                    return Ok(());
                }

                // (b) ACCOUNT_WRITE (regular) on the first write to the authority leaf.
                if !written_accounts.contains(&authority_address) {
                    if self
                        .current_call_frame
                        .increase_consumed_gas(ACCOUNT_WRITE_AMSTERDAM)
                        .is_err()
                    {
                        self.fail_prepare_region();
                        return Ok(());
                    }
                    written_accounts.insert(authority_address);
                }

                // (c) AUTH_BASE (state) when a net-new delegation indicator is written:
                //     setting a non-null delegation, the authority was not delegated
                //     before the tx, and none was set for it earlier this tx.
                if auth_tuple.address != Address::zero() {
                    if !pre_delegated
                        && !delegation_set_for.contains(&authority_address)
                        && self.increase_state_gas(self.state_gas_auth_base).is_err()
                    {
                        self.fail_prepare_region();
                        return Ok(());
                    }
                    delegation_set_for.insert(authority_address);
                }
            } else if authority_exists {
                // Pre-Amsterdam: existing authority refund (legacy model).
                refunded_gas = refunded_gas
                    .checked_add(REFUND_AUTH_PER_EXISTING_ACCOUNT)
                    .ok_or(InternalError::Overflow)?;
            }

            // 8. Set the code of authority to be 0xef0100 || address. This is a delegation designation.
            let delegation_bytes = [
                &SET_CODE_DELEGATION_BYTES[..],
                auth_tuple.address.as_bytes(),
            ]
            .concat();

            // As a special case, if address is 0x0000000000000000000000000000000000000000 do not write the designation.
            // Clear the account’s code and reset the account’s code hash to the empty hash.
            let code = if auth_tuple.address != Address::zero() {
                delegation_bytes.into()
            } else {
                Bytes::new()
            };
            let code_obj = self.db.build_deployed_code(&code, self.crypto);
            self.update_account_bytecode(authority_address, code_obj)?;

            // 9. Increase the nonce of authority by one.
            self.increment_account_nonce(authority_address)
                .map_err(|e| e.unless_database(TxValidationError::NonceIsMax))?;
        }

        // Pre-Amsterdam legacy refund channel (Amsterdam+ leaves `refunded_gas` at 0).
        if refunded_gas > 0 {
            self.substate.refunded_gas = self
                .substate
                .refunded_gas
                .checked_add(refunded_gas)
                .ok_or(InternalError::Overflow)?;
        }

        // EELS `auth_state_gas_used` lock-in (`interpreter.py`: after `set_delegation`,
        // `evm.auth_state_gas_used = frame_state_gas_used(evm)`,
        // `message.state_gas_reservoir = evm.state_gas_left`, `evm.state_gas_spilled = 0`).
        // Re-seed the frame's state-gas baseline past the committed auth state gas so a
        // later *execution* revert's `refill_frame_state_gas` cannot credit auth state
        // gas back, and zero the frame spill so the auth spill stays consumed. The
        // subsequent prepare-dispatch (create/value/delegation-resolve) charges sit above
        // this baseline and stay refillable on an execution revert. The prep-OOG path
        // instead refills to `prep_baseline_state_gas` (pre-region), so it fully rolls
        // auth back too. Skipped if the auth loop already OOG'd (early return above).
        if amsterdam {
            self.current_call_frame.state_gas_used_at_entry = self.state_gas_used;
            self.current_call_frame.frame_state_gas_spilled = 0;
        }

        Ok(())
    }

    pub fn add_intrinsic_gas(&mut self, intrinsic: &IntrinsicGas) -> Result<(), VMError> {
        add_intrinsic_gas_fields(
            &mut self.current_call_frame,
            &self.env,
            self.tx,
            &mut self.state_gas_used,
            &mut self.intrinsic_state_gas,
            &mut self.state_gas_reservoir,
            &mut self.state_gas_reservoir_initial,
            self.state_gas_storage_set,
            intrinsic,
        )
    }

    // ==================== Gas related functions =======================
    /// Returns `(regular_gas, state_gas)` intrinsic gas for the transaction.
    /// For Amsterdam+, state_gas is the EIP-8037 state portion.
    /// For pre-Amsterdam, state_gas is always 0.
    pub fn get_intrinsic_gas(&self) -> Result<IntrinsicGas, VMError> {
        get_intrinsic_gas_fields(&self.current_call_frame, &self.env, self.tx)
    }
}

/// Field-splitting implementation of [`VM::get_intrinsic_gas`] so `DefaultHook::prepare_execution`
/// can compute intrinsic gas while holding a disjoint [`crate::db::gen_db::LoadedAccountSplit`]
/// borrow on `vm.db`.
#[inline]
pub(crate) fn get_intrinsic_gas_fields(
    current_call_frame: &crate::call_frame::CallFrame,
    env: &Environment,
    tx: &Transaction,
) -> Result<IntrinsicGas, VMError> {
    // Intrinsic Gas = Calldata cost + Create cost + Base cost + Access list cost
    let mut regular_gas: u64 = 0;
    // Amsterdam+ intrinsic state gas is 0 (CREATE/value NEW_ACCOUNT and all EIP-7702
    // auth state charges are levied in the atomic prepare region). Pre-Amsterdam has
    // no state dimension. Kept as a named binding for the `IntrinsicGas` result.
    let state_gas: u64 = 0;
    let fork = env.config.fork;

    // Calldata Cost
    // 4 gas for each zero byte in the transaction data 16 gas for each non-zero byte in the transaction.
    let calldata_cost = if current_call_frame.calldata.is_empty() {
        0
    } else {
        current_call_frame
            .calldata
            .with_slice(gas_cost::tx_calldata)??
    };

    regular_gas = regular_gas.checked_add(calldata_cost).ok_or(OutOfGas)?;

    let is_create = current_call_frame.is_create;

    if fork >= Fork::Amsterdam {
        // EIP-2780 (merged EIPs#11645): resource-based intrinsic gas.
        // The flat 21000 base is decomposed into a sender base + recipient
        // access charge + value-transfer charge. These tx-level sender/to
        // charges are ALWAYS the cold rate; access lists do NOT warm
        // tx-level accounts. Because the intrinsic uses fixed constants
        // (not substate warmth), the cold rate is applied automatically.
        let sender = env.origin;
        let to = tx.to();

        // Sender base: always TX_BASE_COST_AMSTERDAM (12000).
        regular_gas = regular_gas
            .checked_add(tx_base_cost(fork))
            .ok_or(OutOfGas)?;

        // tx.to + tx.value recipient charge (EELS `calculate_intrinsic_cost`
        // items 2-3), shared with `intrinsic_gas_dimensions` and the
        // calldata-floor anchor via `recipient_regular_gas`.
        regular_gas = regular_gas
            .checked_add(gas_cost::recipient_regular_gas(
                &to,
                tx.value(),
                sender,
                fork,
            ))
            .ok_or(OutOfGas)?;

        // Contract-creation: NEW_ACCOUNT state gas is charged in-region by
        // `prepare_execution` (EELS `prepare_dispatch` create branch), not
        // at intrinsic time. Amsterdam+ create intrinsic state is 0.
    } else {
        // Base Cost
        regular_gas = regular_gas.checked_add(TX_BASE_COST).ok_or(OutOfGas)?;

        // Create Cost
        if is_create {
            // https://eips.ethereum.org/EIPS/eip-2#specification
            regular_gas = regular_gas.checked_add(CREATE_BASE_COST).ok_or(OutOfGas)?;
        }
    }

    // EIP-3860 init code words (Shanghai+), unchanged by EIP-2780.
    if is_create && fork >= Fork::Shanghai {
        let number_of_words = &current_call_frame.calldata.len().div_ceil(WORD_SIZE);
        let double_number_of_words: u64 = number_of_words
            .checked_mul(2)
            .ok_or(OutOfGas)?
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?;

        regular_gas = regular_gas
            .checked_add(double_number_of_words)
            .ok_or(OutOfGas)?;
    }

    // Access List Cost
    let mut access_lists_cost: u64 = 0;
    for (_, keys) in tx.access_list() {
        access_lists_cost = access_lists_cost
            .checked_add(gas_cost::access_list_address_cost(fork))
            .ok_or(OutOfGas)?;
        for _ in keys {
            access_lists_cost = access_lists_cost
                .checked_add(gas_cost::access_list_storage_key_cost(fork))
                .ok_or(OutOfGas)?;
        }
    }

    // EIP-7981 (Amsterdam+): access-list data bytes also contribute to the regular arm.
    // access_list_cost += floor_tokens_in_access_list * total_cost_floor_per_token
    // = access_list_bytes * STANDARD_TOKEN_COST * total_cost_floor_per_token
    // Effective: +1280 per address, +2048 per storage key.
    if fork >= Fork::Amsterdam {
        let al_floor_tokens = floor_tokens_in_access_list(tx.access_list());
        let al_data_cost = al_floor_tokens
            .checked_mul(total_cost_floor_per_token(fork))
            .ok_or(InternalError::Overflow)?;
        access_lists_cost = access_lists_cost
            .checked_add(al_data_cost)
            .ok_or(InternalError::Overflow)?;
    }

    regular_gas = regular_gas.checked_add(access_lists_cost).ok_or(OutOfGas)?;

    // Authorization List Cost
    // `unwrap_or_default` will return an empty vec when the `authorization_list` field is None.
    // If the vec is empty, the len will be 0, thus the authorization_list_cost is 0.
    let amount_of_auth_tuples: u64 = match tx.authorization_list() {
        None => 0,
        Some(list) => list
            .len()
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    };

    if fork >= Fork::Amsterdam {
        // EIP-8038 (EELS `calculate_intrinsic_cost`): the per-auth intrinsic regular
        // charge is only `REGULAR_PER_AUTH_BASE_COST` (`PER_AUTH_BASE_COST_AMSTERDAM`,
        // 7816). The ACCOUNT_WRITE (regular) and NEW_ACCOUNT / AUTH_BASE (state)
        // charges are state-dependent and levied in-region by
        // `eip7702_set_access_code` (EELS `set_delegation`), not at intrinsic time.
        // Amsterdam auth intrinsic state is 0.
        let regular_auth_cost = PER_AUTH_BASE_COST_AMSTERDAM
            .checked_mul(amount_of_auth_tuples)
            .ok_or(InternalError::Overflow)?;
        regular_gas = regular_gas.checked_add(regular_auth_cost).ok_or(OutOfGas)?;
    } else {
        let authorization_list_cost = PER_EMPTY_ACCOUNT_COST
            .checked_mul(amount_of_auth_tuples)
            .ok_or(InternalError::Overflow)?;
        regular_gas = regular_gas
            .checked_add(authorization_list_cost)
            .ok_or(OutOfGas)?;
    }

    Ok(IntrinsicGas {
        regular: regular_gas,
        state: state_gas,
        calldata_cost,
    })
}

impl<'a> VM<'a> {
    /// Calculates the minimum gas to be consumed in the transaction.
    pub fn get_min_gas_used(&self) -> Result<u64, VMError> {
        if let Some(cached) = self.cached_min_gas_used {
            return Ok(cached);
        }
        let fork = self.env.config.fork;

        // If the transaction is a CREATE transaction, the calldata is emptied and the bytecode is assigned.
        let tx_calldata;
        let calldata = if self.is_create()? {
            self.current_call_frame.bytecode.code()
        } else {
            // A transaction's own data is owned, so this shares it rather than copying.
            tx_calldata = self.current_call_frame.calldata.to_bytes()?;
            tx_calldata.as_ref()
        };

        // EIP-7976 floor tokens: for the floor arm, all calldata bytes count unweighted.
        // floor_tokens_in_calldata = (zero_bytes + nonzero_bytes) * STANDARD_TOKEN_COST
        // Pre-Amsterdam uses the weighted EIP-7623 formula: (nonzero * 16 + zero * 4) / 4
        let mut tokens_in_calldata: u64 = if fork >= Fork::Amsterdam {
            // EIP-7976: floor tokens = total_bytes * STANDARD_TOKEN_COST (unweighted).
            let total_bytes: u64 = calldata
                .len()
                .try_into()
                .map_err(|_| InternalError::TypeConversion)?;
            total_bytes
                .checked_mul(STANDARD_TOKEN_COST)
                .ok_or(InternalError::Overflow)?
        } else {
            // Pre-Amsterdam: weighted EIP-7623 token count.
            gas_cost::tx_calldata(calldata)? / STANDARD_TOKEN_COST
        };

        // EIP-7981 (Amsterdam+): access-list data bytes fold into the floor-token count.
        // floor_tokens_in_access_list = access_list_bytes * STANDARD_TOKEN_COST
        // where access_list_bytes = 20 * address_count + 32 * storage_key_count.
        if fork >= Fork::Amsterdam {
            let al_floor_tokens = floor_tokens_in_access_list(self.tx.access_list());
            tokens_in_calldata = tokens_in_calldata
                .checked_add(al_floor_tokens)
                .ok_or(InternalError::Overflow)?;
        }

        // EELS `data_floor_gas_cost = total_floor_tokens * TX_DATA_TOKEN_FLOOR + base_regular_gas`
        // where `base_regular_gas = TX_BASE + recipient_regular_gas`. Pre-Amsterdam the floor
        // base stays anchored on bare `tx_base_cost(fork)` (21000); Amsterdam+ (EIP-2780) folds
        // in the recipient/value regular-gas contribution via `recipient_regular_gas`.
        let mut min_gas_used: u64 = tokens_in_calldata
            .checked_mul(total_cost_floor_per_token(fork))
            .ok_or(InternalError::Overflow)?;

        let floor_base = if fork >= Fork::Amsterdam {
            tx_base_cost(fork)
                .checked_add(gas_cost::recipient_regular_gas(
                    &self.tx.to(),
                    self.tx.value(),
                    self.env.origin,
                    fork,
                ))
                .ok_or(InternalError::Overflow)?
        } else {
            tx_base_cost(fork)
        };

        min_gas_used = min_gas_used
            .checked_add(floor_base)
            .ok_or(InternalError::Overflow)?;

        Ok(min_gas_used)
    }

    /// Gets transaction callee, calculating create address if it's a "Create" transaction.
    /// Bool indicates whether it is a `create` transaction or not.
    pub fn get_tx_callee(
        tx: &Transaction,
        db: &mut GeneralizedDatabase,
        env: &Environment,
        substate: &mut Substate,
    ) -> Result<(Address, bool), VMError> {
        match tx.to() {
            TxKind::Call(address_to) => {
                substate.warm_tx_recipient(address_to);

                Ok((address_to, false))
            }

            TxKind::Create => {
                let sender_nonce = db.get_account(env.origin)?.info.nonce;

                let created_address = calculate_create_address(env.origin, sender_nonce);

                substate.warm_tx_recipient(created_address);
                substate.add_created_account(created_address);

                Ok((created_address, true))
            }
        }
    }
}

/// Compute `(regular, state)` intrinsic gas for a transaction without needing
/// a full VM instance. Mirrors `VM::get_intrinsic_gas` but operates on the raw
/// transaction and fork. Amsterdam+ intrinsic state gas is 0 — CREATE/value
/// `NEW_ACCOUNT` and all EIP-7702 auth state charges are levied in the atomic
/// prepare region, not at intrinsic time — so this returns `(regular, 0)` for
/// every fork.
///
/// Used by the block executor to perform the EIP-8037 (PR #2703) per-tx 2D
/// inclusion check before the tx runs.
///
/// `sender` is the transaction's recovered sender; it is required for the
/// EIP-2780 (Amsterdam+) self-transfer rule, which zeroes the recipient and
/// value charges when `sender == tx.to`. The parameter is taken
/// unconditionally so this function stays byte-identical with
/// `VM::get_intrinsic_gas` across every tx shape (guarded by
/// `test_intrinsic_parity_*`). A type-3/type-4 tx can never carry `to == sender`
/// in practice, but the parameter is still threaded through for parity.
pub fn intrinsic_gas_dimensions(
    tx: &Transaction,
    sender: Address,
    fork: Fork,
    _block_gas_limit: u64,
) -> Result<(u64, u64), VMError> {
    let mut regular_gas: u64 = 0;
    let state_gas: u64 = 0;

    // Calldata cost (EIP-2028 weighted)
    let calldata_cost = gas_cost::tx_calldata(tx.data())?;
    regular_gas = regular_gas.checked_add(calldata_cost).ok_or(OutOfGas)?;

    let to = tx.to();
    let is_create = matches!(to, TxKind::Create);

    if fork >= Fork::Amsterdam {
        // EIP-2780 (merged EIPs#11645): resource-based intrinsic gas.
        // Mirror of `VM::get_intrinsic_gas`. These tx-level sender/to charges
        // are ALWAYS the cold rate; access lists do NOT warm tx-level accounts.

        // Sender base: always TX_BASE_COST_AMSTERDAM (12000).
        regular_gas = regular_gas
            .checked_add(tx_base_cost(fork))
            .ok_or(OutOfGas)?;

        // tx.to + tx.value recipient charge (EELS `calculate_intrinsic_cost`
        // items 2-3), shared with `VM::get_intrinsic_gas` and the
        // calldata-floor anchor via `recipient_regular_gas`.
        regular_gas = regular_gas
            .checked_add(gas_cost::recipient_regular_gas(
                &to,
                tx.value(),
                sender,
                fork,
            ))
            .ok_or(OutOfGas)?;

        // Contract-creation: NEW_ACCOUNT state gas is charged in-region by
        // `prepare_execution` (EELS `prepare_dispatch` create branch), not
        // at intrinsic time. Amsterdam+ create intrinsic state is 0.
    } else {
        // Base cost
        regular_gas = regular_gas.checked_add(TX_BASE_COST).ok_or(OutOfGas)?;

        if is_create {
            regular_gas = regular_gas.checked_add(CREATE_BASE_COST).ok_or(OutOfGas)?;
        }
    }

    // EIP-3860 init code words (Shanghai+), unchanged by EIP-2780.
    if is_create && fork >= Fork::Shanghai {
        let words = tx.data().len().div_ceil(WORD_SIZE);
        let double_words: u64 = words
            .checked_mul(2)
            .ok_or(OutOfGas)?
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?;
        regular_gas = regular_gas.checked_add(double_words).ok_or(OutOfGas)?;
    }

    // Access list cost
    let mut access_lists_cost: u64 = 0;
    for (_, keys) in tx.access_list() {
        access_lists_cost = access_lists_cost
            .checked_add(gas_cost::access_list_address_cost(fork))
            .ok_or(OutOfGas)?;
        for _ in keys {
            access_lists_cost = access_lists_cost
                .checked_add(gas_cost::access_list_storage_key_cost(fork))
                .ok_or(OutOfGas)?;
        }
    }

    // EIP-7981 (Amsterdam+): access-list data bytes fold into regular gas
    if fork >= Fork::Amsterdam {
        let al_floor_tokens = floor_tokens_in_access_list(tx.access_list());
        let al_data_cost = al_floor_tokens
            .checked_mul(total_cost_floor_per_token(fork))
            .ok_or(InternalError::Overflow)?;
        access_lists_cost = access_lists_cost
            .checked_add(al_data_cost)
            .ok_or(InternalError::Overflow)?;
    }
    regular_gas = regular_gas.checked_add(access_lists_cost).ok_or(OutOfGas)?;

    // Authorization list cost
    let amount_of_auth_tuples: u64 = match tx.authorization_list() {
        None => 0,
        Some(list) => list
            .len()
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?,
    };

    if fork >= Fork::Amsterdam {
        // EIP-8038 (EELS `calculate_intrinsic_cost`): per-auth intrinsic regular is only
        // `REGULAR_PER_AUTH_BASE_COST` (`PER_AUTH_BASE_COST_AMSTERDAM`, 7816). The
        // ACCOUNT_WRITE / NEW_ACCOUNT / AUTH_BASE charges move to `set_delegation`
        // (in-region). Amsterdam auth intrinsic state is 0. Mirrors `VM::get_intrinsic_gas`.
        let regular_auth_cost = PER_AUTH_BASE_COST_AMSTERDAM
            .checked_mul(amount_of_auth_tuples)
            .ok_or(InternalError::Overflow)?;
        regular_gas = regular_gas.checked_add(regular_auth_cost).ok_or(OutOfGas)?;
    } else {
        let auth_cost = PER_EMPTY_ACCOUNT_COST
            .checked_mul(amount_of_auth_tuples)
            .ok_or(InternalError::Overflow)?;
        regular_gas = regular_gas.checked_add(auth_cost).ok_or(OutOfGas)?;
    }

    Ok((regular_gas, state_gas))
}

/// Standalone EIP-7623/7976/7981 floor gas for a transaction. Mirrors
/// [`VM::get_min_gas_used`] but operates on the raw transaction + fork, so it
/// can be called by mempool admission / the payload builder without needing a
/// VM instance. Returns `TX_BASE_COST + floor_rate * total_floor_tokens`.
///
/// Amsterdam+ uses the unweighted EIP-7976 floor (16 gas/token = 64 gas/byte)
/// and folds EIP-7981 access-list data bytes into the token count. Pre-
/// Amsterdam uses the weighted EIP-7623 formula.
///
/// `sender` is the transaction's recovered sender; it feeds the Amsterdam+
/// floor-base anchor (`tx_base_cost(fork) + recipient_regular_gas(...)`, see
/// EIP-2780), which needs the sender for the self-transfer zero-rule. Unused
/// pre-Amsterdam.
///
/// A mismatch between this and `VM::get_min_gas_used` would cause mempool
/// admission to drift from VM rejection; keep the two in sync. The
/// `test_intrinsic_parity_*` suite also guards this.
pub fn intrinsic_gas_floor(tx: &Transaction, sender: Address, fork: Fork) -> Result<u64, VMError> {
    // EIP-7976: floor tokens count ALL calldata bytes unweighted. For CREATE
    // txs the calldata is the init code. Mirrors `get_min_gas_used`.
    let calldata = tx.data();

    let mut tokens_in_calldata: u64 = if fork >= Fork::Amsterdam {
        let total_bytes: u64 = calldata
            .len()
            .try_into()
            .map_err(|_| InternalError::TypeConversion)?;
        total_bytes
            .checked_mul(STANDARD_TOKEN_COST)
            .ok_or(InternalError::Overflow)?
    } else {
        gas_cost::tx_calldata(calldata)? / STANDARD_TOKEN_COST
    };

    if fork >= Fork::Amsterdam {
        let al_floor_tokens = floor_tokens_in_access_list(tx.access_list());
        tokens_in_calldata = tokens_in_calldata
            .checked_add(al_floor_tokens)
            .ok_or(InternalError::Overflow)?;
    }

    // Floor base: Amsterdam+ anchors on `tx_base_cost(fork) + recipient_regular_gas(...)`
    // (EIP-2780); pre-Amsterdam stays anchored on bare `tx_base_cost(fork)` (21000).
    // Mirrors `get_min_gas_used`.
    let floor_base = if fork >= Fork::Amsterdam {
        tx_base_cost(fork)
            .checked_add(gas_cost::recipient_regular_gas(
                &tx.to(),
                tx.value(),
                sender,
                fork,
            ))
            .ok_or(InternalError::Overflow)?
    } else {
        tx_base_cost(fork)
    };

    tokens_in_calldata
        .checked_mul(total_cost_floor_per_token(fork))
        .ok_or(InternalError::Overflow)?
        .checked_add(floor_base)
        .ok_or(InternalError::Overflow.into())
}

/// Converts Account to LevmAccount
/// The problem with this is that we don't have the storage root.
pub fn account_to_levm_account(account: Account) -> (LevmAccount, Code) {
    (
        LevmAccount {
            info: account.info,
            has_storage: !account.storage.is_empty(), // This is used in scenarios in which the storage is already all in the account. For the Levm Runner
            storage: account.storage.into_iter().collect(),
            status: AccountStatus::Unmodified,
            exists: true,
        },
        account.code,
    )
}

/// `a * b`, or `None` if it overflows 256 bits: [`U256::checked_mul`], with the product of two
/// values below 2^64 (a gas amount and a price, in every transaction's fee arithmetic) taken in
/// 128 bits, where it cannot overflow.
#[inline]
pub(crate) fn checked_mul_small(a: U256, b: U256) -> Option<U256> {
    match (a.0, b.0) {
        // Below 2^64 each, so the 128-bit product never wraps.
        ([a, 0, 0, 0], [b, 0, 0, 0]) => Some(U256::from(u128::from(a).wrapping_mul(u128::from(b)))),
        _ => a.checked_mul(b),
    }
}

/// Converts a U256 value into usize, returning an error if the value is over 32 bits
/// This is generally used for memory offsets and sizes, 32 bits is more than enough for this purpose.
#[inline(always)]
#[expect(clippy::as_conversions)]
pub fn u256_to_usize(val: U256) -> Result<usize, VMError> {
    // OR the three high limbs into one branch instead of a 4-way `||` chain,
    // then a single magnitude check — fewer branches on this hot conversion
    // (MLOAD/MSTORE/MCOPY/CALLDATACOPY/RETURN/... offsets all pass through here).
    if (val.0[1] | val.0[2] | val.0[3]) != 0 || val.0[0] > u32::MAX as u64 {
        return Err(VMError::ExceptionalHalt(ExceptionalHalt::VeryLargeNumber));
    }
    Ok(val.0[0] as usize)
}

/// Converts U256 size and offset to usize.
/// If the size is zero, the offset will be zero regardless of its original value as it is not relevant
#[inline(always)]
pub fn size_offset_to_usize(size: U256, offset: U256) -> Result<(usize, usize), VMError> {
    if size.is_zero() {
        // Offset is irrelevant
        Ok((0, 0))
    } else {
        Ok((u256_to_usize(size)?, u256_to_usize(offset)?))
    }
}

// ==================== EIP-7708 Helper Functions ====================

/// Creates a Transfer log (LOG3) for an ETH transfer, emitted from
/// `log_address`: SYSTEM_ADDRESS for consensus EIP-7708 logs (Amsterdam+) or
/// TRACE_TRANSFER_ADDRESS for `eth_simulateV1` traceTransfers. Which of the two
/// apply is decided in `VM::push_eth_transfer_logs`.
#[inline]
pub fn create_eth_transfer_log(
    log_address: Address,
    from: Address,
    to: Address,
    value: U256,
) -> Log {
    let mut from_topic = [0u8; 32];
    from_topic[12..].copy_from_slice(from.as_bytes());

    let mut to_topic = [0u8; 32];
    to_topic[12..].copy_from_slice(to.as_bytes());

    let data = value.to_big_endian();

    Log {
        address: log_address,
        topics: vec![
            TRANSFER_EVENT_TOPIC,
            H256::from(from_topic),
            H256::from(to_topic),
        ],
        data: Bytes::from(data.to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The authorization message encoded on the stack SHALL be byte for byte the magic byte
    /// followed by the RLP list of the chain id, the address and the nonce, at the bounds of
    /// each length class.
    #[test]
    fn the_authorization_message_matches_its_rlp_encoding() {
        use ethrex_rlp::encode::RLPEncode;
        let chain_ids = [
            U256::zero(),
            U256::one(),
            U256::from(127),
            U256::from(128),
            U256::from(255),
            U256::from(256),
            U256::from(u64::MAX),
            U256::MAX,
        ];
        let nonces = [0, 1, 127, 128, 255, 256, u64::MAX - 1, u64::MAX];
        for chain_id in chain_ids {
            for nonce in nonces {
                let auth_tuple = AuthorizationTuple {
                    chain_id,
                    address: Address::repeat_byte(0xd0),
                    nonce,
                    ..Default::default()
                };
                let mut expected = vec![MAGIC];
                (chain_id, auth_tuple.address, nonce).encode(&mut expected);
                let (message, length) = eip7702_authorization_message(&auth_tuple).unwrap();
                assert_eq!(
                    message.get(..length),
                    Some(expected.as_slice()),
                    "{chain_id} {nonce}"
                );
            }
        }
    }

    /// A blob base fee past 2**256 is out of range, not a failure of the block's setup, and
    /// one within it is exact: at the Prague update fraction, 177 fractions of excess blob
    /// gas give the last multiple within it.
    #[test]
    #[allow(clippy::arithmetic_side_effects)]
    fn a_blob_base_fee_past_256_bits_is_out_of_range() {
        let config = EVMConfig::new(Fork::Prague, EVMConfig::canonical_values(Fork::Prague));
        let fraction = config.blob_schedule.base_fee_update_fraction;
        let fee = |excess: u64| get_base_fee_per_blob_gas(Some(excess), &config);

        let last = fake_exponential(U256::one(), (177 * fraction).into(), fraction).unwrap();
        assert!(last < BLOB_BASE_FEE_OUT_OF_RANGE);
        assert_eq!(fee(177 * fraction), Ok(last));
        for excess in [178 * fraction, u64::MAX] {
            assert_eq!(fee(excess), Ok(BLOB_BASE_FEE_OUT_OF_RANGE), "{excess}");
        }
    }

    /// Blob gas whose cost passes 2**256, at its cap or at the block's fee, makes the
    /// transaction invalid, as any other cost past its sender's balance does.
    #[test]
    #[allow(clippy::arithmetic_side_effects)]
    fn a_blob_gas_cost_past_256_bits_is_unaffordable() {
        let unaffordable = Err(TxValidationError::InsufficientAccountFunds.into());
        let blob = [H256::zero()];
        for fee in [
            U256::MAX / BLOB_GAS_PER_BLOB + 1,
            BLOB_BASE_FEE_OUT_OF_RANGE,
        ] {
            assert_eq!(get_max_blob_gas_price(&blob, Some(fee)), unaffordable);
            assert_eq!(calculate_blob_gas_cost(&blob, fee), unaffordable);
            // A transaction without blobs buys no blob gas, whatever the fee.
            assert_eq!(calculate_blob_gas_cost(&[], fee), Ok(U256::zero()));
        }
        let fee = U256::MAX / BLOB_GAS_PER_BLOB;
        let cost = Ok(fee * BLOB_GAS_PER_BLOB);
        assert_eq!(get_max_blob_gas_price(&blob, Some(fee)), cost);
        assert_eq!(calculate_blob_gas_cost(&blob, fee), cost);
    }

    /// The fast product matches the full one on values at and around every limb boundary,
    /// including products that overflow 256 bits.
    #[test]
    fn checked_mul_small_matches_checked_mul() {
        let values = [
            U256::zero(),
            U256::one(),
            U256::from(21_000u64),
            U256::from(u32::MAX),
            U256::from(u64::MAX),
            U256::from(u64::MAX) + 1,
            U256::from(u128::MAX),
            U256::from(u128::MAX) + 1,
            U256::one() << 192,
            U256::MAX >> 1,
            U256::MAX,
        ];
        for a in values {
            for b in values {
                assert_eq!(checked_mul_small(a, b), a.checked_mul(b), "{a} * {b}");
            }
        }
    }
}
