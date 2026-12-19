use crate::EvmError;
use dyn_clone::DynClone;
use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, ChainConfig, Code, CodeMetadata},
};
pub use ethrex_levm::db::StateRootProvenance;

/// Backing-state `(storage_root, optional keccak(address))` hint certified by a [`VmDatabase`]
/// for [`VmDatabase::get_storage_slot_with_root`].
pub type VmStorageRootHint = (H256, Option<H256>);

/// An optional [`AccountState`] paired with its optional certified [`VmStorageRootHint`].
pub type VmAccountStateWithRootHint = (Option<AccountState>, Option<VmStorageRootHint>);

pub trait VmDatabase: Send + Sync + DynClone {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError>;
    /// Whether the account is in this database's state at all, empty accounts included.
    /// Default: reads the account, so a wrapper that logs or overlays its reads keeps doing
    /// so; a backend that caches accounts can answer from its cache.
    fn account_exists(&self, address: Address) -> Result<bool, EvmError> {
        Ok(self.get_account_state(address)?.is_some())
    }
    /// Like [`Self::get_account_state`], also returning an optional [`VmStorageRootHint`]
    /// certified valid for [`Self::get_storage_slot_with_root`] at this database's state.
    ///
    /// Default returns `None` for the hint so overlay/override wrappers that synthesize
    /// `AccountState` values (e.g. `OverlaidVmDatabase`, `ReplayedVmDatabase`,
    /// `SimulationVmDatabase`) never pass synthetic storage roots into rooted storage lookups.
    fn get_account_state_with_root_hint(
        &self,
        address: Address,
    ) -> Result<VmAccountStateWithRootHint, EvmError> {
        Ok((self.get_account_state(address)?, None))
    }
    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError>;
    /// Reads a slot of an account whose storage root at this database's state the caller
    /// already knows, with the account's hashed address when the caller has it, so a backend
    /// can skip looking the account up again. Default: a plain [`Self::get_storage_slot`],
    /// which ignores both; a wrapper that answers some reads itself, or records them, keeps
    /// the default so those answers and records still apply.
    fn get_storage_slot_with_root(
        &self,
        address: Address,
        key: H256,
        _storage_root: H256,
        _hashed_address: Option<H256>,
    ) -> Result<Option<U256>, EvmError> {
        self.get_storage_slot(address, key)
    }
    /// The bytecode this database keeps in memory for `code_hash`, without a disk read.
    /// Default: `None`; a wrapper that answers some reads itself, or records them, keeps it.
    fn peek_account_code(&self, _code_hash: H256) -> Option<Code> {
        None
    }
    /// Provenance of parent-block state reads served by this database.
    ///
    /// Default returns [`StateRootProvenance::Unverified`] so unknown, synthetic, and
    /// state-mutating wrappers (e.g. overlays/overrides) are never trusted as canonical
    /// parent-state hints for merkleization.
    fn state_root_provenance(&self) -> StateRootProvenance {
        StateRootProvenance::Unverified
    }
    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError>;
    fn get_chain_config(&self) -> Result<ChainConfig, EvmError>;
    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError>;
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError>;

    /// Capacity of this backend's bytecode cache, in [`Code::size`] bytes, which bounds
    /// how much bytecode a block warm reads speculatively. Default is the floor for a
    /// backend holding no such cache.
    fn code_cache_budget_bytes(&self) -> u64 {
        64 * 1024 * 1024
    }

    /// Batch account-state lookup. Default impl loops `get_account_state`.
    /// Backends that can amortize per-key cost (e.g. rocksdb `multi_get_cf` on
    /// the flat key-value table) should override this.
    fn get_account_states_batch(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<Option<AccountState>>, EvmError> {
        addresses
            .iter()
            .map(|a| self.get_account_state(*a))
            .collect()
    }

    /// Like [`Self::get_account_states_batch`], also returning classified backing-store read
    /// counts (excluding per-DB and trie-cache hits).
    fn get_account_states_batch_counted(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<Option<AccountState>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        let start = std::time::Instant::now();
        let states = self.get_account_states_batch(addresses)?;
        Ok((
            states,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_batch(
                start.elapsed(),
                addresses.len(),
            ),
        ))
    }

    /// Like [`Self::get_account_states_batch`], also returning each account's optional certified
    /// [`VmStorageRootHint`]. Default delegates to [`Self::get_account_states_batch`] with `None`
    /// hints so backends overriding only the plain batch method keep batch I/O and never certify
    /// synthetic storage roots.
    fn get_account_states_batch_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<Vec<VmAccountStateWithRootHint>, EvmError> {
        Ok(self
            .get_account_states_batch(addresses)?
            .into_iter()
            .map(|opt| (opt, None))
            .collect())
    }

    /// Like [`Self::get_account_states_batch_counted`], also returning each account's optional
    /// certified [`VmStorageRootHint`].
    fn get_account_states_batch_counted_with_root_hints(
        &self,
        addresses: &[Address],
    ) -> Result<
        (
            Vec<VmAccountStateWithRootHint>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        let (states, counts) = self.get_account_states_batch_counted(addresses)?;
        Ok((states.into_iter().map(|opt| (opt, None)).collect(), counts))
    }

    /// Batch bytecode lookup, aligned to `code_hashes`. `None` means the hash is absent
    /// from the database, which callers warming a cache treat as nothing to warm rather
    /// than as failure. Default impl loops `get_account_code`; backends that can amortize
    /// per-key cost (e.g. rocksdb `multi_get_cf` on the account-codes table) override it.
    fn get_account_codes_batch(&self, code_hashes: &[H256]) -> Result<Vec<Option<Code>>, EvmError> {
        code_hashes
            .iter()
            .map(|h| self.get_account_code(*h).map(Some))
            .collect()
    }

    /// Like [`Self::get_account_codes_batch`], also returning classified backing-store read
    /// counts timed before bytecode/jumpdest decoding (excluding in-memory cache hits).
    fn get_account_codes_batch_counted(
        &self,
        code_hashes: &[H256],
    ) -> Result<
        (
            Vec<Option<Code>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        let scope = ethrex_common::utils::backend_read_metrics::Scope::enter();
        let codes = self.get_account_codes_batch(code_hashes)?;
        let (disk, total) = scope.take();
        Ok((
            codes,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_point_reads(
                disk, total,
            ),
        ))
    }

    /// Batch storage-slot lookup. Default impl loops `get_storage_slot`.
    /// Backends that can amortize per-key cost (e.g. rocksdb `multi_get_cf` on
    /// the flat key-value table) should override this.
    fn get_storage_slots_batch(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<Vec<Option<U256>>, EvmError> {
        keys.iter()
            .map(|&(addr, key)| self.get_storage_slot(addr, key))
            .collect()
    }

    /// Like [`Self::get_storage_slots_batch`], also returning classified backing-store read
    /// counts (excluding skipped non-existent accounts, per-DB cache hits, and trie-cache hits).
    fn get_storage_slots_batch_counted(
        &self,
        keys: &[(Address, H256)],
    ) -> Result<
        (
            Vec<Option<U256>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        ),
        EvmError,
    > {
        let start = std::time::Instant::now();
        let values = self.get_storage_slots_batch(keys)?;
        Ok((
            values,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts::from_batch(
                start.elapsed(),
                keys.len(),
            ),
        ))
    }

    fn supports_ira_read_arena(&self) -> bool {
        false
    }

    fn ira_arena_recommended(&self) -> bool {
        false
    }

    fn prepare_ira_primary(
        &self,
        _accounts: &[Address],
        _slots: &[(Address, H256)],
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<ethrex_common::utils::backend_read_metrics::BatchReadCounts, EvmError> {
        Ok(ethrex_common::utils::backend_read_metrics::BatchReadCounts::ZERO)
    }

    fn prepare_ira_from_bal(
        &self,
        _bal: &ethrex_common::types::block_access_list::BlockAccessList,
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, EvmError> {
        Ok(false)
    }

    #[allow(clippy::type_complexity)]
    fn get_mixed_state_batch_counted_with_root_hints(
        &self,
        _accounts: &[Address],
        _slots: &[(Address, H256)],
        _measure_io: bool,
        _cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<
        Option<(
            Vec<VmAccountStateWithRootHint>,
            Vec<Option<U256>>,
            ethrex_common::utils::backend_read_metrics::BatchReadCounts,
        )>,
        EvmError,
    > {
        Ok(None)
    }

    fn cancel_ira_arena(&self) {}

    fn is_ira_arena_cancelled(&self) -> bool {
        false
    }
}

dyn_clone::clone_trait_object!(VmDatabase);

pub type DynVmDatabase = Box<dyn VmDatabase + Send + Sync + 'static>;
