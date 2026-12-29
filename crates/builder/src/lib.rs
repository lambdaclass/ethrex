//! Offline, transaction-boundary checkpoints for synthetic Shanghai blocks.
#![forbid(unsafe_code)]

use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountState, AccountUpdate, ChainConfig, Code, CodeMetadata, Fork, Genesis,
        GenesisAccount, Transaction,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    EVMConfig, Environment,
    db::{Database, gen_db::GeneralizedDatabase},
    errors::{DatabaseError, ExecutionReport, VMError},
    tracing::LevmCallTracer,
    vm::{VM, VMType},
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

pub mod workload;

const MAX_DEPTH: u8 = 8;

/// All branches inherit the same environment. Block zero is the fixture parent.
#[derive(Clone, Copy)]
pub struct Block {
    pub beneficiary: Address,
    pub gas_limit: u64,
    pub base_fee: u64,
    pub timestamp: u64,
    pub prev_randao: H256,
    pub chain_id: u64,
    pub parent_hash: H256,
}

/// Synthetic inputs carry a trusted sender. No signature verification or network ingress.
pub struct Order {
    pub sender: Address,
    pub tx: Transaction,
    pub allow_revert: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("only Shanghai EIP-1559 transactions on the configured chain are supported")]
    Unsupported,
    #[error("transaction exceeds remaining block gas")]
    GasLimit,
    #[error("invalid fee caps")]
    Fees,
    #[error("disallowed revert")]
    Reverted,
    #[error("checkpoint depth limit reached")]
    Depth,
    #[error("LEVM execution failed: {0}")]
    Execution(#[from] VMError),
}

// A layer holds only accounts touched by the checkpoint. A tombstone terminates
// lookup even when an earlier ancestor still has the account.
struct Layer {
    parent: Option<Arc<Layer>>,
    accounts: HashMap<Address, Option<(AccountState, GenesisAccount)>>,
    codes: HashMap<H256, Code>,
    reports: Vec<ExecutionReport>,
    block: Block,
    gas_used: u64,
    depth: u8,
}

fn empty_account() -> GenesisAccount {
    GenesisAccount {
        balance: U256::zero(),
        nonce: 0,
        storage: BTreeMap::new(),
        code: Default::default(),
    }
}

impl Layer {
    fn insert(&mut self, address: Address, account: GenesisAccount) {
        let state = AccountState::from(&account);
        self.codes
            .entry(state.code_hash)
            .or_insert_with(|| Code::from_bytecode(account.code.clone(), &NativeCrypto));
        self.accounts.insert(address, Some((state, account)));
    }

    fn layers(&self) -> impl Iterator<Item = &Self> {
        std::iter::successors(Some(self), |layer| layer.parent.as_deref())
    }

    fn account(&self, address: Address) -> Option<&(AccountState, GenesisAccount)> {
        self.layers()
            .find_map(|l| l.accounts.get(&address))?
            .as_ref()
    }

    // Freeze once per prefix, never per fork. For this in-memory adapter a
    // modified account's complete storage is materialized to get its exact root.
    fn apply(&mut self, update: AccountUpdate) {
        if update.removed {
            self.accounts.insert(update.address, None);
            return;
        }
        let mut account = self
            .account(update.address)
            .map(|(_, a)| a.clone())
            .unwrap_or_else(empty_account);
        if update.removed_storage {
            account.storage.clear();
        }
        if let Some(info) = update.info {
            account.balance = info.balance;
            account.nonce = info.nonce;
        }
        if let Some(code) = update.code {
            account.code = code.code_bytes();
        }
        for (key, value) in update.added_storage {
            let key = U256::from_big_endian(key.as_bytes());
            if value.is_zero() {
                account.storage.remove(&key);
            } else {
                account.storage.insert(key, value);
            }
        }
        self.insert(update.address, account);
    }
}

impl Database for Layer {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        Ok(self.account(address).map(|(s, _)| *s).unwrap_or_default())
    }
    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        Ok(self
            .account(address)
            .and_then(|(_, a)| a.storage.get(&U256::from_big_endian(key.as_bytes())))
            .copied()
            .unwrap_or_default())
    }
    fn get_account_code(&self, hash: H256) -> Result<Code, DatabaseError> {
        if hash == *ethrex_common::constants::EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        self.layers()
            .find_map(|l| l.codes.get(&hash))
            .cloned()
            .ok_or_else(|| DatabaseError::Custom(format!("missing code {hash:?}")))
    }
    fn get_code_metadata(&self, hash: H256) -> Result<CodeMetadata, DatabaseError> {
        Ok(CodeMetadata {
            length: self.get_account_code(hash)?.len() as u64,
        })
    }
    fn get_block_hash(&self, number: u64) -> Result<H256, DatabaseError> {
        if number == 0 {
            Ok(self.block.parent_hash)
        } else {
            Err(DatabaseError::Custom("missing historical block".into()))
        }
    }
    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(ChainConfig {
            chain_id: self.block.chain_id,
            shanghai_time: Some(0),
            ..Default::default()
        })
    }
}

/// Cloning a checkpoint or starting a branch shares immutable prefix state.
#[derive(Clone)]
pub struct Checkpoint(Arc<Layer>);

impl Checkpoint {
    pub fn new(block: Block, alloc: BTreeMap<Address, GenesisAccount>) -> Self {
        let mut layer = Layer {
            parent: None,
            accounts: HashMap::new(),
            codes: HashMap::new(),
            reports: vec![],
            gas_used: 0,
            depth: 0,
            block,
        };
        for (address, account) in alloc {
            layer.insert(address, account);
        }
        Self(Arc::new(layer))
    }

    pub fn fork(&self) -> Branch {
        Branch {
            base: self.clone(),
            db: GeneralizedDatabase::new(self.0.clone()),
            reports: Vec::new(),
            gas_used: self.0.gas_used,
        }
    }

    pub fn gas_used(&self) -> u64 {
        self.0.gas_used
    }

    pub fn balance(&self, address: Address) -> U256 {
        self.0
            .account(address)
            .map(|(s, _)| s.balance)
            .unwrap_or_default()
    }

    pub fn slot(&self, address: Address, key: U256) -> U256 {
        self.0
            .account(address)
            .and_then(|(_, a)| a.storage.get(&key))
            .copied()
            .unwrap_or_default()
    }

    pub fn reports(&self) -> Vec<&ExecutionReport> {
        self.0
            .layers()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .flat_map(|layer| &layer.reports)
            .collect()
    }

    /// Full rebuild for differential checks, deliberately outside the search loop.
    pub fn state_root(&self) -> H256 {
        let mut world = Genesis::default();
        for layer in self.0.layers().collect::<Vec<_>>().into_iter().rev() {
            for (address, entry) in &layer.accounts {
                if let Some((_, account)) = entry {
                    world.alloc.insert(*address, account.clone());
                } else {
                    world.alloc.remove(address);
                }
            }
        }
        world.compute_state_root()
    }
}

/// A failed run consumes the branch so no partial bundle can become a checkpoint.
pub struct Branch {
    base: Checkpoint,
    db: GeneralizedDatabase,
    reports: Vec<ExecutionReport>,
    gas_used: u64,
}

impl Branch {
    pub fn run<'a>(mut self, orders: impl IntoIterator<Item = &'a Order>) -> Result<Self, Error> {
        let b = self.base.0.block;
        for order in orders {
            let Transaction::EIP1559Transaction(tx) = &order.tx else {
                return Err(Error::Unsupported);
            };
            if tx.chain_id != b.chain_id {
                return Err(Error::Unsupported);
            }
            if tx.gas_limit > b.gas_limit - self.gas_used {
                return Err(Error::GasLimit);
            }
            if tx.max_priority_fee_per_gas > tx.max_fee_per_gas
                || tx.max_fee_per_gas < b.base_fee.into()
            {
                return Err(Error::Fees);
            }
            let env = Environment {
                origin: order.sender,
                gas_limit: tx.gas_limit,
                tx_nonce: tx.nonce,
                config: EVMConfig::new(Fork::Shanghai, EVMConfig::canonical_values(Fork::Shanghai)),
                block_number: 1,
                coinbase: b.beneficiary,
                timestamp: b.timestamp,
                prev_randao: Some(b.prev_randao),
                chain_id: b.chain_id.into(),
                base_fee_per_gas: b.base_fee.into(),
                block_gas_limit: b.gas_limit,
                gas_price: order
                    .tx
                    .effective_gas_price(Some(b.base_fee))
                    .ok_or(Error::Fees)?,
                tx_max_priority_fee_per_gas: Some(tx.max_priority_fee_per_gas),
                tx_max_fee_per_gas: Some(tx.max_fee_per_gas),
                ..Default::default()
            };
            let report = VM::new(
                env,
                &mut self.db,
                &order.tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )?
            .execute()?;
            if !order.allow_revert && !report.is_success() {
                return Err(Error::Reverted);
            }
            self.gas_used = self
                .gas_used
                .checked_add(report.gas_used)
                .filter(|g| *g <= b.gas_limit)
                .ok_or(Error::GasLimit)?;
            self.reports.push(report);
        }
        Ok(self)
    }

    pub fn gas_used(&self) -> u64 {
        self.gas_used
    }

    /// Gross balance of the fixture's beneficiary, not a deliverable bid.
    pub fn beneficiary_balance(&mut self) -> Result<U256, Error> {
        Ok(self
            .db
            .get_account(self.base.0.block.beneficiary)
            .map_err(VMError::from)?
            .info
            .balance)
    }

    pub fn freeze(mut self) -> Result<Checkpoint, Error> {
        if self.reports.is_empty() {
            return Ok(self.base);
        }
        if self.base.0.depth >= MAX_DEPTH {
            return Err(Error::Depth);
        }
        let updates = self.db.get_state_transitions()?;
        let mut layer = Layer {
            depth: self.base.0.depth + 1,
            block: self.base.0.block,
            parent: Some(self.base.0),
            gas_used: self.gas_used,
            reports: self.reports,
            accounts: HashMap::with_capacity(updates.len()),
            codes: HashMap::new(),
        };
        for update in updates {
            layer.apply(update);
        }
        Ok(Checkpoint(Arc::new(layer)))
    }
}
