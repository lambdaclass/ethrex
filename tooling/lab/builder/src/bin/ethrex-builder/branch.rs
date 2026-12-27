//! Use LEVM's immutable per-account cache for witness-backed branches. Each
//! child gets its own transaction journal, transient state and gas accounting.
use super::Replay;
use alloy_primitives::U256;
use anyhow::Result;
use ethrex_common::{H256, seeded_hash::SeededHashMap, types::Code};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::{
    db::{
        Database,
        gen_db::{CacheDB, GeneralizedDatabase},
    },
    tracing::LevmCallTracer,
    vm::{VM, VMType, VmScratch},
};
use ethrex_vm::Evm;
use std::sync::Arc;

pub struct Prefix {
    store: Arc<dyn Database>,
    accounts: Arc<CacheDB>,
    deployed: SeededHashMap<H256, Code>,
    pub len: usize,
}

impl Prefix {
    pub fn new(r: &Replay, len: usize) -> Result<Self> {
        let mut db = Evm::new_for_l1(r.db.clone(), Arc::new(NativeCrypto)).db;
        execute(r, &mut db, 0..len, true, &mut VmScratch::new())?;
        Self::from_executed(r, len, db)
    }

    pub(super) fn from_executed(r: &Replay, len: usize, db: GeneralizedDatabase) -> Result<Self> {
        // Parent bytecode remains accessible through the witness. Newly
        // created code is needed even when only its account was checkpointed.
        let source = r.db.read_lock()?;
        let mut deployed = db.codes;
        deployed.retain(|hash, _| !source.codes_hashed.contains_key(hash));
        Ok(Self {
            store: db.store,
            accounts: Arc::new(db.current_accounts_state),
            deployed,
            len,
        })
    }

    pub fn suffix(
        &self,
        r: &Replay,
        end: usize,
        check: bool,
        scratch: &mut VmScratch,
    ) -> Result<(u64, U256)> {
        let mut db = self.child();
        execute(r, &mut db, self.len..end, check, scratch)
    }

    // The score-only shared-base constructor disables initial state tracking.
    // To extract a suffix delta, use the normal journal with the same read layer.
    #[cfg(feature = "branches")]
    pub(super) fn tracked_child(&self) -> GeneralizedDatabase {
        let mut db = GeneralizedDatabase::new(self.store.clone());
        db.shared_base = Some(self.accounts.clone());
        db.codes.clone_from(&self.deployed);
        db
    }

    fn child(&self) -> GeneralizedDatabase {
        let mut db =
            GeneralizedDatabase::new_with_shared_base(self.store.clone(), self.accounts.clone());
        db.codes.clone_from(&self.deployed);
        db
    }
}

pub(super) fn execute(
    r: &Replay,
    db: &mut GeneralizedDatabase,
    indices: impl IntoIterator<Item = usize>,
    check: bool,
    scratch: &mut VmScratch,
) -> Result<(u64, U256)> {
    let mut gas = 0;
    for i in indices {
        let mut vm = VM::new_with_scratch(
            r.environments[i].clone(),
            db,
            &r.block.body.transactions[i],
            LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
            scratch,
        )?;
        let result = vm.execute();
        vm.reclaim_into_scratch(scratch);
        let report = result?;
        gas += report.gas_spent;
        if check {
            r.check(i, report.gas_spent, report.is_success(), &report.logs)?;
        }
    }
    let balance = db.get_account(r.block.header.coinbase)?.info.balance;
    Ok((gas, U256::from_be_bytes(balance.to_big_endian())))
}
