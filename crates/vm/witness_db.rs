use crate::{EvmError, VmDatabase};
use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountState, AccountUpdate, Block, BlockHeader, ChainConfig, Code, CodeMetadata,
        block_execution_witness::{GuestProgramState, GuestProgramStateError},
    },
};
use ethrex_crypto::Crypto;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

#[derive(Clone)]
pub struct GuestProgramStateWrapper {
    inner: Arc<RwLock<GuestProgramState>>,
    crypto: Arc<dyn Crypto + Send + Sync>,
}

impl GuestProgramStateWrapper {
    pub fn new(db: GuestProgramState, crypto: Arc<dyn Crypto + Send + Sync>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(db)),
            crypto,
        }
    }

    pub fn read_lock(
        &self,
    ) -> Result<RwLockReadGuard<'_, GuestProgramState>, GuestProgramStateError> {
        self.inner
            .read()
            .map_err(|_| GuestProgramStateError::Database("Failed to lock DB".to_string()))
    }

    pub fn write_lock(
        &self,
    ) -> Result<RwLockWriteGuard<'_, GuestProgramState>, GuestProgramStateError> {
        self.inner
            .write()
            .map_err(|_| GuestProgramStateError::Database("Failed to lock DB".to_string()))
    }

    pub fn apply_account_updates(
        &mut self,
        account_updates: &[AccountUpdate],
    ) -> Result<(), GuestProgramStateError> {
        self.write_lock()?
            .apply_account_updates(account_updates, self.crypto.as_ref())
    }

    pub fn state_trie_root(&self) -> Result<H256, GuestProgramStateError> {
        self.read_lock()?.state_trie_root(self.crypto.as_ref())
    }

    pub fn get_first_invalid_block_hash(&self) -> Result<Option<u64>, GuestProgramStateError> {
        self.read_lock()?
            .get_first_invalid_block_hash(self.crypto.as_ref())
    }

    pub fn get_block_parent_header(
        &self,
        block_number: u64,
    ) -> Result<BlockHeader, GuestProgramStateError> {
        self.read_lock()?
            .get_block_parent_header(block_number)
            .cloned()
    }

    pub fn initialize_block_header_hashes(
        &self,
        blocks: &[Block],
    ) -> Result<(), GuestProgramStateError> {
        self.write_lock()?
            .initialize_block_header_hashes(blocks, self.crypto.as_ref())
    }

    /// Strictly read-only account state lookup (never takes a write lock or mutates internal caches).
    pub fn get_account_state_readonly(
        &self,
        address: Address,
    ) -> Result<Option<AccountState>, EvmError> {
        self.read_lock()
            .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
            .get_account_state_readonly(address, self.crypto.as_ref())
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    /// Strictly read-only, cache-neutral storage slot lookup (never takes a write lock, never
    /// inserts into `account_hashes_by_address` or `verified_storage_roots`, and verifies current
    /// account existence before reading any storage trie).
    pub fn get_storage_slot_readonly(
        &self,
        address: Address,
        key: H256,
    ) -> Result<Option<U256>, EvmError> {
        self.read_lock()
            .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
            .get_storage_slot_readonly(address, key, self.crypto.as_ref())
            .map_err(|e| EvmError::DB(e.to_string()))
    }
}

impl VmDatabase for GuestProgramStateWrapper {
    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        self.read_lock()
            .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
            .get_account_code(code_hash)
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        #[cfg(not(target_os = "zkvm"))]
        {
            self.read_lock()
                .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
                .get_account_state_readonly(address, self.crypto.as_ref())
                .map_err(|e| EvmError::DB(e.to_string()))
        }
        #[cfg(target_os = "zkvm")]
        {
            self.write_lock()
                .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
                .get_account_state(address, self.crypto.as_ref())
                .map_err(|e| EvmError::DB(e.to_string()))
        }
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        self.read_lock()
            .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
            .get_block_hash(block_number, self.crypto.as_ref())
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.read_lock()
            .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
            .get_chain_config()
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        // Fast path on multi-threaded native hosts: shared read lock once this account's
        // storage trie root has been verified. On single-threaded zkVM guests, use the
        // mutable cached path directly to avoid redundant address hashing.
        #[cfg(not(target_os = "zkvm"))]
        if let Some(value) = self
            .read_lock()
            .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
            .try_get_storage_slot_readonly(address, key, self.crypto.as_ref())
            .map_err(|e| EvmError::DB(e.to_string()))?
        {
            return Ok(value);
        }
        // Slow path (at most once per account): verify and record storage root under write lock.
        self.write_lock()
            .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
            .get_storage_slot(address, key, self.crypto.as_ref())
            .map_err(|e| EvmError::DB(e.to_string()))
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        self.read_lock()
            .map_err(|_| EvmError::DB("Failed to lock db".to_string()))?
            .get_code_metadata(code_hash)
            .map_err(|e| EvmError::DB(e.to_string()))
    }
}
