use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::seeded_hash::SeededHashSet;
use ethrex_common::types::Code;
use ethrex_common::{Address, H256, U256};
use ethrex_levm::db::Database;
use std::sync::Arc;

/// Keys a discovery pass asked for that the warming cache did not hold yet.
#[cfg(feature = "rayon")]
#[derive(Default)]
pub(super) struct WarmMisses {
    pub(super) accounts: SeededHashSet<Address>,
    pub(super) slots: SeededHashSet<(Address, H256)>,
    pub(super) codes: SeededHashSet<H256>,
    pub(super) code_lengths: SeededHashSet<H256>,
}

#[cfg(feature = "rayon")]
impl WarmMisses {
    pub(super) fn is_empty(&self) -> bool {
        self.accounts.is_empty()
            && self.slots.is_empty()
            && self.codes.is_empty()
            && self.code_lengths.is_empty()
    }
}

/// A view of the warming cache that never waits on the store. Keys the cache holds are
/// answered from it; any other key is recorded and answered as absent (an empty account, a
/// zero slot, empty code), so the transaction keeps running and asks for the keys it reads
/// next instead of stopping for each one. A transaction makes most of its reads one after
/// another, each waiting on the disk; a pass over this view finds them a few at a time per
/// dependency step, and the found keys are then fetched together.
#[cfg(feature = "rayon")]
pub(super) struct DiscoveryDb {
    cache: Arc<dyn Database>,
    misses: std::sync::Mutex<WarmMisses>,
}

#[cfg(feature = "rayon")]
impl DiscoveryDb {
    pub(super) fn new(cache: Arc<dyn Database>) -> Self {
        Self {
            cache,
            misses: std::sync::Mutex::new(WarmMisses::default()),
        }
    }

    fn record(&self, add: impl FnOnce(&mut WarmMisses)) {
        if let Ok(mut misses) = self.misses.lock() {
            add(&mut misses);
        }
    }

    pub(super) fn take_misses(&self) -> WarmMisses {
        self.misses
            .lock()
            .map(|mut misses| std::mem::take(&mut *misses))
            .unwrap_or_default()
    }
}

#[cfg(feature = "rayon")]
impl Database for DiscoveryDb {
    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError> {
        if let Some(state) = self.cache.cached_account_state(address) {
            return Ok(state);
        }
        self.record(|misses| {
            misses.accounts.insert(address);
        });
        Ok(ethrex_common::types::AccountState::default())
    }

    fn get_storage_value(
        &self,
        address: Address,
        key: H256,
    ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
        if let Some(value) = self.cache.cached_storage_value(address, key) {
            return Ok(value);
        }
        self.record(|misses| {
            misses.slots.insert((address, key));
        });
        Ok(U256::zero())
    }

    fn get_block_hash(
        &self,
        block_number: u64,
    ) -> Result<H256, ethrex_levm::errors::DatabaseError> {
        self.cache.get_block_hash(block_number)
    }

    fn get_chain_config(
        &self,
    ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError> {
        self.cache.get_chain_config()
    }

    fn get_account_code(
        &self,
        code_hash: H256,
    ) -> Result<Code, ethrex_levm::errors::DatabaseError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        if let Some(code) = self.cache.cached_account_code(code_hash) {
            return Ok(code);
        }
        self.record(|misses| {
            misses.codes.insert(code_hash);
        });
        Ok(Code::default())
    }

    fn get_code_metadata(
        &self,
        code_hash: H256,
    ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError> {
        if code_hash != *EMPTY_KECCAK_HASH {
            if let Some(code) = self.cache.cached_account_code(code_hash) {
                return Ok(ethrex_common::types::CodeMetadata {
                    length: u64::try_from(code.len()).unwrap_or(u64::MAX),
                });
            }
            self.record(|misses| {
                misses.code_lengths.insert(code_hash);
            });
        }
        Ok(ethrex_common::types::CodeMetadata { length: 0 })
    }

    fn precompile_cache(&self) -> Option<&ethrex_levm::precompiles::PrecompileCache> {
        self.cache.precompile_cache()
    }
}

/// While warming reads come from memory, one unit in this many still runs discovery passes.
#[cfg(feature = "rayon")]
pub(super) const DISCOVERY_PROBE_EVERY: usize = 16;

/// Gas limit from which a warming unit counts as heavy and may start ahead of block order.
#[cfg(feature = "rayon")]
pub(super) const HEAVY_UNIT_GAS: u64 = 1_000_000;

/// Warmers that start on the heaviest units before joining block order.
#[cfg(feature = "rayon")]
pub(super) const HEAVY_LANE_WORKERS: usize = 3;

/// Most discovery passes a warming unit makes before it runs against the store as before.
#[cfg(feature = "rayon")]
pub(super) const DISCOVERY_PASSES: usize = 16;
