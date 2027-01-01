//! Quotes for what the pools will be once transactions that wait in the mempool have run.
//!
//! A swap sent now runs after those that pay more. So the node runs them first, on the state
//! of the head, and moves the pools by their logs, as it does with a new block. The real block
//! can still differ: builders see transactions that never reach the mempool, and order as they
//! like.
//!
//! When the node builds a block itself, that block has been run already: see
//! [`QuoteEngine::after_block`].

use crate::{
    Block, Known, Look, Pool, QuoteEngine, QuoteError, Snapshot,
    ask::{NextBlock, next_header},
    building::quietly,
    load::View,
    pinned, pinned_apart,
    probe::{Source, sample_again},
    still,
    swap::Bench,
};
use ethrex_blockchain::{
    mempool::{Mempool, PendingTxFilter},
    payload::PayloadBuildResult,
    vm::{ReplayedVmDatabase, StoreVmDatabase},
};
use ethrex_common::{
    Address, Bloom, BloomInput, H256, U256,
    types::{
        AccountInfo, AccountUpdate, BlockHeader, ELASTICITY_MULTIPLIER, Log, MempoolTransaction,
        Transaction, calculate_base_fee_per_gas,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::StateView;
use ethrex_vm::{Evm, VmDatabase, check_2d_gas_allowance};
use std::{
    collections::{BTreeMap, BinaryHeap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

/// A look at the mempool serves everybody who asks within this time.
const FRESH: Duration = Duration::from_millis(250);
/// Most time to spend running transactions. Those that pay most have run by then.
const PATIENCE: Duration = Duration::from_millis(300);
/// How long transactions that were named may run.
const LONGEST: Duration = Duration::from_secs(2);
/// Withdrawals are counted in these.
const GWEI: u64 = 1_000_000_000;

/// The pools after some transactions that are in no block yet.
pub struct Ahead {
    /// Has the number and the hash of the block the transactions ran on.
    pub snapshot: Arc<Snapshot>,
    /// How many ran.
    pub transactions: usize,
    pub(crate) changes: Vec<AccountUpdate>,
    /// The time of the next block, if it is known.
    pub(crate) time: Option<u64>,
    /// The block they are in, if the node has built it. What is tried on top must not show
    /// outside then.
    pub(crate) built: Option<BlockHeader>,
    /// Pools known by trying them that the transactions touched. Left out of the snapshot.
    pub(crate) lost: Vec<Source>,
    /// The same pools without market makers, if this has any.
    pub(crate) without_makers: Option<Arc<Snapshot>>,
}

#[derive(Debug, thiserror::Error)]
pub enum AheadError {
    #[error(transparent)]
    Quote(#[from] QuoteError),
    #[error("no quotes yet")]
    NotReady,
    #[error("transaction {0:#x} cannot run now: {1}")]
    CannotRun(H256, String),
    #[error("the transactions take too long")]
    TooLong,
    #[error("these prices are for block {0}, not the next one")]
    OtherBlock(u64),
    #[error("block {0} is not built on the block of the quotes")]
    OtherParent(u64),
}

/// The gas left in a block, counted as the builder does. From Amsterdam on, gas for new state has a
/// limit of its own, and refunds do not make room.
struct Room {
    amsterdam: bool,
    limit: u64,
    regular: u64,
    state: u64,
}

impl Room {
    /// Whether a transaction may use all it asks for.
    fn fits(&self, transaction: &Transaction) -> bool {
        if self.amsterdam {
            check_2d_gas_allowance(transaction, self.regular, self.state, self.limit).is_ok()
        } else {
            let used = self.regular + self.state;
            transaction.gas_limit() <= self.limit.saturating_sub(used)
        }
    }

    /// Counts what one used, `state` of it for new state. Tells if there was room.
    fn take(&mut self, used: u64, state: u64) -> bool {
        let regular = self.regular.saturating_add(used.saturating_sub(state));
        let state = self.state.saturating_add(state);
        if self.amsterdam && regular.max(state) > self.limit {
            return false;
        }
        (self.regular, self.state) = (regular, state);
        true
    }
}

impl QuoteEngine {
    /// After the transactions of the mempool that fit in the next block, the best paid first.
    pub fn after_mempool(&self, mempool: &Mempool) -> Result<Arc<Ahead>, AheadError> {
        // Held meanwhile, so that everybody waits for one run instead of starting others.
        let mut last = self.ahead.lock().unwrap_or_else(|e| e.into_inner());
        let head = self.snapshot().ok_or(AheadError::NotReady)?;
        if let Some(look) = &*last
            && look.at.elapsed() < FRESH
            && Arc::ptr_eq(&look.base, &head)
        {
            return Ok(Arc::clone(&look.ahead));
        }
        // There can be another head by now. What follows goes by one only.
        let (known, head) = self.trial_now()?;
        let header = self.header(&head)?;
        let base_fee = next_with_fee(&header).base_fee_per_gas;
        let filter = PendingTxFilter {
            base_fee,
            only_plain_txs: true,
            ..PendingTxFilter::default()
        };
        let waiting = mempool
            .filter_transactions(&filter)
            .map_err(QuoteError::from)?;
        let ordered = Ordered::new(waiting.into_values(), base_fee);
        let ahead = Arc::new(self.run_ahead((known, Arc::clone(&head)), ordered, false)?);
        *last = Some(Look {
            at: Instant::now(),
            base: head,
            ahead: Arc::clone(&ahead),
        });
        Ok(ahead)
    }

    /// After these transactions, in this order. Fails if one of them cannot run. One that runs
    /// and reverts is fine.
    pub fn after(&self, transactions: Vec<MempoolTransaction>) -> Result<Ahead, AheadError> {
        self.run_ahead(self.trial_now()?, transactions.into_iter(), true)
    }

    /// The snapshot, and a copy of what is known that is in step with it. The lock is held for no
    /// longer: updates and those who ask for quotes need it while transactions run.
    fn trial_now(&self) -> Result<(Known, Arc<Snapshot>), AheadError> {
        let known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let old = self.snapshot().ok_or(AheadError::NotReady)?;
        Ok((known.for_trial_on(&old), old))
    }

    /// After a block that the node has built on the head and nobody has proposed yet, as if a swap
    /// were added at its end. Runs none of its transactions: the builder kept their logs and what
    /// they changed.
    ///
    /// It tells what is in the block, so it must not be served outside the node, and it logs
    /// nothing. See [`Self::with_all_pools`] for what it leaves out. Code that wants it all the time has [`crate::BuildingQuotes`].
    pub fn after_block(&self, built: &PayloadBuildResult) -> Result<Ahead, AheadError> {
        self.ahead_of_block(built).map(|(_, ahead)| ahead)
    }

    /// The same with the pools that are known by trying them and that the block touched, which
    /// [`Self::after_block`] leaves out: trying them again can take many times as long as all the
    /// rest. `None` if there are none. Fails if there is another head by now.
    pub fn with_all_pools(&self, ahead: &Ahead) -> Result<Option<Ahead>, AheadError> {
        let base = self.snapshot().ok_or(AheadError::NotReady)?;
        if base.hash != ahead.snapshot.hash {
            return Err(AheadError::OtherParent(ahead.snapshot.number));
        }
        self.try_lost(&base, ahead, || true)
    }

    /// As [`Self::with_all_pools`], until `go_on` says no.
    pub(crate) fn try_lost(
        &self,
        base: &Snapshot,
        ahead: &Ahead,
        go_on: impl Fn() -> bool + Sync,
    ) -> Result<Option<Ahead>, AheadError> {
        let Some(built) = ahead.built.as_ref().filter(|_| !ahead.lost.is_empty()) else {
            return Ok(None);
        };
        // The work may have waited for its turn.
        if !go_on() {
            return Ok(None);
        }
        quietly(|| {
            let head = self.header(base)?;
            let bench = Bench::in_block(self, &head, ahead, built)?;
            let view = self.store.unshared_state_view(head.state_root);
            let view = view.map_err(QuoteError::from)?;
            let view = view.ok_or(QuoteError::StateUnavailable(head.number))?;
            let view = View::new(view, &ahead.changes);
            let old = &ahead.snapshot;
            let found = sample_again(ahead.lost.clone(), &bench, &view, old, go_on)?;
            Ok(found.map(|found| {
                let mut pools = old.pools.clone();
                pools.extend(found);
                Ahead {
                    snapshot: Arc::new(Snapshot::new(old.number, old.hash, pools, &self.core)),
                    transactions: ahead.transactions,
                    changes: ahead.changes.clone(),
                    time: ahead.time,
                    built: ahead.built.clone(),
                    lost: Vec::new(),
                    without_makers: None,
                }
            }))
        })
    }

    /// [`Self::after_block`], and the snapshot it started from.
    pub(crate) fn ahead_of_block(
        &self,
        built: &PayloadBuildResult,
    ) -> Result<(Arc<Snapshot>, Ahead), AheadError> {
        quietly(|| self.try_block(built))
    }

    fn try_block(&self, built: &PayloadBuildResult) -> Result<(Arc<Snapshot>, Ahead), AheadError> {
        // Held to copy and no longer: updates and those who ask for quotes need it too.
        let block = &built.payload.header;
        let old = self.snapshot().ok_or(AheadError::NotReady)?;
        let ready = self.trial.load_full();
        let ready =
            ready.filter(|ready| block.parent_hash == old.hash && Arc::ptr_eq(&ready.0, &old));
        let (known, old, head) = if let Some(ready) = ready {
            let head = self.header(&old)?;
            (ready.1.for_trial(), old, head)
        } else {
            let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
            let old = self.snapshot().ok_or(AheadError::NotReady)?;
            if block.parent_hash != old.hash {
                return Err(AheadError::OtherParent(block.number));
            }
            let head = self.header(&old)?;
            // Only about the confirmed state.
            self.learn(&head, &old, &mut known)?;
            (known.for_trial_on(&old), old, head)
        };
        let state = pinned_apart(&self.store, &head)?;
        let view = self.store.unshared_state_view(head.state_root);
        let view = view.map_err(QuoteError::from)?;
        let view = view.ok_or(QuoteError::StateUnavailable(head.number))?;
        let logs = built.receipts.iter().flat_map(|receipt| &receipt.logs);
        let ran = Ran {
            logs: logs.cloned().collect(),
            transactions: built.payload.body.transactions.len(),
            changes: before_withdrawals(built, &state)?,
            built: Some(block.clone()),
        };
        let ahead = self.settle(&old, &head, state, view, ran, known)?;
        Ok((old, ahead))
    }

    fn run_ahead(
        &self,
        (known, old): (Known, Arc<Snapshot>),
        transactions: impl Iterator<Item = MempoolTransaction>,
        all: bool,
    ) -> Result<Ahead, AheadError> {
        // Only now, so that waiting for others does not cost transactions.
        let started = Instant::now();
        let head = self.header(&old)?;
        let next = next_with_fee(&head);
        let state = pinned(&self.store, &head)?;
        let mut vm = Evm::new_for_l1(state.clone(), Arc::new(NativeCrypto));
        let mut logs = Vec::new();
        let mut gas = 0;
        let mut room = Room {
            amsterdam: self
                .store
                .get_chain_config()
                .is_amsterdam_activated(next.timestamp),
            limit: next.gas_limit,
            regular: 0,
            state: 0,
        };
        let mut ran = 0;
        let mut stuck = HashSet::new();
        for pending in transactions {
            let (transaction, sender) = (pending.transaction(), pending.sender());
            let full = !room.fits(transaction);
            if !all {
                if started.elapsed() > PATIENCE {
                    break;
                }
                // What follows from the same sender needs this one first.
                if full || stuck.contains(&sender) {
                    stuck.insert(sender);
                    continue;
                }
            } else if started.elapsed() > LONGEST {
                return Err(AheadError::TooLong);
            } else if full {
                let reason = "the block is full".to_owned();
                return Err(AheadError::CannotRun(
                    transaction.hash(&NativeCrypto),
                    reason,
                ));
            }
            match vm.execute_tx(transaction, &next, &mut gas, sender) {
                // It took more than there is, which only shows afterwards.
                Ok((_, report)) if !room.take(report.gas_used, report.state_gas_used) => {
                    vm.undo_last_tx()
                        .map_err(|error| QuoteError::Vm(error.to_string()))?;
                    if all {
                        let reason = "the block is full".to_owned();
                        let hash = transaction.hash(&NativeCrypto);
                        return Err(AheadError::CannotRun(hash, reason));
                    }
                    stuck.insert(sender);
                }
                Ok((receipt, _)) => {
                    logs.extend(receipt.logs);
                    ran += 1;
                }
                Err(error) if all => {
                    let reason = error.to_string();
                    return Err(AheadError::CannotRun(
                        transaction.hash(&NativeCrypto),
                        reason,
                    ));
                }
                Err(_) => {
                    stuck.insert(sender);
                }
            }
        }
        let changes = vm
            .get_state_transitions()
            .map_err(|error| QuoteError::Vm(error.to_string()))?;
        let ran = Ran {
            logs,
            transactions: ran,
            changes,
            built: None,
        };
        let view = self.store.state_view(head.state_root);
        let view = view.map_err(QuoteError::from)?;
        let view = view.ok_or(QuoteError::StateUnavailable(head.number))?;
        self.settle(&old, &head, state, view, ran, known)
    }

    /// The pools once transactions have run on the state of `head`, the block of `old`.
    fn settle(
        &self,
        old: &Snapshot,
        head: &BlockHeader,
        state: StoreVmDatabase,
        view: StateView,
        ran: Ran,
        mut known: Known,
    ) -> Result<Ahead, AheadError> {
        let Ran {
            logs,
            transactions,
            changes,
            built,
        } = ran;
        let view = View::new(view, &changes);
        let state = ReplayedVmDatabase::new(state, changes.clone());
        let mut asked = NextBlock::over(state, head);
        if let Some(built) = &built {
            asked = asked.in_block(built);
        }
        let mut follow = |pools: &[Pool], bloom, logs, known: &mut Known| {
            let blocks = [Block {
                hash: old.hash,
                bloom,
                logs: Some(logs),
            }];
            let followed = self.follow(pools, &blocks, &view, &mut asked, None, known);
            followed.map(|(pools, _)| pools)
        };
        let pools = if let Some(built) = &built {
            let on_time = built.timestamp == next_header(head).timestamp;
            let (still, moved) = still::split(old, &logs, &view, on_time, &mut known);
            // Whatever is left has to be looked at.
            let any = Bloom::repeat_byte(0xff);
            still::join(old, still, follow(&moved, any, logs, &mut known)?)
        } else {
            let mut bloom = Bloom::zero();
            for log in &logs {
                bloom.accrue(BloomInput::Raw(log.address.as_bytes()));
                for topic in &log.topics {
                    bloom.accrue(BloomInput::Raw(&topic.0));
                }
            }
            follow(&old.pools, bloom, logs, &mut known)?
        };
        Ok(Ahead {
            snapshot: Arc::new(Snapshot::new(old.number, old.hash, pools, &self.core)),
            transactions,
            changes,
            time: None,
            built,
            lost: std::mem::take(&mut known.probed.lost),
            without_makers: None,
        })
    }
}

/// What the transactions of a block changed. Withdrawals are paid after the last one, so a swap at
/// the end of the block cannot spend them. The system contracts called after that stay as they
/// are then: no pool asks them.
fn before_withdrawals(
    built: &PayloadBuildResult,
    parent: &StoreVmDatabase,
) -> Result<Vec<AccountUpdate>, QuoteError> {
    let mut paid: BTreeMap<Address, U256> = BTreeMap::new();
    for withdrawal in built.payload.body.withdrawals.iter().flatten() {
        *paid.entry(withdrawal.address).or_default() +=
            U256::from(withdrawal.amount) * U256::from(GWEI);
    }
    let mut changes = built.account_updates.clone();
    for (address, paid) in paid {
        let place = changes
            .iter()
            .position(|account| account.address == address)
            .unwrap_or_else(|| {
                changes.push(AccountUpdate::new(address));
                changes.len() - 1
            });
        let Some(account) = changes.get_mut(place) else {
            continue;
        };
        // An account that got back exactly what it had spent has not changed.
        if account.info.is_none() {
            let before = parent.get_account_state(address);
            let before = before.map_err(|error| QuoteError::Vm(error.to_string()))?;
            account.info = before.map(|state| AccountInfo {
                code_hash: state.code_hash,
                balance: state.balance,
                nonce: state.nonce,
            });
        }
        if let Some(info) = &mut account.info {
            info.balance = info.balance.saturating_sub(paid);
        }
    }
    Ok(changes)
}

/// What transactions did, wherever they ran.
struct Ran {
    logs: Vec<Log>,
    transactions: usize,
    changes: Vec<AccountUpdate>,
    /// The header of their block, if the node has built it.
    built: Option<BlockHeader>,
}

fn next_with_fee(head: &BlockHeader) -> BlockHeader {
    let base_fee = calculate_base_fee_per_gas(
        head.gas_limit,
        head.gas_limit,
        head.gas_used,
        head.base_fee_per_gas.unwrap_or_default(),
        ELASTICITY_MULTIPLIER,
    );
    BlockHeader {
        base_fee_per_gas: base_fee,
        ..next_header(head)
    }
}

/// Transactions by what they pay on top of the base fee, those of one sender in their order.
struct Ordered {
    /// What the next transaction of each sender pays, and the sender's place in `senders`.
    /// Equal pay goes to whoever came first.
    heads: BinaryHeap<(U256, std::cmp::Reverse<u128>, usize)>,
    senders: Vec<std::vec::IntoIter<MempoolTransaction>>,
    base_fee: Option<u64>,
}

impl Ordered {
    fn new(senders: impl Iterator<Item = Vec<MempoolTransaction>>, base_fee: Option<u64>) -> Self {
        let mut ordered = Self {
            heads: BinaryHeap::new(),
            senders: senders.map(Vec::into_iter).collect(),
            base_fee,
        };
        for sender in 0..ordered.senders.len() {
            ordered.queue(sender);
        }
        ordered
    }

    fn queue(&mut self, sender: usize) {
        let first = self.senders.get(sender).and_then(|s| s.as_slice().first());
        if let Some(first) = first
            && let Some(tip) = first.transaction().effective_gas_tip(self.base_fee)
        {
            let time = std::cmp::Reverse(first.time());
            self.heads.push((tip, time, sender));
        }
    }
}

impl Iterator for Ordered {
    type Item = MempoolTransaction;

    fn next(&mut self) -> Option<Self::Item> {
        let (_, _, sender) = self.heads.pop()?;
        let transaction = self.senders.get_mut(sender)?.next();
        self.queue(sender);
        transaction
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::{
        Address, U256,
        types::{EIP1559Transaction, Transaction},
    };

    #[test]
    fn the_best_paid_go_first_but_each_sender_in_order() {
        let transaction = |sender: u8, nonce, tip: u64| {
            let transaction = EIP1559Transaction {
                nonce,
                max_priority_fee_per_gas: U256::from(tip),
                max_fee_per_gas: U256::from(100),
                ..Default::default()
            };
            let sender = Address::repeat_byte(sender);
            MempoolTransaction::new(Transaction::EIP1559Transaction(transaction), sender)
        };
        let senders = vec![
            vec![transaction(1, 0, 5), transaction(1, 1, 50)],
            vec![transaction(2, 7, 20), transaction(2, 8, 1)],
            vec![],
        ];
        let order: Vec<_> = Ordered::new(senders.into_iter(), Some(10))
            .map(|t| (t.sender().0[0], t.transaction().nonce()))
            .collect();
        assert_eq!(order, [(2, 7), (1, 0), (1, 1), (2, 8)]);
    }

    #[test]
    fn room_is_counted_as_the_builder_does() {
        let asks = |gas_limit| {
            Transaction::EIP1559Transaction(EIP1559Transaction {
                gas_limit,
                ..Default::default()
            })
        };
        let mut before = Room {
            amsterdam: false,
            limit: 100,
            regular: 0,
            state: 0,
        };
        assert!(before.take(60, 0));
        assert!(before.fits(&asks(40)) && !before.fits(&asks(41)));
        // New state has as much room again, but what a transaction asks for has to fit in both.
        let mut room = Room {
            amsterdam: true,
            ..before
        };
        (room.regular, room.state) = (0, 0);
        assert!(room.take(90, 70));
        assert_eq!((room.regular, room.state), (20, 70));
        assert!(room.fits(&asks(30)) && !room.fits(&asks(31)));
        assert!(!room.take(31, 31));
        assert_eq!((room.regular, room.state), (20, 70));
    }
}
