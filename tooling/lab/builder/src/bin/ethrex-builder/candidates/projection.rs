//! A block witness is sparse. Build a *separate* trie of the recorded working
//! set and reject unknown reads. Its root must never be put in a block header.
use super::super::parent::Parent;
use anyhow::{Result, ensure};
use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, AccountUpdate, ChainConfig, Code, CodeMetadata},
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::encode::RLPEncode;
use ethrex_trie::Trie;
use ethrex_vm::{EvmError, VmDatabase};
use ethrexdb::{self as db, StateBranch};
use std::{collections::HashMap, sync::Arc};

#[derive(Clone, Default)]
pub(crate) struct Projection {
    pub accounts: HashMap<Address, Option<AccountState>>,
    pub slots: HashMap<(Address, H256), Option<U256>>,
}

fn flat(a: AccountState) -> db::AccountState {
    db::AccountState {
        nonce: a.nonce,
        balance: db::U256(a.balance.to_big_endian()),
        code_hash: db::H256(a.code_hash.0),
        ..Default::default()
    }
}

pub(crate) fn convert(updates: &[AccountUpdate]) -> Vec<db::EthrexAccountUpdate> {
    updates
        .iter()
        .map(|u| db::EthrexAccountUpdate {
            address: u.address.0,
            removed: u.removed,
            removed_storage: u.removed_storage,
            info: u.info.as_ref().map(|a| db::AccountState {
                nonce: a.nonce,
                balance: db::U256(a.balance.to_big_endian()),
                code_hash: db::H256(a.code_hash.0),
                ..Default::default()
            }),
            added_storage: u
                .added_storage
                .iter()
                .map(|(k, v)| (db::H256(k.0), db::U256(v.to_big_endian())))
                .collect(),
        })
        .collect()
}

impl Projection {
    /// An independent full trie rebuild with Ethrex, using the uninterrupted
    /// execution delta. No ethrexdb key conversion or Merkle code is shared.
    pub(crate) fn root(&self, updates: &[AccountUpdate]) -> H256 {
        let mut state = self.clone();
        for u in updates {
            if u.removed || u.removed_storage {
                state.slots.retain(|(a, _), _| *a != u.address);
            }
            if u.removed {
                state.accounts.insert(u.address, None);
                continue;
            }
            if let Some(a) = &u.info {
                state.accounts.insert(
                    u.address,
                    Some(AccountState {
                        nonce: a.nonce,
                        balance: a.balance,
                        code_hash: a.code_hash,
                        ..Default::default()
                    }),
                );
            }
            for (&key, &value) in &u.added_storage {
                state.slots.insert((u.address, key), Some(value));
            }
        }
        let mut slots = HashMap::<Address, Vec<_>>::new();
        for ((a, k), value) in state.slots {
            if let Some(v) = value.filter(|v| !v.is_zero()) {
                slots
                    .entry(a)
                    .or_default()
                    .push((keccak_hash(k).to_vec(), v.encode_to_vec()));
            }
        }
        Trie::compute_hash_from_unsorted_iter(
            state.accounts.into_iter().filter_map(|(address, account)| {
                let mut account = account?;
                account.storage_root = Trie::compute_hash_from_unsorted_iter(
                    slots.remove(&address).unwrap_or_default().into_iter(),
                    &NativeCrypto,
                );
                Some((keccak_hash(address).to_vec(), account.encode_to_vec()))
            }),
            &NativeCrypto,
        )
    }

    pub(crate) fn open(&self, number: u64, parent: H256) -> Result<db::Database> {
        self.load_into(
            number,
            parent,
            Arc::new(db::FaultInjectingMemoryStore::new()),
        )
    }

    pub(crate) fn load_into(
        &self,
        number: u64,
        parent: H256,
        store: Arc<dyn db::PageStore>,
    ) -> Result<db::Database> {
        let mut slots = HashMap::<Address, Vec<_>>::new();
        for (&(a, k), v) in &self.slots {
            if let Some(v) = v.filter(|v| !v.is_zero()) {
                slots
                    .entry(a)
                    .or_default()
                    .push((db::hash_slot(&k.0), db::U256(v.to_big_endian())));
            }
        }
        let alloc = self
            .accounts
            .iter()
            .filter_map(|(addr, state)| {
                Some((
                    db::hash_address(&addr.0),
                    flat((*state)?),
                    slots.remove(addr).unwrap_or_default(),
                ))
            })
            .collect();
        ensure!(slots.is_empty(), "slot without parent account");
        let (db, _, root) = db::Database::bulk_load_v6(
            store,
            db::Config::default()
                .cache_bytes(16 << 20)
                .row_cache_bytes(2 << 20)
                .auto_checkpoint(false)
                .async_checkpoint(false),
            number
                .checked_sub(1)
                .ok_or_else(|| anyhow::anyhow!("genesis has no parent"))?,
            db::H256(parent.0),
            db::BulkConfig::default(),
            alloc,
        )?;
        ensure!(root.0 == self.root(&[]).0, "projected parent root mismatch");
        Ok(db)
    }
}

#[derive(Clone)]
pub(super) struct Reader {
    pub base: Parent,
    pub known: Arc<Projection>,
    pub branch: StateBranch,
    pub new_codes: HashMap<H256, Code>,
}

fn read_error(e: db::DbError) -> EvmError {
    EvmError::DB(e.to_string())
}

impl VmDatabase for Reader {
    fn get_account_state(&self, a: Address) -> Result<Option<AccountState>, EvmError> {
        if !self.known.accounts.contains_key(&a) {
            return Err(EvmError::DB(format!("account outside projection {a:?}")));
        }
        Ok(self
            .branch
            .snapshot()
            .account(db::hash_address(&a.0))
            .map_err(read_error)?
            .map(|row| AccountState {
                nonce: row.nonce,
                balance: U256::from_big_endian(&row.balance.0),
                storage_root: H256(row.storage_root.0),
                code_hash: H256(row.code_hash.0),
            }))
    }
    fn get_storage_slot(&self, a: Address, k: H256) -> Result<Option<U256>, EvmError> {
        if !self.known.slots.contains_key(&(a, k)) {
            return Err(EvmError::DB(format!("slot outside projection {a:?} {k:?}")));
        }
        Ok(self
            .branch
            .snapshot()
            .storage(db::hash_address(&a.0), db::hash_slot(&k.0))
            .map_err(read_error)?
            .map(|v| U256::from_big_endian(&v.0)))
    }
    fn get_account_code(&self, k: H256) -> Result<Code, EvmError> {
        if let Some(c) = self.new_codes.get(&k) {
            return Ok(c.clone());
        }
        self.base.get_account_code(k)
    }
    fn get_code_metadata(&self, k: H256) -> Result<CodeMetadata, EvmError> {
        if let Some(c) = self.new_codes.get(&k) {
            return Ok(CodeMetadata {
                length: c.len() as u64,
            });
        }
        self.base.get_code_metadata(k)
    }
    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        self.base.get_chain_config()
    }
    fn get_block_hash(&self, n: u64) -> Result<H256, EvmError> {
        self.base.get_block_hash(n)
    }
}
