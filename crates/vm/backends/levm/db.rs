use ethrex_common::U256 as CoreU256;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{AccountState, Code, CodeMetadata};
use ethrex_common::{Address as CoreAddress, H256 as CoreH256};
use ethrex_levm::db::{AccountStateWithHint, Database as LevmDatabase};

use crate::VmDatabase;
use crate::db::DynVmDatabase;
use ethrex_levm::errors::DatabaseError;
use std::collections::HashMap;
use std::result::Result;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct DatabaseLogger {
    pub block_hashes_accessed: Arc<Mutex<HashMap<u64, CoreH256>>>,
    pub state_accessed: Arc<Mutex<HashMap<CoreAddress, Vec<CoreH256>>>>,
    pub code_accessed: Arc<Mutex<Vec<CoreH256>>>,
    pub store: Arc<dyn LevmDatabase>,
}

impl DatabaseLogger {
    pub fn new(store: Arc<dyn LevmDatabase>) -> Self {
        Self {
            block_hashes_accessed: Arc::new(Mutex::new(HashMap::new())),
            state_accessed: Arc::new(Mutex::new(HashMap::new())),
            code_accessed: Arc::new(Mutex::new(vec![])),
            store,
        }
    }
}

impl LevmDatabase for DatabaseLogger {
    fn certifies_storage_roots(&self) -> bool {
        self.store.as_ref().certifies_storage_roots()
    }

    fn has_synthetic_accounts(&self) -> bool {
        self.store.as_ref().has_synthetic_accounts()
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

    fn get_account_states_batch(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<Vec<AccountState>, DatabaseError> {
        let states = self.store.as_ref().get_account_states_batch(addresses)?;
        if states.len() != addresses.len() {
            return Err(DatabaseError::Custom(format!(
                "get_account_states_batch returned {} states for {} addresses",
                states.len(),
                addresses.len()
            )));
        }
        {
            let mut accessed = self
                .state_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            for &address in addresses {
                accessed.entry(address).or_default();
            }
        }
        Ok(states)
    }

    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[CoreAddress],
    ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
        let states = self
            .store
            .as_ref()
            .get_account_states_batch_with_root_hints(addresses)?;
        if states.len() != addresses.len() {
            return Err(DatabaseError::Custom(format!(
                "get_account_states_batch_with_root_hints returned {} states for {} addresses",
                states.len(),
                addresses.len()
            )));
        }
        {
            let mut accessed = self
                .state_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            for &address in addresses {
                accessed.entry(address).or_default();
            }
        }
        Ok(states)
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
        let (states, counts) = self
            .store
            .as_ref()
            .get_account_states_batch_counted(addresses)?;
        if states.len() != addresses.len() {
            return Err(DatabaseError::Custom(format!(
                "get_account_states_batch_counted returned {} states for {} addresses",
                states.len(),
                addresses.len()
            )));
        }
        {
            let mut accessed = self
                .state_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            for &address in addresses {
                accessed.entry(address).or_default();
            }
        }
        Ok((states, counts))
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
        let (states, counts) = self
            .store
            .as_ref()
            .get_account_states_batch_counted_with_root_hints(addresses)?;
        if states.len() != addresses.len() {
            return Err(DatabaseError::Custom(format!(
                "get_account_states_batch_counted_with_root_hints returned {} states for {} addresses",
                states.len(),
                addresses.len()
            )));
        }
        {
            let mut accessed = self
                .state_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            for &address in addresses {
                accessed.entry(address).or_default();
            }
        }
        Ok((states, counts))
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

    fn get_storage_values_batch(
        &self,
        keys: &[(CoreAddress, CoreH256)],
    ) -> Result<Vec<CoreU256>, DatabaseError> {
        let values = self.store.as_ref().get_storage_values_batch(keys)?;
        if values.len() != keys.len() {
            return Err(DatabaseError::Custom(format!(
                "get_storage_values_batch returned {} values for {} keys",
                values.len(),
                keys.len()
            )));
        }
        {
            let mut accessed = self
                .state_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            for &(address, key) in keys {
                accessed
                    .entry(address)
                    .and_modify(|slot_keys| slot_keys.push(key))
                    .or_insert_with(|| vec![key]);
            }
        }
        Ok(values)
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
        let (values, counts) = self.store.as_ref().get_storage_values_batch_counted(keys)?;
        if values.len() != keys.len() {
            return Err(DatabaseError::Custom(format!(
                "get_storage_values_batch_counted returned {} values for {} keys",
                values.len(),
                keys.len()
            )));
        }
        {
            let mut accessed = self
                .state_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            for &(address, key) in keys {
                accessed
                    .entry(address)
                    .and_modify(|slot_keys| slot_keys.push(key))
                    .or_insert_with(|| vec![key]);
            }
        }
        Ok((values, counts))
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

    fn get_account_codes_batch(
        &self,
        code_hashes: &[CoreH256],
    ) -> Result<Vec<Option<Code>>, DatabaseError> {
        let codes = self.store.as_ref().get_account_codes_batch(code_hashes)?;
        if codes.len() != code_hashes.len() {
            return Err(DatabaseError::Custom(format!(
                "get_account_codes_batch returned {} codes for {} hashes",
                codes.len(),
                code_hashes.len()
            )));
        }
        {
            let mut code_accessed = self
                .code_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            code_accessed.extend(
                code_hashes
                    .iter()
                    .zip(codes.iter())
                    .filter(|(h, code)| code.is_some() && **h != *EMPTY_KECCAK_HASH)
                    .map(|(h, _)| *h),
            );
        }
        Ok(codes)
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
        let (codes, counts) = self
            .store
            .as_ref()
            .get_account_codes_batch_counted(code_hashes)?;
        if codes.len() != code_hashes.len() {
            return Err(DatabaseError::Custom(format!(
                "get_account_codes_batch_counted returned {} codes for {} hashes",
                codes.len(),
                code_hashes.len()
            )));
        }
        {
            let mut code_accessed = self
                .code_accessed
                .lock()
                .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
            code_accessed.extend(
                code_hashes
                    .iter()
                    .zip(codes.iter())
                    .filter(|(h, code)| code.is_some() && **h != *EMPTY_KECCAK_HASH)
                    .map(|(h, _)| *h),
            );
        }
        Ok((codes, counts))
    }

    fn code_cache_budget_bytes(&self) -> u64 {
        self.store.as_ref().code_cache_budget_bytes()
    }

    fn prefetch_codes(&self, code_hashes: &[CoreH256]) -> Result<u64, DatabaseError> {
        let (warmed, _) = self.prefetch_codes_batched(code_hashes, false)?;
        Ok(warmed)
    }

    fn prefetch_codes_batched(
        &self,
        code_hashes: &[CoreH256],
        measure_io: bool,
    ) -> Result<
        (
            u64,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        DatabaseError,
    > {
        // Try the backing store's absence-aware batch reader first (using the counted variant
        // when measurement is enabled so cold multi-get reads are attributed properly). Reject
        // malformed batch lengths, and fall back to best-effort point reads on error so backends
        // using the default batch loop still skip absent hashes per `prefetch_codes`'s contract
        // without recording absent hashes in `code_accessed`.
        let batch_result = if measure_io {
            self.store
                .as_ref()
                .get_account_codes_batch_counted(code_hashes)
        } else {
            self.store
                .as_ref()
                .get_account_codes_batch(code_hashes)
                .map(|codes| {
                    (
                        codes,
                        ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
                    )
                })
        };
        match batch_result {
            Ok((codes, counts)) => {
                if codes.len() != code_hashes.len() {
                    return Err(DatabaseError::Custom(format!(
                        "get_account_codes_batch returned {} codes for {} hashes",
                        codes.len(),
                        code_hashes.len()
                    )));
                }
                {
                    let mut code_accessed = self
                        .code_accessed
                        .lock()
                        .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
                    code_accessed.extend(
                        code_hashes
                            .iter()
                            .zip(codes.iter())
                            .filter(|(h, code)| code.is_some() && **h != *EMPTY_KECCAK_HASH)
                            .map(|(h, _)| *h),
                    );
                }
                let warmed = codes.iter().flatten().fold(0u64, |acc, code| {
                    acc.saturating_add(u64::try_from(code.size()).unwrap_or(u64::MAX))
                });
                Ok((warmed, counts))
            }
            Err(_) => {
                let scope =
                    measure_io.then(ethrex_common::utils::backend_read_metrics::Scope::enter);
                let mut warmed = 0u64;
                let mut found_hashes = Vec::new();
                for &hash in code_hashes {
                    if let Ok(code) = self.store.as_ref().get_account_code(hash) {
                        if hash != *EMPTY_KECCAK_HASH {
                            found_hashes.push(hash);
                        }
                        warmed =
                            warmed.saturating_add(u64::try_from(code.size()).unwrap_or(u64::MAX));
                    }
                }
                if !found_hashes.is_empty() {
                    let mut code_accessed = self
                        .code_accessed
                        .lock()
                        .map_err(|_| DatabaseError::Custom("Could not lock mutex".to_string()))?;
                    code_accessed.extend(found_hashes);
                }
                let counts = scope.map_or(
                    ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO,
                    |s| {
                        let (disk, total) = s.take();
                        ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_point_reads(
                            disk, total,
                        )
                    },
                );
                Ok((warmed, counts))
            }
        }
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
    fn certifies_storage_roots(&self) -> bool {
        <dyn VmDatabase>::certifies_storage_roots(self.as_ref())
    }

    fn get_account_state(&self, address: CoreAddress) -> Result<AccountState, DatabaseError> {
        let acc_state = store_read(|| <dyn VmDatabase>::get_account_state(self.as_ref(), address))
            .map_err(|e| DatabaseError::Custom(e.to_string()))?
            .unwrap_or_default();

        Ok(acc_state)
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::utils::backend_read_metrics::BatchReadCounts;

    struct ShortBatchDb;

    impl LevmDatabase for ShortBatchDb {
        fn get_account_state(&self, _address: CoreAddress) -> Result<AccountState, DatabaseError> {
            Ok(AccountState::default())
        }

        fn get_account_states_batch(
            &self,
            _addresses: &[CoreAddress],
        ) -> Result<Vec<AccountState>, DatabaseError> {
            Ok(Vec::new())
        }

        fn get_account_states_batch_with_root_hints(
            &self,
            _addresses: &[CoreAddress],
        ) -> Result<Vec<AccountStateWithHint>, DatabaseError> {
            Ok(Vec::new())
        }

        fn get_account_states_batch_counted(
            &self,
            _addresses: &[CoreAddress],
        ) -> Result<(Vec<AccountState>, BatchReadCounts), DatabaseError> {
            Ok((Vec::new(), BatchReadCounts::ZERO))
        }

        fn get_account_states_batch_counted_with_root_hints(
            &self,
            _addresses: &[CoreAddress],
        ) -> Result<(Vec<AccountStateWithHint>, BatchReadCounts), DatabaseError> {
            Ok((Vec::new(), BatchReadCounts::ZERO))
        }

        fn get_storage_value(
            &self,
            _address: CoreAddress,
            _key: CoreH256,
        ) -> Result<CoreU256, DatabaseError> {
            Ok(CoreU256::zero())
        }

        fn get_storage_values_batch(
            &self,
            _keys: &[(CoreAddress, CoreH256)],
        ) -> Result<Vec<CoreU256>, DatabaseError> {
            Ok(Vec::new())
        }

        fn get_storage_values_batch_counted(
            &self,
            _keys: &[(CoreAddress, CoreH256)],
        ) -> Result<(Vec<CoreU256>, BatchReadCounts), DatabaseError> {
            Ok((Vec::new(), BatchReadCounts::ZERO))
        }

        fn get_block_hash(&self, _block_number: u64) -> Result<CoreH256, DatabaseError> {
            Ok(CoreH256::zero())
        }

        fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
            Ok(ethrex_common::types::ChainConfig::default())
        }

        fn get_account_code(&self, _code_hash: CoreH256) -> Result<Code, DatabaseError> {
            Ok(Code::default())
        }

        fn get_account_codes_batch(
            &self,
            _code_hashes: &[CoreH256],
        ) -> Result<Vec<Option<Code>>, DatabaseError> {
            Ok(Vec::new())
        }

        fn get_account_codes_batch_counted(
            &self,
            _code_hashes: &[CoreH256],
        ) -> Result<(Vec<Option<Code>>, BatchReadCounts), DatabaseError> {
            Ok((Vec::new(), BatchReadCounts::ZERO))
        }

        fn get_code_metadata(&self, _code_hash: CoreH256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    #[test]
    fn database_logger_rejects_malformed_batches_without_recording_accesses() {
        let logger = DatabaseLogger::new(Arc::new(ShortBatchDb));
        let addr = CoreAddress::from_low_u64_be(1);
        let slot = CoreH256::from_low_u64_be(2);
        let code_hash = CoreH256::from_low_u64_be(3);

        assert!(logger.get_account_states_batch(&[addr]).is_err());
        assert!(
            logger
                .get_account_states_batch_with_root_hints(&[addr])
                .is_err()
        );
        assert!(logger.get_account_states_batch_counted(&[addr]).is_err());
        assert!(
            logger
                .get_account_states_batch_counted_with_root_hints(&[addr])
                .is_err()
        );
        assert!(logger.get_storage_values_batch(&[(addr, slot)]).is_err());
        assert!(
            logger
                .get_storage_values_batch_counted(&[(addr, slot)])
                .is_err()
        );
        assert!(logger.get_account_codes_batch(&[code_hash]).is_err());
        assert!(
            logger
                .get_account_codes_batch_counted(&[code_hash])
                .is_err()
        );

        assert!(
            logger.state_accessed.lock().unwrap().is_empty(),
            "malformed batches must not record state accesses"
        );
        assert!(
            logger.code_accessed.lock().unwrap().is_empty(),
            "malformed batches must not record code accesses"
        );
    }
}
