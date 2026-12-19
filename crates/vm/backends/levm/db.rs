use ethrex_common::U256 as CoreU256;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{AccountState, Code, CodeMetadata};
use ethrex_common::{Address as CoreAddress, H256 as CoreH256};
use ethrex_levm::db::{AccountStateWithHint, Database as LevmDatabase, StateRootProvenance};

use crate::VmDatabase;
use crate::db::DynVmDatabase;
use ethrex_levm::errors::DatabaseError;
use std::collections::HashMap;
use std::result::Result;
use std::sync::{Arc, Mutex};

/// What a block's execution read from the state beneath it, as its witness needs it: the
/// accounts and the slots of each, the bytecodes, and the block hashes. Cloning shares the
/// log, so a [`DatabaseLogger`] can record into one its caller keeps.
#[derive(Clone, Default)]
pub struct WitnessReadLog {
    pub block_hashes_accessed: Arc<Mutex<HashMap<u64, CoreH256>>>,
    pub state_accessed: Arc<Mutex<HashMap<CoreAddress, Vec<CoreH256>>>>,
    pub code_accessed: Arc<Mutex<Vec<CoreH256>>>,
}

/// The reads of a [`WitnessReadLog`], taken out of it.
#[derive(Clone, Debug, Default)]
pub struct WitnessReads {
    /// Block hashes read, by block number.
    pub block_hashes: HashMap<u64, CoreH256>,
    /// Accounts read, each with the slots read from it, in read order and possibly repeated.
    pub state: HashMap<CoreAddress, Vec<CoreH256>>,
    /// Bytecode hashes read, in read order and possibly repeated.
    pub codes: Vec<CoreH256>,
}

impl WitnessReadLog {
    /// Takes the reads logged so far, leaving the log empty.
    pub fn take(&self) -> Result<WitnessReads, DatabaseError> {
        let lock_error = || DatabaseError::Custom("Could not lock mutex".to_string());
        Ok(WitnessReads {
            block_hashes: std::mem::take(
                &mut *self
                    .block_hashes_accessed
                    .lock()
                    .map_err(|_| lock_error())?,
            ),
            state: std::mem::take(&mut *self.state_accessed.lock().map_err(|_| lock_error())?),
            codes: std::mem::take(&mut *self.code_accessed.lock().map_err(|_| lock_error())?),
        })
    }
}

/// Records every state read made through it into a [`WitnessReadLog`].
///
/// It answers no read from memory itself (`cached_*` and `peek_account_code` keep their
/// `None` defaults), so whatever sits above it reads everything through it and every read is
/// logged, whether or not the store beneath it caches. Placed directly beneath the block's
/// executor, it logs exactly the reads that execution makes.
#[derive(Clone)]
pub struct DatabaseLogger {
    pub block_hashes_accessed: Arc<Mutex<HashMap<u64, CoreH256>>>,
    pub state_accessed: Arc<Mutex<HashMap<CoreAddress, Vec<CoreH256>>>>,
    pub code_accessed: Arc<Mutex<Vec<CoreH256>>>,
    pub store: Arc<dyn LevmDatabase>,
}

impl DatabaseLogger {
    pub fn new(store: Arc<dyn LevmDatabase>) -> Self {
        Self::with_log(store, &WitnessReadLog::default())
    }

    /// A logger over `store` that records into `log`.
    pub fn with_log(store: Arc<dyn LevmDatabase>, log: &WitnessReadLog) -> Self {
        Self {
            block_hashes_accessed: log.block_hashes_accessed.clone(),
            state_accessed: log.state_accessed.clone(),
            code_accessed: log.code_accessed.clone(),
            store,
        }
    }

    /// The log this logger records into.
    pub fn log(&self) -> WitnessReadLog {
        WitnessReadLog {
            block_hashes_accessed: self.block_hashes_accessed.clone(),
            state_accessed: self.state_accessed.clone(),
            code_accessed: self.code_accessed.clone(),
        }
    }

    fn record_accounts(&self, addresses: &[CoreAddress]) -> Result<(), DatabaseError> {
        let mut state = self
            .state_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
        for address in addresses {
            state.entry(*address).or_default();
        }
        Ok(())
    }

    fn record_slots(&self, keys: &[(CoreAddress, CoreH256)]) -> Result<(), DatabaseError> {
        let mut state = self
            .state_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
        for (address, key) in keys {
            state.entry(*address).or_default().push(*key);
        }
        Ok(())
    }

    fn record_codes(&self, code_hashes: &[CoreH256]) -> Result<(), DatabaseError> {
        self.code_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
            .extend(
                code_hashes
                    .iter()
                    .filter(|hash| **hash != *EMPTY_KECCAK_HASH)
                    .copied(),
            );
        Ok(())
    }
}

impl LevmDatabase for DatabaseLogger {
    fn has_synthetic_accounts(&self) -> bool {
        self.store.as_ref().has_synthetic_accounts()
    }

    fn state_root_provenance(&self) -> StateRootProvenance {
        self.store.as_ref().state_root_provenance()
    }

    fn record_block_writes(&self, updates: &[ethrex_common::types::AccountUpdate]) {
        self.store.as_ref().record_block_writes(updates);
    }

    fn record_block_writes_compact(&self, batch: &ethrex_common::types::CompactAccountUpdateBatch) {
        self.store.as_ref().record_block_writes_compact(batch);
    }

    fn get_account_state(&self, address: CoreAddress) -> Result<AccountState, DatabaseError> {
        self.state_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
            .entry(address)
            .or_default();
        let state = self.store.as_ref().get_account_state(address)?;
        Ok(state)
    }

    fn account_exists(&self, address: CoreAddress) -> Result<bool, DatabaseError> {
        self.state_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
            .entry(address)
            .or_default();
        self.store.as_ref().account_exists(address)
    }

    fn get_account_state_opt(
        &self,
        address: CoreAddress,
    ) -> Result<Option<AccountState>, DatabaseError> {
        self.state_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
            .entry(address)
            .or_default();
        self.store.as_ref().get_account_state_opt(address)
    }

    fn get_account_state_with_root_hint(
        &self,
        address: CoreAddress,
    ) -> Result<AccountStateWithHint, DatabaseError> {
        self.state_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
            .entry(address)
            .or_default();
        self.store
            .as_ref()
            .get_account_state_with_root_hint(address)
    }

    fn get_storage_value(
        &self,
        address: CoreAddress,
        key: CoreH256,
    ) -> Result<CoreU256, DatabaseError> {
        self.state_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
            .entry(address)
            .and_modify(|keys| keys.push(key))
            .or_insert(vec![key]);
        self.store.as_ref().get_storage_value(address, key)
    }

    fn get_storage_value_with_root(
        &self,
        address: CoreAddress,
        key: CoreH256,
        storage_root: CoreH256,
        hashed_address: Option<CoreH256>,
    ) -> Result<CoreU256, DatabaseError> {
        self.state_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
            .entry(address)
            .and_modify(|keys| keys.push(key))
            .or_insert(vec![key]);
        self.store
            .as_ref()
            .get_storage_value_with_root(address, key, storage_root, hashed_address)
    }

    fn get_block_hash(&self, block_number: u64) -> Result<CoreH256, DatabaseError> {
        let block_hash = self.store.as_ref().get_block_hash(block_number)?;
        self.block_hashes_accessed
            .lock()
            .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
            .insert(block_number, block_hash);
        Ok(block_hash)
    }

    fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
        self.store.as_ref().get_chain_config()
    }

    fn get_account_code(&self, code_hash: CoreH256) -> Result<Code, DatabaseError> {
        if code_hash != *EMPTY_KECCAK_HASH {
            let mut code_accessed = self
                .code_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            code_accessed.push(code_hash);
        }
        self.store.as_ref().get_account_code(code_hash)
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        self.store.as_ref().code_cache_budget_bytes()
    }

    fn prefetch_codes(&self, code_hashes: &[CoreH256]) -> Result<u64, DatabaseError> {
        // Record before delegating, exactly as the per-hash path does, so a batched
        // read cannot leave the witness short of a bytecode it observed.
        {
            let mut code_accessed = self
                .code_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            code_accessed.extend(
                code_hashes
                    .iter()
                    .filter(|h| **h != *EMPTY_KECCAK_HASH)
                    .copied(),
            );
        }
        self.store.as_ref().prefetch_codes(code_hashes)
    }

    fn precompile_cache(&self) -> Option<&ethrex_levm::precompiles::PrecompileCache> {
        // Precompile results depend on their input only, not on state.
        self.store.precompile_cache()
    }

    // The batched reads record every item, as their loop defaults would through the
    // single reads above, and keep the store's batched read path.

    fn get_account_states_batch(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        self.record_accounts(addresses)?;
        self.store.get_account_states_batch(addresses)
    }

    fn get_account_states_batch_counted(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<
        (
            Vec<AccountState>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.record_accounts(addresses)?;
        self.store.get_account_states_batch_counted(addresses)
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        self.record_accounts(addresses)?;
        self.store
            .get_account_states_batch_with_root_hints(addresses)
    }

    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<
        (
            Vec<AccountStateWithHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.record_accounts(addresses)?;
        self.store
            .get_account_states_batch_counted_with_root_hints(addresses)
    }

    fn get_storage_values_batch(
        &self,
        keys: &[(CoreAddress, CoreH256)],
    ) -> Result<Vec<CoreU256>, DatabaseError> {
        self.record_slots(keys)?;
        self.store.get_storage_values_batch(keys)
    }

    fn get_storage_values_batch_counted(
        &self,
        keys: &[(CoreAddress, CoreH256)],
    ) -> Result<
        (
            Vec<CoreU256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.record_slots(keys)?;
        self.store.get_storage_values_batch_counted(keys)
    }

    fn get_account_codes_batch(
        &self,
        code_hashes: &[CoreH256],
    ) -> Result<Vec<Option<Code>>, DatabaseError> {
        self.record_codes(code_hashes)?;
        self.store.get_account_codes_batch(code_hashes)
    }

    fn get_account_codes_batch_counted(
        &self,
        code_hashes: &[CoreH256],
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        self.record_codes(code_hashes)?;
        self.store.get_account_codes_batch_counted(code_hashes)
    }

    fn get_code_metadata(&self, code_hash: CoreH256) -> Result<CodeMetadata, DatabaseError> {
        // A size-only read still observes the bytecode, so the witness must carry it:
        // EIP-8025 stateless validation recomputes the length from the code itself, and
        // that is also how `ExecutionWitness::get_code_metadata` answers.
        if code_hash != *EMPTY_KECCAK_HASH {
            self.code_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?
                .push(code_hash);
        }
        self.store.get_code_metadata(code_hash)
    }
}

/// Runs a read of the store beneath a block's cache. With rayon, the executing thread counts
/// those of its reads that wait on the disk (see `ReadAhead`).
fn store_read<T>(read: impl FnOnce() -> T) -> T {
    #[cfg(feature = "rayon")]
    {
        super::timed_store_read(read)
    }
    #[cfg(not(feature = "rayon"))]
    {
        read()
    }
}

impl LevmDatabase for DynVmDatabase {
    fn get_account_state(&self, address: CoreAddress) -> Result<AccountState, DatabaseError> {
        let acc_state = store_read(|| <dyn VmDatabase>::get_account_state(self.as_ref(), address))
            .map_err(|e| DatabaseError::Custom(e.to_string()))?
            .unwrap_or_default();

        Ok(acc_state)
    }

    fn state_root_provenance(&self) -> StateRootProvenance {
        <dyn VmDatabase>::state_root_provenance(self.as_ref())
    }

    fn record_block_writes_compact(
        &self,
        _batch: &ethrex_common::types::CompactAccountUpdateBatch,
    ) {
    }

    fn get_account_state_with_root_hint(
        &self,
        address: CoreAddress,
    ) -> Result<AccountStateWithHint, DatabaseError> {
        let (state_opt, root_hint) = store_read(|| {
            <dyn VmDatabase>::get_account_state_with_root_hint(self.as_ref(), address)
        })
        .map_err(|e| DatabaseError::Custom(e.to_string()))?;
        Ok((state_opt.unwrap_or_default(), root_hint))
    }

    fn account_exists(&self, address: CoreAddress) -> Result<bool, DatabaseError> {
        store_read(|| <dyn VmDatabase>::account_exists(self.as_ref(), address))
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn get_account_state_opt(
        &self,
        address: CoreAddress,
    ) -> Result<Option<AccountState>, DatabaseError> {
        store_read(|| <dyn VmDatabase>::get_account_state(self.as_ref(), address))
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn get_account_states_batch(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        let states = <dyn VmDatabase>::get_account_states_batch(self.as_ref(), addresses)
            .map_err(|e| DatabaseError::Custom(e.to_string()))?;
        Ok(states
            .into_iter()
            .map(|opt| opt.unwrap_or_default())
            .collect())
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        let states =
            <dyn VmDatabase>::get_account_states_batch_with_root_hints(self.as_ref(), addresses)
                .map_err(|e| DatabaseError::Custom(e.to_string()))?;
        Ok(states
            .into_iter()
            .map(|(state_opt, root_hint)| (state_opt.unwrap_or_default(), root_hint))
            .collect())
    }

    fn get_account_states_batch_counted(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<
        (
            Vec<AccountState>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let (states, read_counts) =
            <dyn VmDatabase>::get_account_states_batch_counted(self.as_ref(), addresses)
                .map_err(|e| DatabaseError::Custom(e.to_string()))?;
        Ok((
            states
                .into_iter()
                .map(|opt| opt.unwrap_or_default())
                .collect(),
            read_counts,
        ))
    }

    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<
        (
            Vec<AccountStateWithHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let (states, read_counts) =
            <dyn VmDatabase>::get_account_states_batch_counted_with_root_hints(
                self.as_ref(),
                addresses,
            )
            .map_err(|e| DatabaseError::Custom(e.to_string()))?;
        Ok((
            states
                .into_iter()
                .map(|(state_opt, root_hint)| (state_opt.unwrap_or_default(), root_hint))
                .collect(),
            read_counts,
        ))
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        <dyn VmDatabase>::code_cache_budget_bytes(self.as_ref())
    }

    fn get_storage_value(
        &self,
        address: CoreAddress,
        key: CoreH256,
    ) -> Result<ethrex_common::U256, DatabaseError> {
        Ok(
            store_read(|| <dyn VmDatabase>::get_storage_slot(self.as_ref(), address, key))
                .map_err(|e| DatabaseError::Custom(e.to_string()))?
                .unwrap_or_default(),
        )
    }

    fn get_storage_value_with_root(
        &self,
        address: CoreAddress,
        key: CoreH256,
        storage_root: CoreH256,
        hashed_address: Option<CoreH256>,
    ) -> Result<ethrex_common::U256, DatabaseError> {
        Ok(store_read(|| {
            <dyn VmDatabase>::get_storage_slot_with_root(
                self.as_ref(),
                address,
                key,
                storage_root,
                hashed_address,
            )
        })
        .map_err(|e| DatabaseError::Custom(e.to_string()))?
        .unwrap_or_default())
    }

    fn peek_account_code(&self, code_hash: CoreH256) -> Option<Code> {
        <dyn VmDatabase>::peek_account_code(self.as_ref(), code_hash)
    }

    fn get_storage_values_batch(
        &self,
        keys: &[(CoreAddress, CoreH256)],
    ) -> Result<Vec<CoreU256>, DatabaseError> {
        let values = <dyn VmDatabase>::get_storage_slots_batch(self.as_ref(), keys)
            .map_err(|e| DatabaseError::Custom(e.to_string()))?;
        Ok(values
            .into_iter()
            .map(|opt| opt.unwrap_or_default())
            .collect())
    }

    fn get_storage_values_batch_counted(
        &self,
        keys: &[(CoreAddress, CoreH256)],
    ) -> Result<
        (
            Vec<CoreU256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        let (values, read_counts) =
            <dyn VmDatabase>::get_storage_slots_batch_counted(self.as_ref(), keys)
                .map_err(|e| DatabaseError::Custom(e.to_string()))?;
        Ok((
            values
                .into_iter()
                .map(|opt| opt.unwrap_or_default())
                .collect(),
            read_counts,
        ))
    }

    fn get_block_hash(&self, block_number: u64) -> Result<CoreH256, DatabaseError> {
        <dyn VmDatabase>::get_block_hash(self.as_ref(), block_number)
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
        <dyn VmDatabase>::get_chain_config(self.as_ref())
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn get_account_code(&self, code_hash: CoreH256) -> Result<Code, DatabaseError> {
        store_read(|| <dyn VmDatabase>::get_account_code(self.as_ref(), code_hash))
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn get_account_codes_batch(
        &self,
        code_hashes: &[CoreH256],
    ) -> Result<Vec<Option<Code>>, DatabaseError> {
        <dyn VmDatabase>::get_account_codes_batch(self.as_ref(), code_hashes)
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn get_account_codes_batch_counted(
        &self,
        code_hashes: &[CoreH256],
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        <dyn VmDatabase>::get_account_codes_batch_counted(self.as_ref(), code_hashes)
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn get_code_metadata(&self, code_hash: CoreH256) -> Result<CodeMetadata, DatabaseError> {
        store_read(|| <dyn VmDatabase>::get_code_metadata(self.as_ref(), code_hash))
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn supports_ira_read_arena(&self) -> bool {
        <dyn VmDatabase>::supports_ira_read_arena(self.as_ref())
    }

    fn ira_arena_recommended(&self) -> bool {
        <dyn VmDatabase>::ira_arena_recommended(self.as_ref())
    }

    fn prepare_ira_primary(
        &self,
        accounts: &[CoreAddress],
        slots: &[(CoreAddress, CoreH256)],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, DatabaseError> {
        <dyn VmDatabase>::prepare_ira_primary(self.as_ref(), accounts, slots, cancel)
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    fn prepare_ira_from_bal(
        &self,
        bal: &ethrex_common::types::block_access_list::BlockAccessList,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, DatabaseError> {
        <dyn VmDatabase>::prepare_ira_from_bal(self.as_ref(), bal, cancel)
            .map_err(|e| DatabaseError::Custom(e.to_string()))
    }

    #[allow(clippy::type_complexity)]
    fn get_mixed_state_batch_counted_with_root_hints(
        &self,
        accounts: &[CoreAddress],
        slots: &[(CoreAddress, CoreH256)],
        measure_io: bool,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<
        Option<(
            Vec<(AccountState, Option<ethrex_levm::db::StorageRootHint>)>,
            Vec<CoreU256>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        )>,
        DatabaseError,
    > {
        let Some((accts, slts, counts)) =
            <dyn VmDatabase>::get_mixed_state_batch_counted_with_root_hints(
                self.as_ref(),
                accounts,
                slots,
                measure_io,
                cancel,
            )
            .map_err(|e| DatabaseError::Custom(e.to_string()))?
        else {
            return Ok(None);
        };
        let out_accts = accts
            .into_iter()
            .map(|(st_opt, hint)| (st_opt.unwrap_or_default(), hint))
            .collect();
        let out_slots = slts.into_iter().map(|v| v.unwrap_or_default()).collect();
        Ok(Some((out_accts, out_slots, counts)))
    }

    fn cancel_ira_arena(&self) {
        <dyn VmDatabase>::cancel_ira_arena(self.as_ref());
    }

    fn is_ira_arena_cancelled(&self) -> bool {
        <dyn VmDatabase>::is_ira_arena_cancelled(self.as_ref())
    }
}
