//! Read-through cache for the immutable post-system-call witness. Cache lifetime
//! is one replay. Account and storage deltas always live in the child VM.
use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountState, ChainConfig, Code, CodeMetadata,
        block_execution_witness::{GuestProgramState, GuestProgramStateError},
    },
};
use ethrex_vm::{EvmError, GuestProgramStateWrapper, VmDatabase};
use parking_lot::RwLock;
use std::{collections::HashMap, hash::Hash, sync::Arc};

const ACCOUNT_LIMIT: usize = 16_384;
const SLOT_LIMIT: usize = 65_536;

#[derive(Default)]
struct Reads {
    accounts: RwLock<HashMap<Address, Option<AccountState>>>,
    slots: RwLock<HashMap<(Address, H256), Option<U256>>>,
}

fn read<K: Eq + Hash, V: Copy>(
    cache: &RwLock<HashMap<K, V>>,
    key: K,
    limit: usize,
    fetch: impl FnOnce() -> Result<V, EvmError>,
) -> Result<V, EvmError> {
    if let Some(&value) = cache.read().get(&key) {
        return Ok(value);
    }
    // Don't hold the lock through a witness read. A race can duplicate a read,
    // but the witness is fixed and only successful answers are admitted.
    let value = fetch()?;
    let mut cache = cache.write();
    if cache.len() < limit {
        cache.insert(key, value);
    }
    Ok(value)
}

#[derive(Clone)]
pub struct Parent {
    source: GuestProgramStateWrapper,
    reads: Option<Arc<Reads>>,
}

impl Parent {
    pub fn new(source: GuestProgramStateWrapper, enabled: bool) -> Self {
        Self {
            source,
            reads: enabled.then(Arc::default),
        }
    }

    #[cfg(feature = "branches")]
    pub(super) fn captured_reads(&self) -> anyhow::Result<super::candidates::Projection> {
        let reads = self
            .reads
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("expected a cached witness"))?;
        let accounts = reads.accounts.read();
        let slots = reads.slots.read();
        anyhow::ensure!(
            accounts.len() < ACCOUNT_LIMIT && slots.len() < SLOT_LIMIT,
            "read cache may have saturated, cannot project the witness"
        );
        Ok(super::candidates::Projection {
            accounts: accounts.clone(),
            slots: slots.clone(),
        })
    }

    pub fn read_lock(
        &self,
    ) -> Result<std::sync::RwLockReadGuard<'_, GuestProgramState>, GuestProgramStateError> {
        self.source.read_lock()
    }
}

impl VmDatabase for Parent {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        let fetch = || self.source.get_account_state(address);
        match &self.reads {
            Some(c) => read(&c.accounts, address, ACCOUNT_LIMIT, fetch),
            None => fetch(),
        }
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        let fetch = || self.source.get_storage_slot(address, key);
        match &self.reads {
            Some(c) => read(&c.slots, (address, key), SLOT_LIMIT, fetch),
            None => fetch(),
        }
    }

    fn get_account_code(&self, hash: H256) -> Result<Code, EvmError> {
        self.source.get_account_code(hash)
    }
    fn get_code_metadata(&self, hash: H256) -> Result<CodeMetadata, EvmError> {
        self.source.get_code_metadata(hash)
    }
    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.source.get_chain_config()
    }
    fn get_block_hash(&self, n: u64) -> Result<H256, EvmError> {
        self.source.get_block_hash(n)
    }
}

// A wrapper clone aliases the same mutable database. Keep the authenticated
// pre-system-call parent private. Only embedded trie nodes (Arc<Node>) and
// immutable bytecode are shared. Each child gets its own roots, dirty paths,
// verification flags and write lock. No child can publish back to this parent.
pub(super) struct Authenticated(GuestProgramStateWrapper);

impl Authenticated {
    pub fn new(
        witness: ethrex_common::types::block_execution_witness::ExecutionWitness,
        block: &ethrex_common::types::Block,
    ) -> anyhow::Result<Self> {
        Ok(Self(super::witness_db(witness, block)?))
    }

    pub fn fork(
        &self,
        block: &ethrex_common::types::Block,
    ) -> anyhow::Result<GuestProgramStateWrapper> {
        use ethrex_trie::Trie;
        let base = self.0.read_lock()?;
        anyhow::ensure!(
            base.first_block_number == block.header.number
                && base.parent_block_header.hash() == block.header.parent_hash,
            "wrong witness parent"
        );
        let child = GuestProgramState {
            state_trie: Trie::new_temp_with_root(base.state_trie.root.clone()),
            storage_tries: base
                .storage_tries
                .iter()
                .map(|(k, trie)| (*k, Trie::new_temp_with_root(trie.root.clone())))
                .collect(),
            codes_hashed: base.codes_hashed.clone(),
            block_headers: base.block_headers.clone(),
            parent_block_header: base.parent_block_header.clone(),
            first_block_number: base.first_block_number,
            chain_config: base.chain_config,
            verified_storage_roots: Default::default(),
            account_hashes_by_address: Default::default(),
        };
        let state = GuestProgramStateWrapper::new(child, Arc::new(ethrex_crypto::NativeCrypto));
        // Retain the header consistency checks on each distinct candidate.
        state.initialize_block_header_hashes(std::slice::from_ref(block))?;
        anyhow::ensure!(
            state.state_trie_root()? == base.parent_block_header.state_root,
            "parent root mismatch"
        );
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absence_is_cached_but_errors_and_overflow_are_not() {
        let cache = RwLock::new(HashMap::new());
        assert!(read(&cache, 1, 1, || Err(EvmError::DB("unavailable".into()))).is_err());
        assert_eq!(read(&cache, 1, 1, || Ok(None)).unwrap(), None);
        assert_eq!(
            read(&cache, 1, 1, || panic!("unexpected fetch")).unwrap(),
            None
        );
        for n in 1..=2 {
            assert_eq!(read(&cache, 2, 1, || Ok(Some(n))).unwrap(), Some(n));
        }
        assert_eq!(cache.read().len(), 1);
    }
}
