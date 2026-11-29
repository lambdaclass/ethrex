#[cfg(feature = "rayon")]
use super::discovery::{DiscoveryBudget, READ_AHEAD_MISSES};
use super::stats::WarmerStats;
#[cfg(feature = "rayon")]
use super::units::WarmUnit;
use crate::EvmError;
use ethrex_common::types::{Code, Transaction};
use ethrex_common::{Address, H256, U256};
use ethrex_levm::account::AccountStatus;
use ethrex_levm::db::gen_db::{AccountSnapshot, GeneralizedDatabase, TxReads};
use ethrex_levm::errors::ExecutionReport;
#[cfg(feature = "rayon")]
use ethrex_levm::errors::InternalError;
use std::sync::Arc;
#[cfg(feature = "rayon")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
#[cfg(feature = "rayon")]
use std::sync::atomic::Ordering;

/// A transaction the block warmer ran after its sender's earlier transactions of the block,
/// kept so execution can take its result instead of running it again: what it read, what it
/// changed, and its outcome.
pub struct WarmedTx {
    reads: TxReads,
    /// Accounts the transaction changed, as it left them.
    accounts: Vec<(Address, AccountSnapshot)>,
    /// Slots the transaction changed, with their new values.
    slots: Vec<((Address, H256), U256)>,
    /// Code the transaction deployed.
    codes: Vec<Code>,
    /// What the transaction added to the coinbase's balance (its fee and any transfer).
    coinbase_credit: U256,
    report: ExecutionReport,
}

impl WarmedTx {
    /// Takes the result of the transaction that just ran on `db` with `db.tx_reads` on, or
    /// `None` when it can't be replayed from its reads: the transaction read the coinbase,
    /// or touched an account whose storage a self-destruct cleared.
    #[cfg(feature = "rayon")]
    pub(super) fn capture(
        db: &mut GeneralizedDatabase,
        report: ExecutionReport,
        coinbase: Address,
        coinbase_before: U256,
    ) -> Option<Self> {
        let reads = db.tx_reads.take()?;
        if reads.accounts.contains_key(&coinbase) {
            return None;
        }
        let destroyed = |status: &AccountStatus| {
            matches!(
                status,
                AccountStatus::Destroyed | AccountStatus::DestroyedModified
            )
        };
        let mut accounts = Vec::new();
        let mut codes = Vec::new();
        for (address, before) in &reads.accounts {
            let after = db.current_accounts_state.get(address)?;
            if destroyed(&before.status) || destroyed(&after.status) {
                return None;
            }
            let after = AccountSnapshot::of(after);
            if after == *before {
                continue;
            }
            if after.info.code_hash != before.info.code_hash {
                codes.push(db.codes.get(&after.info.code_hash)?.clone());
            }
            accounts.push((*address, after));
        }
        let mut slots = Vec::new();
        for (&(address, key), before) in &reads.slots {
            let after = *db.current_accounts_state.get(&address)?.storage.get(&key)?;
            if after != *before {
                slots.push(((address, key), after));
            }
        }
        let coinbase_after = coinbase_balance(db, coinbase).ok()?;
        Some(Self {
            reads,
            accounts,
            slots,
            codes,
            coinbase_credit: coinbase_after.checked_sub(coinbase_before)?,
            report,
        })
    }

    /// Whether `db` holds what the transaction read, so running it there would give the
    /// same result, and the transaction's changes apply on top of what `db` has. Loads every
    /// account and slot it read into `db`.
    pub(crate) fn holds(
        &self,
        db: &mut GeneralizedDatabase,
        tx: &Transaction,
        sender: Address,
    ) -> Result<bool, EvmError> {
        // The warmer ran it with the nonce check off.
        if self
            .reads
            .accounts
            .get(&sender)
            .is_none_or(|account| account.info.nonce != tx.nonce())
        {
            return Ok(false);
        }
        // The sender's upfront cost was compared against its balance, which leaves a bound, unless
        // the balance was read exactly. A result without either never ran that check.
        if !self.reads.balances.contains(&sender)
            && !self.reads.balance_bounds.contains_key(&sender)
        {
            return Ok(false);
        }
        for (address, before) in &self.reads.accounts {
            let now = AccountSnapshot::of(db.get_account(*address)?);
            if !account_holds(&self.reads, sender, *address, before, &now) {
                return Ok(false);
            }
        }
        for (&(address, key), before) in &self.reads.slots {
            if db.storage_value(address, key)? != *before {
                return Ok(false);
            }
        }
        for (address, after) in &self.accounts {
            let Some(before) = self.reads.accounts.get(address) else {
                return Ok(false);
            };
            let now = &db.get_account(*address)?.info;
            if shifted(now.balance, before.info.balance, after.info.balance).is_none()
                || shifted_nonce(now.nonce, before.info.nonce, after.info.nonce).is_none()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Writes the transaction's changes to `db`, which [`Self::holds`] its reads, and returns
    /// its report.
    pub(crate) fn apply(
        self,
        db: &mut GeneralizedDatabase,
        coinbase: Address,
    ) -> Result<ExecutionReport, EvmError> {
        for (address, after) in self.accounts {
            let before = self
                .reads
                .accounts
                .get(&address)
                .map(|before| (before.info.balance, before.info.nonce))
                .ok_or_else(|| EvmError::Custom("warmed change without its read".to_string()))?;
            let account = db.get_account_mut(address)?;
            // The transaction's changes to the balance and nonce, on top of the values execution
            // has: both may have moved since the warmer ran where the transaction did not use
            // them exactly.
            let balance =
                shifted(account.info.balance, before.0, after.info.balance).ok_or_else(|| {
                    EvmError::Custom("warmed balance change out of range".to_string())
                })?;
            let nonce = shifted_nonce(account.info.nonce, before.1, after.info.nonce)
                .ok_or_else(|| EvmError::Custom("warmed nonce change out of range".to_string()))?;
            account.info = ethrex_common::types::AccountInfo {
                balance,
                nonce,
                ..after.info
            };
            account.has_storage = after.has_storage;
            account.exists = after.exists;
        }
        for ((address, key), value) in self.slots {
            db.get_account_mut(address)?.storage.insert(key, value);
        }
        for code in self.codes {
            db.codes.entry(code.hash).or_insert(code);
        }
        if self.coinbase_credit.is_zero() {
            db.get_account(coinbase)?;
        } else {
            let account = db.get_account_mut(coinbase)?;
            account.info.balance = account
                .info
                .balance
                .checked_add(self.coinbase_credit)
                .ok_or_else(|| EvmError::Custom("coinbase balance overflow".to_string()))?;
        }
        Ok(self.report)
    }
}

/// Whether an account the transaction read as `before` can be `now` without changing what the
/// transaction observed of it: what it used exactly is unchanged, a balance it only compared
/// against values keeps every comparison's outcome, and what is left keeps whether it is zero,
/// which the account's emptiness depends on.
pub(crate) fn account_holds(
    reads: &TxReads,
    sender: Address,
    address: Address,
    before: &AccountSnapshot,
    now: &AccountSnapshot,
) -> bool {
    let balance_holds = if reads.balances.contains(&address) {
        now.info.balance == before.info.balance
    } else {
        now.info.balance.is_zero() == before.info.balance.is_zero()
            && reads
                .balance_bounds
                .get(&address)
                .is_none_or(|bounds| bounds.admit(now.info.balance))
    };
    // The protocol checks the sender's nonce; elsewhere a nonce is used exactly only for a
    // contract creation's address or an authorization's check.
    let nonce_holds = if address == sender || reads.nonces.contains(&address) {
        now.info.nonce == before.info.nonce
    } else {
        (now.info.nonce == 0) == (before.info.nonce == 0)
    };
    balance_holds
        && nonce_holds
        && now.info.code_hash == before.info.code_hash
        && now.has_storage == before.has_storage
        && now.exists == before.exists
        && !matches!(
            now.status,
            AccountStatus::Destroyed | AccountStatus::DestroyedModified
        )
}

/// `now` moved by what a transaction changed from `before` to `after`, if that stays in range.
fn shifted(now: U256, before: U256, after: U256) -> Option<U256> {
    if after >= before {
        now.checked_add(after - before)
    } else {
        now.checked_sub(before - after)
    }
}

/// [`shifted`] for a nonce.
fn shifted_nonce(now: u64, before: u64, after: u64) -> Option<u64> {
    if after >= before {
        now.checked_add(after - before)
    } else {
        now.checked_sub(before - after)
    }
}

/// The coinbase's balance, read without recording it as the transaction's read.
#[cfg(feature = "rayon")]
pub(super) fn coinbase_balance(
    db: &mut GeneralizedDatabase,
    coinbase: Address,
) -> Result<U256, InternalError> {
    let paused = std::mem::replace(&mut db.reads_paused, true);
    let balance = db.get_account(coinbase).map(|account| account.info.balance);
    db.reads_paused = paused;
    balance
}

/// One slot per transaction of a block, filled by the warmer and taken by execution.
pub struct WarmedTxs {
    slots: Box<[std::sync::Mutex<Option<WarmedTx>>]>,
    /// How many of the block's transactions execution has finished: while it runs one, that
    /// one's position.
    pub(crate) executed: Arc<AtomicUsize>,
    /// The block's discovery budget, with what the warmer and execution did.
    #[cfg(feature = "rayon")]
    budget: DiscoveryBudget,
    #[cfg(not(feature = "rayon"))]
    stats: WarmerStats,
    /// Per transaction, whether its unit discovers or is a discovery candidate already.
    #[cfg(feature = "rayon")]
    discovering: Box<[AtomicBool]>,
    /// Where execution asks for a transaction to be read ahead, while `LEVM::with_read_ahead`
    /// serves the block.
    #[cfg(feature = "rayon")]
    read_ahead_requests: std::sync::Mutex<Option<std::sync::mpsc::Sender<usize>>>,
    /// The position of the transaction read ahead last, plus one; zero before any.
    #[cfg(feature = "rayon")]
    read_ahead: Arc<AtomicUsize>,
}

impl WarmedTxs {
    /// Slots for a block of `transactions` transactions and `block_gas_limit` gas limit.
    pub fn new(transactions: usize, block_gas_limit: u64) -> Self {
        Self {
            slots: (0..transactions)
                .map(|_| std::sync::Mutex::new(None))
                .collect(),
            executed: Arc::new(AtomicUsize::new(0)),
            #[cfg(feature = "rayon")]
            budget: DiscoveryBudget::new(block_gas_limit),
            #[cfg(not(feature = "rayon"))]
            stats: {
                let _ = block_gas_limit;
                WarmerStats::default()
            },
            #[cfg(feature = "rayon")]
            discovering: (0..transactions).map(|_| AtomicBool::new(false)).collect(),
            #[cfg(feature = "rayon")]
            read_ahead_requests: std::sync::Mutex::new(None),
            #[cfg(feature = "rayon")]
            read_ahead: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// What the warmer and execution did with the block so far.
    #[cfg(feature = "rayon")]
    pub fn stats(&self) -> &WarmerStats {
        &self.budget.stats
    }

    /// What the warmer and execution did with the block so far.
    #[cfg(not(feature = "rayon"))]
    pub fn stats(&self) -> &WarmerStats {
        &self.stats
    }

    #[cfg(feature = "rayon")]
    pub(super) fn budget(&self) -> &DiscoveryBudget {
        &self.budget
    }

    /// Marks the transactions at `positions` as discovering already.
    #[cfg(feature = "rayon")]
    pub(super) fn mark_discovering(&self, positions: &[usize]) {
        for &position in positions {
            if let Some(flag) = self.discovering.get(position) {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }

    #[cfg(feature = "rayon")]
    pub(super) fn discovering(&self, position: usize) -> bool {
        self.discovering
            .get(position)
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    #[cfg(feature = "rayon")]
    pub(super) fn set_read_ahead_requests(&self, requests: std::sync::mpsc::Sender<usize>) {
        if let Ok(mut slot) = self.read_ahead_requests.lock() {
            *slot = Some(requests);
        }
    }

    #[cfg(feature = "rayon")]
    pub(super) fn take_read_ahead_requests(&self) {
        if let Ok(mut slot) = self.read_ahead_requests.lock() {
            slot.take();
        }
    }

    /// Records that the transaction at `position` is being read ahead.
    #[cfg(feature = "rayon")]
    pub(super) fn start_read_ahead(&self, position: usize) {
        self.mark_discovering(&[position]);
        self.read_ahead
            .store(position.saturating_add(1), Ordering::Relaxed);
    }

    /// Counts this thread's storage reads that miss the cache while the returned guard lives,
    /// asking for the transaction execution runs to be read ahead once it has missed
    /// [`READ_AHEAD_MISSES`] slots, and counting the misses of a transaction already being read
    /// ahead as late. `None` when no read-ahead serves the block. Counting takes no clock
    /// reading and only runs on a miss.
    #[cfg(feature = "rayon")]
    pub(crate) fn observe_misses(&self) -> Option<ethrex_levm::db::StorageMissObservation> {
        let requests = self.read_ahead_requests.lock().ok()?.clone()?;
        let executed = self.executed.clone();
        let read_ahead = self.read_ahead.clone();
        let late = self.budget.stats.late_misses_after_tier3.clone();
        // The transaction counted and its misses so far.
        let mut counted = (usize::MAX, 0_usize);
        Some(ethrex_levm::db::observe_storage_misses(Box::new(
            move || {
                let position = executed.load(Ordering::Relaxed);
                if counted.0 != position {
                    counted = (position, 0);
                }
                counted.1 = counted.1.saturating_add(1);
                if read_ahead.load(Ordering::Relaxed) == position.saturating_add(1) {
                    late.fetch_add(1, Ordering::Relaxed);
                } else if counted.1 == READ_AHEAD_MISSES {
                    let _ = requests.send(position);
                }
            },
        )))
    }

    #[cfg(feature = "rayon")]
    pub(super) fn put(&self, position: usize, warmed: WarmedTx) {
        if let Some(slot) = self.slots.get(position)
            && let Ok(mut slot) = slot.lock()
        {
            *slot = Some(warmed);
        }
    }

    pub(crate) fn take(&self, position: usize) -> Option<WarmedTx> {
        self.slots.get(position)?.lock().ok()?.take()
    }

    /// Whether execution has finished every transaction of `unit`, so warming it would only
    /// take cores and disk reads from the units still ahead of execution.
    #[cfg(feature = "rayon")]
    pub(super) fn passed(&self, unit: &WarmUnit<'_>) -> bool {
        self.executed.load(Ordering::Relaxed) > unit.last_position()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod reuse_tests {
    use super::*;
    use bytes::Bytes;
    use ethrex_common::types::{
        AccountInfo, AccountState, ChainConfig, CodeMetadata, EIP1559Transaction,
    };
    use ethrex_levm::db::Database;
    use ethrex_levm::db::gen_db::BalanceBounds;
    use ethrex_levm::errors::{DatabaseError, TxResult};
    use std::sync::Arc;

    fn sender() -> Address {
        Address::repeat_byte(1)
    }

    fn pool() -> Address {
        Address::repeat_byte(2)
    }

    fn coinbase() -> Address {
        Address::repeat_byte(3)
    }

    fn key() -> H256 {
        H256::from_low_u64_be(7)
    }

    /// Every account has nonce 4 and balance 100; every slot holds 5.
    struct Store;

    impl Database for Store {
        fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
            Ok(AccountState {
                nonce: 4,
                balance: U256::from(100),
                ..Default::default()
            })
        }
        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::from(5))
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Ok(Code::from_bytecode_unchecked(Bytes::new(), code_hash))
        }
        fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    fn bounds(lower: u64, upper: Option<u64>) -> BalanceBounds {
        BalanceBounds {
            lower: U256::from(lower),
            upper: upper.map(U256::from),
        }
    }

    /// An account as the store holds it, with `nonce` and `balance`.
    fn snapshot(nonce: u64, balance: u64) -> AccountSnapshot {
        let mut snapshot = AccountSnapshot::of(db().get_account(sender()).unwrap());
        snapshot.info = AccountInfo {
            nonce,
            balance: U256::from(balance),
            ..snapshot.info
        };
        snapshot
    }

    /// The sender at nonce 4, with an upfront cost of 60, paid 10 and moved the pool's slot from
    /// 5 to 6.
    fn warmed() -> WarmedTx {
        let mut reads = TxReads::default();
        reads.accounts.insert(sender(), snapshot(4, 100));
        reads.balance_bounds.insert(sender(), bounds(60, None));
        reads.accounts.insert(pool(), snapshot(4, 100));
        reads.slots.insert((pool(), key()), U256::from(5));
        WarmedTx {
            reads,
            accounts: vec![(sender(), snapshot(5, 90))],
            slots: vec![((pool(), key()), U256::from(6))],
            codes: Vec::new(),
            coinbase_credit: U256::from(3),
            report: ExecutionReport {
                result: TxResult::Success,
                gas_used: 21_000,
                gas_spent: 21_000,
                gas_refunded: 0,
                state_gas_used: 0,
                output: Bytes::new(),
                logs: Vec::new(),
                payer_address: None,
                frame_results: None,
            },
        }
    }

    fn tx(nonce: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            ..Default::default()
        })
    }

    fn db() -> GeneralizedDatabase {
        GeneralizedDatabase::new(Arc::new(Store))
    }

    #[test]
    fn holds_only_where_every_read_is_unchanged() {
        assert!(warmed().holds(&mut db(), &tx(4), sender()).unwrap());
        // Run with the nonce check off, so the nonce is checked here.
        assert!(!warmed().holds(&mut db(), &tx(5), sender()).unwrap());

        let mut changed_slot = db();
        changed_slot.get_account(pool()).unwrap();
        changed_slot
            .get_account_mut(pool())
            .unwrap()
            .storage
            .insert(key(), U256::from(8));
        assert!(!warmed().holds(&mut changed_slot, &tx(4), sender()).unwrap());

        let with_pool_balance = |balance: u64| {
            let mut db = db();
            db.get_account_mut(pool()).unwrap().info.balance = U256::from(balance);
            db
        };
        // A balance the transaction did not read exactly may differ, but not whether it is zero.
        assert!(
            warmed()
                .holds(&mut with_pool_balance(1), &tx(4), sender())
                .unwrap()
        );
        assert!(
            !warmed()
                .holds(&mut with_pool_balance(0), &tx(4), sender())
                .unwrap()
        );
        let mut read_exactly = warmed();
        read_exactly.reads.balances.insert(pool());
        assert!(
            !read_exactly
                .holds(&mut with_pool_balance(1), &tx(4), sender())
                .unwrap()
        );
        // The sender's balance only has to cover its upfront cost, unless the transaction read
        // it exactly.
        let with_sender_balance = |balance: u64| {
            let mut db = db();
            db.get_account_mut(sender()).unwrap().info.balance = U256::from(balance);
            db
        };
        assert!(
            warmed()
                .holds(&mut with_sender_balance(60), &tx(4), sender())
                .unwrap()
        );
        assert!(
            !warmed()
                .holds(&mut with_sender_balance(59), &tx(4), sender())
                .unwrap()
        );
        let mut read_sender = warmed();
        read_sender.reads.balances.insert(sender());
        assert!(
            !read_sender
                .holds(&mut with_sender_balance(99), &tx(4), sender())
                .unwrap()
        );
        assert!(read_sender.holds(&mut db(), &tx(4), sender()).unwrap());
        // A result whose sender's balance was never compared against its upfront cost is not
        // taken.
        let mut unchecked = warmed();
        unchecked.reads.balance_bounds.clear();
        assert!(!unchecked.holds(&mut db(), &tx(4), sender()).unwrap());

        // A nonce the transaction did not use exactly may differ, but not whether it is zero.
        let with_pool_nonce = |nonce: u64| {
            let mut db = db();
            db.get_account_mut(pool()).unwrap().info.nonce = nonce;
            db
        };
        assert!(
            warmed()
                .holds(&mut with_pool_nonce(5), &tx(4), sender())
                .unwrap()
        );
        assert!(
            !warmed()
                .holds(&mut with_pool_nonce(0), &tx(4), sender())
                .unwrap()
        );
        let mut used_nonce = warmed();
        used_nonce.reads.nonces.insert(pool());
        assert!(
            !used_nonce
                .holds(&mut with_pool_nonce(5), &tx(4), sender())
                .unwrap()
        );

        // A balance only compared against values holds while every comparison does.
        let bounded = |lower: u64, upper: Option<u64>| {
            let mut warmed = warmed();
            warmed
                .reads
                .balance_bounds
                .insert(pool(), bounds(lower, upper));
            warmed
        };
        assert!(
            bounded(60, None)
                .holds(&mut with_pool_balance(60), &tx(4), sender())
                .unwrap()
        );
        assert!(
            !bounded(60, None)
                .holds(&mut with_pool_balance(59), &tx(4), sender())
                .unwrap()
        );
        assert!(
            bounded(0, Some(100))
                .holds(&mut with_pool_balance(99), &tx(4), sender())
                .unwrap()
        );
        assert!(
            !bounded(0, Some(100))
                .holds(&mut with_pool_balance(100), &tx(4), sender())
                .unwrap()
        );
    }

    /// A result whose change to a balance would leave it out of range on top of the balance
    /// execution has is not taken, so applying it cannot fail.
    #[test]
    fn holds_only_where_the_changes_apply() {
        let mut warmed = warmed();
        // The pool paid 90 out of the 100 it had, with nothing recorded against its balance.
        warmed.accounts.push((pool(), snapshot(4, 10)));
        let with_pool_balance = |balance: u64| {
            let mut db = db();
            db.get_account_mut(pool()).unwrap().info.balance = U256::from(balance);
            db
        };
        assert!(
            warmed
                .holds(&mut with_pool_balance(90), &tx(4), sender())
                .unwrap()
        );
        assert!(
            !warmed
                .holds(&mut with_pool_balance(89), &tx(4), sender())
                .unwrap()
        );
    }

    /// The sender's change is applied on top of the balance execution has, which may differ from
    /// the one the warmer ran with by more than the transaction moved.
    #[test]
    fn apply_moves_the_sender_by_its_change() {
        let mut db = db();
        db.get_account_mut(sender()).unwrap().info.balance = U256::from(500);
        let warmed = warmed();
        assert!(warmed.holds(&mut db, &tx(4), sender()).unwrap());
        warmed.apply(&mut db, coinbase()).unwrap();
        let sender_after = &db.current_accounts_state[&sender()];
        assert_eq!(
            (sender_after.info.nonce, sender_after.info.balance),
            (5, U256::from(490))
        );
    }

    /// A nonce the transaction did not use is kept as execution has it, with the transaction's
    /// change, if any, on top.
    #[test]
    fn apply_keeps_a_nonce_the_transaction_did_not_use() {
        let mut warmed = warmed();
        let mut touched = snapshot(4, 100);
        touched.info.balance = U256::from(130);
        warmed.accounts.push((pool(), touched));
        let mut db = db();
        db.get_account_mut(pool()).unwrap().info.nonce = 11;

        assert!(warmed.holds(&mut db, &tx(4), sender()).unwrap());
        warmed.apply(&mut db, coinbase()).unwrap();
        let pool_after = &db.current_accounts_state[&pool()];
        assert_eq!(
            (pool_after.info.nonce, pool_after.info.balance),
            (11, U256::from(130))
        );
    }

    /// A credit to an account whose balance the transaction did not read is applied on top of
    /// the balance execution has.
    #[test]
    fn apply_adds_a_credit_to_the_current_balance() {
        let mut warmed = warmed();
        let mut credited = AccountSnapshot::of(&{
            let mut db = db();
            db.get_account(pool()).unwrap().clone()
        });
        credited.info.balance = U256::from(130);
        warmed.accounts.push((pool(), credited));
        let mut db = db();
        db.get_account_mut(pool()).unwrap().info.balance = U256::from(500);

        assert!(warmed.holds(&mut db, &tx(4), sender()).unwrap());
        warmed.apply(&mut db, coinbase()).unwrap();
        assert_eq!(
            db.current_accounts_state[&pool()].info.balance,
            U256::from(530)
        );
    }

    #[test]
    fn apply_writes_the_changes_and_credits_the_coinbase() {
        let mut db = db();
        let warmed = warmed();
        assert!(warmed.holds(&mut db, &tx(4), sender()).unwrap());
        let report = warmed.apply(&mut db, coinbase()).unwrap();

        assert_eq!(report.gas_used, 21_000);
        let sender_after = &db.current_accounts_state[&sender()];
        assert_eq!(
            (sender_after.info.nonce, sender_after.info.balance),
            (5, U256::from(90))
        );
        assert_eq!(sender_after.status, AccountStatus::Modified);
        assert_eq!(
            db.current_accounts_state[&pool()].storage[&key()],
            U256::from(6)
        );
        assert_eq!(
            db.current_accounts_state[&coinbase()].info.balance,
            U256::from(103)
        );
        // The original slot value stays the baseline the state diff compares against.
        assert_eq!(
            db.initial_accounts_state[&pool()].storage[&key()],
            U256::from(5)
        );
    }
}
