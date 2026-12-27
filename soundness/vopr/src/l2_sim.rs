#![forbid(unsafe_code)]

//! L2 Sequencer ↔ Simulated Chaos L1 deterministic actor simulation built on
//! `spawned-concurrency = "0.9.2"`, `spawned-rt = "0.9.2"`, and `spawned-test = "0.9.2"`.
//!
//! Runs under standard Tokio AND under deterministic single-threaded virtual-time
//! scheduling (`RUSTFLAGS="--cfg spawned_sim --cfg tokio_unstable"`).
//!
//! ## Actors
//! - [`ChaosL1Actor`]: simulates an L1 chain with canonical deposit events, committed L2
//!   batches, L1 reorgs (within confirmation depth `K`, plus explicit beyond-`K` finality
//!   reorg testing), dropped/delayed L1 transactions, gas spikes (`base_fee > max_fee_cap`),
//!   and stale RPC snapshots.
//! - [`L1WatcherActor`]: polls `ChaosL1Actor` (tolerating stale RPC views and shallow L1
//!   reorgs), checks confirmed block-hash finality continuity (detecting beyond-`K` deep
//!   L1 reorgs loudly), and yields confirmed deposits in exact canonical order.
//! - [`L1CommitterActor`]: seals L2 batches from confirmed deposits + L2 activity,
//!   tracks L1 inclusion across reorgs/gas spikes/dropped txs, enforces stale-RPC height
//!   monotonicity, and commits strictly monotonic contiguous batches with zero duplicates.
//!
//! ## Verification
//! - Continuous per-tick safety invariants: zero duplicate commits, strict L2 state-root
//!   hash-chain continuity, exact ordered equality between canonical confirmed L1 deposits
//!   and the flattened deposit stream inside committed L1 batches on settle.
//! - Unfiltered Porcupine-style sequential linearizability verification via
//!   `spawned_test::linearizability::check` against [`L2LedgerModel`] (modeling mempool
//!   acceptance, L1 inclusion, L1 reorg rollbacks, and illegal duplicates/skips).
//! - Virtual-time progress deadline watchdog (`spawned_rt::tasks::timeout`) +
//!   `spawned_concurrency::introspection::info` checks, proven sensitive by an explicit
//!   stalled-actor mutant test.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ethrex_common::H256;
use spawned_concurrency::introspection::{self, Detector, ReportAction, Watchdog, WatchdogConfig};
use spawned_concurrency::tasks::{ActorRef, ActorStart as _, Context};
use spawned_concurrency::{Response, actor, protocol, sometimes};
use spawned_test::linearizability::{Model, Operation, Verdict, check as check_linearizability};

use crate::rng::VoprRng;

/// Confirmation depth `K` (L1 blocks must have at least `K` confirmations before
/// `L1WatcherActor` treats deposits as confirmed).
pub const L1_CONFIRMATION_DEPTH: u64 = 2;

/// Maximum L1 base fee (gwei) the committer is willing to pay before deferring on a gas spike.
pub const L2_COMMITTER_MAX_FEE_GWEI: u64 = 80;

/// Virtual-time progress deadline for every actor RPC turn (instant under `--cfg spawned_sim`).
pub const ACTOR_PROGRESS_DEADLINE: Duration = Duration::from_secs(2);

/// One canonical L1 deposit event.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct L1Deposit {
    pub deposit_id: u64,
    pub l1_block: u64,
    pub amount_wei: u64,
    pub salt: u64,
}

/// One L2 batch commitment posted on L1.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct L2BatchCommit {
    pub batch_number: u64,
    pub prev_state_root: H256,
    pub new_state_root: H256,
    pub tx_salt: u64,
    pub included_deposit_ids: Vec<u64>,
    /// L1 sender account nonce used to submit this batch (reused across replacement/resubmit
    /// attempts so Ethereum L1 nonce semantics prevent concurrent double-execution!).
    pub tx_nonce: u64,
}

/// One L1 block in the simulated `ChaosL1Actor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimL1Block {
    pub number: u64,
    pub hash: H256,
    pub parent_hash: H256,
    pub base_fee_gwei: u64,
    pub deposits: Vec<L1Deposit>,
    pub committed_batches: Vec<L2BatchCommit>,
}

/// RPC view returned by `ChaosL1Actor` (may be stale when stale-RPC chaos is active).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L1RpcView {
    /// Monotonic view ID recorded inside `ChaosL1Actor` so the independent driver oracle can
    /// verify `L1CommitterActor`'s seal-timing & 2-batch-limit decisions against ground truth!
    pub view_id: u64,
    pub observed_head: u64,
    pub base_fee_gwei: u64,
    pub canonical_blocks: Vec<SimL1Block>,
}

/// Authoritative record of a served `query_rpc` snapshot stored inside `ChaosL1Actor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordedRpcView {
    pub observed_head: u64,
    pub committed_tip: u64,
}

/// Non-stale canonical tip observation returned by `ChaosL1Actor::observe_canonical_tip`
/// for independent concurrent observer clients in Porcupine linearizability histories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalTipSnapshot {
    pub height: u64,
    pub on_chain_tip: u64,
}

/// Chaos action applied to `ChaosL1Actor` on one tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L1ChaosAction {
    /// Mine a new L1 block with `new_deposits` and optional gas spike.
    MineBlock {
        base_fee_gwei: u64,
        new_deposits: Vec<(u64, u64)>,
    },
    /// Reorg the top `depth` L1 blocks onto a competing L1 fork. When
    /// `allow_beyond_confirmation` is false, depth is clamped to `L1_CONFIRMATION_DEPTH`;
    /// when true, depth may exceed `L1_CONFIRMATION_DEPTH` to test finality-reorg detection.
    Reorg {
        depth: u64,
        allow_beyond_confirmation: bool,
        fork_salt: u64,
    },
    /// Toggle whether the next submitted L1 commit tx gets silently dropped in mempool.
    SetDropNextTx(bool),
    /// Toggle stale RPC view (returning a lagging L1 snapshot).
    SetStaleRpc(bool),
}

/// Outcome of applying a chaos action on `ChaosL1Actor` (used to record exact unfiltered
/// L1 inclusion / rollback events in the linearizability history).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L1ChaosOutcome {
    pub new_head: u64,
    /// Actual `(batch_number, tx_nonce)` pairs mined on canonical L1 in this block.
    pub included_batches: Vec<(u64, u64)>,
    pub reorged: bool,
    pub remaining_committed_tip: u64,
}

/// Outcome of submitting an L2 batch commit tx to `ChaosL1Actor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitTxOutcome {
    /// Included in the pending L1 mempool (will land on next mined block unless dropped/reorged).
    AcceptedToMempool,
    /// Silently dropped by L1 mempool / network congestion.
    DroppedByMempool,
    /// Rejected due to L1 gas spike (`base_fee_gwei > max_fee_gwei`).
    DeferredGasSpike { current_base_fee_gwei: u64 },
    /// Harmless idempotent `nonce too low` rejection when a same-nonce replacement resubmit
    /// raced with a concurrent `MineBlock` that already mined `(batch_number, tx_nonce)`.
    StaleNonceAlreadyMined { batch_number: u64, tx_nonce: u64 },
    /// Rejected by Ethereum sender-nonce check (`tx_nonce > expected_sender_nonce`) when a
    /// concurrent L1 reorg rolled back the canonical sender nonce while this tx was in flight.
    NonceGapTooHigh { expected: u64, got: u64 },
    /// Reverted by L1 `OnChainProposer` contiguity check (`batch_number != lastCommittedBatch + 1`)
    /// when a concurrent L1 reorg rolled back the previous batch while this commit was in flight.
    RevertedNonContiguous { expected: u64, got: u64 },
    /// Rejected by L1 contract because `batch_number` was already committed on canonical L1
    /// under the next executable L1 sender nonce — a real double-commit bug!
    DuplicateBatchRejected { batch_number: u64 },
}

/// Ground-truth snapshot of `ChaosL1Actor` for invariant checking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L1GroundTruth {
    pub head_number: u64,
    pub canonical_blocks: Vec<SimL1Block>,
    pub total_reorgs: u64,
    pub total_gas_spikes: u64,
    pub total_dropped_txs: u64,
    pub total_stale_rpc_reads: u64,
    pub all_commit_submissions: Vec<L2BatchCommit>,
    pub duplicate_commit_attempts: Vec<u64>,
    pub recorded_rpc_views: BTreeMap<u64, RecordedRpcView>,
}

#[protocol]
pub trait ChaosL1Protocol: Send + Sync {
    fn apply_chaos(&self, action: L1ChaosAction) -> Response<L1ChaosOutcome>;
    fn query_rpc(&self) -> Response<L1RpcView>;
    fn observe_canonical_tip(&self) -> Response<CanonicalTipSnapshot>;
    fn submit_commit(&self, commit: L2BatchCommit, max_fee_gwei: u64) -> Response<CommitTxOutcome>;
    fn ground_truth(&self) -> Response<L1GroundTruth>;
    fn shutdown(&self) -> Response<()>;
}

/// Shared concurrent operational history recorder attached directly to `ChaosL1Actor`'s
/// request boundary so ZERO `MineBlock`, `Reorg`, or `SubmitCommit` calls can ever escape
/// the Porcupine linearizability history, and overlapping concurrent invocations capture
/// true `[call_ts, ret_ts]` intervals!
#[derive(Debug, Clone, Default)]
pub struct HistoryRecorder {
    clock: Arc<AtomicU64>,
    ops: Arc<Mutex<Vec<Operation<L2LedgerInput, L2LedgerOutput>>>>,
}

impl HistoryRecorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_ts(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::SeqCst)
    }

    pub fn record(
        &self,
        client: usize,
        input: L2LedgerInput,
        call_ts: u64,
        output: L2LedgerOutput,
        ret_ts: u64,
    ) {
        if let Ok(mut guard) = self.ops.lock() {
            guard.push(Operation::complete(client, input, call_ts, output, ret_ts));
        }
    }

    pub fn snapshot(&self) -> Vec<Operation<L2LedgerInput, L2LedgerOutput>> {
        self.ops.lock().map_or_else(|_| Vec::new(), |g| g.clone())
    }
}

/// Simulated L1 actor with reorgs, mempool drops, gas spikes, and stale RPC snapshots.
pub struct ChaosL1Actor {
    chain: Vec<SimL1Block>,
    stale_snapshot: Vec<SimL1Block>,
    pending_commits: Vec<L2BatchCommit>,
    next_deposit_id: u64,
    next_rpc_view_id: u64,
    recorded_rpc_views: BTreeMap<u64, RecordedRpcView>,
    drop_next_tx: bool,
    stale_rpc_active: bool,
    total_reorgs: u64,
    total_gas_spikes: u64,
    total_dropped_txs: u64,
    total_stale_rpc_reads: u64,
    all_commit_submissions: Vec<L2BatchCommit>,
    duplicate_commit_attempts: Vec<u64>,
}

impl ChaosL1Actor {
    pub fn new(seed: u64) -> Self {
        let genesis = SimL1Block {
            number: 0,
            hash: derive_l1_hash(0, H256::zero(), seed),
            parent_hash: H256::zero(),
            base_fee_gwei: 20,
            deposits: Vec::new(),
            committed_batches: Vec::new(),
        };
        let chain = vec![genesis];
        let stale_snapshot = chain.clone();
        Self {
            chain,
            stale_snapshot,
            pending_commits: Vec::new(),
            next_deposit_id: 1,
            next_rpc_view_id: 1,
            recorded_rpc_views: BTreeMap::new(),
            drop_next_tx: false,
            stale_rpc_active: false,
            total_reorgs: 0,
            total_gas_spikes: 0,
            total_dropped_txs: 0,
            total_stale_rpc_reads: 0,
            all_commit_submissions: Vec::new(),
            duplicate_commit_attempts: Vec::new(),
        }
    }

    fn canonical_committed_batch_numbers(&self) -> BTreeSet<u64> {
        let mut set = BTreeSet::new();
        for blk in &self.chain {
            for c in &blk.committed_batches {
                set.insert(c.batch_number);
            }
        }
        set
    }

    fn canonical_sender_nonce(&self) -> u64 {
        self.chain
            .iter()
            .map(|blk| blk.committed_batches.len() as u64)
            .sum()
    }

    fn canonical_committed_tip(&self) -> u64 {
        self.canonical_committed_batch_numbers()
            .into_iter()
            .next_back()
            .unwrap_or(0)
    }
}

fn derive_l1_hash(number: u64, parent: H256, salt: u64) -> H256 {
    let mut buf = [0u8; 48];
    buf[..8].copy_from_slice(&number.to_be_bytes());
    buf[8..40].copy_from_slice(parent.as_bytes());
    buf[40..48].copy_from_slice(&salt.to_be_bytes());
    ethrex_common::utils::keccak(buf)
}

#[actor(protocol = ChaosL1Protocol)]
impl ChaosL1Actor {
    #[request_handler]
    async fn handle_apply_chaos(
        &mut self,
        msg: chaos_l1_protocol::ApplyChaos,
        _ctx: &Context<Self>,
    ) -> L1ChaosOutcome {
        let mut included_batches = Vec::new();
        let mut reorged = false;
        match msg.action {
            L1ChaosAction::MineBlock {
                base_fee_gwei,
                new_deposits,
            } => {
                if !self.stale_rpc_active {
                    self.stale_snapshot = self.chain.clone();
                }
                let parent = self.chain.last().cloned().unwrap_or_else(|| SimL1Block {
                    number: 0,
                    hash: H256::zero(),
                    parent_hash: H256::zero(),
                    base_fee_gwei: 20,
                    deposits: Vec::new(),
                    committed_batches: Vec::new(),
                });
                let next_num = parent.number + 1;
                let mut deposits = Vec::with_capacity(new_deposits.len());
                for (amount_wei, salt) in new_deposits {
                    let id = self.next_deposit_id;
                    self.next_deposit_id += 1;
                    deposits.push(L1Deposit {
                        deposit_id: id,
                        l1_block: next_num,
                        amount_wei,
                        salt,
                    });
                }

                let mut included = Vec::new();
                if base_fee_gwei <= L2_COMMITTER_MAX_FEE_GWEI {
                    let mut tip = self.canonical_committed_tip();
                    let mut next_nonce = self.canonical_sender_nonce();
                    let pending = std::mem::take(&mut self.pending_commits);
                    for c in pending {
                        if c.tx_nonce == next_nonce && c.batch_number == tip + 1 {
                            included_batches.push((c.batch_number, c.tx_nonce));
                            included.push(c);
                            tip += 1;
                            next_nonce += 1;
                        }
                    }
                }

                let hash = derive_l1_hash(next_num, parent.hash, base_fee_gwei ^ (next_num << 8));
                self.chain.push(SimL1Block {
                    number: next_num,
                    hash,
                    parent_hash: parent.hash,
                    base_fee_gwei,
                    deposits,
                    committed_batches: included,
                });
            }
            L1ChaosAction::Reorg {
                depth,
                allow_beyond_confirmation,
                fork_salt,
            } => {
                let max_rewind = self.chain.len().saturating_sub(1) as u64;
                let actual_depth = if allow_beyond_confirmation {
                    depth.min(max_rewind)
                } else {
                    depth.min(max_rewind).min(L1_CONFIRMATION_DEPTH)
                };
                if actual_depth > 0 {
                    let new_len = self.chain.len() - actual_depth as usize;
                    self.chain.truncate(new_len);
                    self.pending_commits.clear();
                    for step in 0..=actual_depth {
                        let parent = self.chain.last().cloned().unwrap_or_else(|| SimL1Block {
                            number: 0,
                            hash: H256::zero(),
                            parent_hash: H256::zero(),
                            base_fee_gwei: 20,
                            deposits: Vec::new(),
                            committed_batches: Vec::new(),
                        });
                        let next_num = parent.number + 1;
                        let hash = derive_l1_hash(
                            next_num,
                            parent.hash,
                            fork_salt.wrapping_add(step).wrapping_mul(0x9e37_79b9),
                        );
                        self.chain.push(SimL1Block {
                            number: next_num,
                            hash,
                            parent_hash: parent.hash,
                            base_fee_gwei: 25,
                            deposits: Vec::new(),
                            committed_batches: Vec::new(),
                        });
                    }
                    self.total_reorgs += 1;
                    reorged = true;
                }
            }
            L1ChaosAction::SetDropNextTx(drop) => {
                self.drop_next_tx = drop;
            }
            L1ChaosAction::SetStaleRpc(stale) => {
                self.stale_rpc_active = stale;
            }
        }
        let remaining_committed_tip = self.canonical_committed_tip();
        L1ChaosOutcome {
            new_head: self.chain.last().map_or(0, |b| b.number),
            included_batches,
            reorged,
            remaining_committed_tip,
        }
    }

    #[request_handler]
    async fn handle_query_rpc(
        &mut self,
        _msg: chaos_l1_protocol::QueryRpc,
        _ctx: &Context<Self>,
    ) -> L1RpcView {
        let view_id = self.next_rpc_view_id;
        self.next_rpc_view_id += 1;
        let blocks = if self.stale_rpc_active && !self.stale_snapshot.is_empty() {
            self.total_stale_rpc_reads += 1;
            self.stale_snapshot.clone()
        } else {
            self.chain.clone()
        };
        let head = blocks.last().map_or(0, |b| b.number);
        let fee = blocks.last().map_or(20, |b| b.base_fee_gwei);
        let committed_tip = blocks
            .iter()
            .flat_map(|b| b.committed_batches.iter().map(|c| c.batch_number))
            .max()
            .unwrap_or(0);
        self.recorded_rpc_views.insert(
            view_id,
            RecordedRpcView {
                observed_head: head,
                committed_tip,
            },
        );
        L1RpcView {
            view_id,
            observed_head: head,
            base_fee_gwei: fee,
            canonical_blocks: blocks,
        }
    }

    #[request_handler]
    async fn handle_observe_canonical_tip(
        &mut self,
        _msg: chaos_l1_protocol::ObserveCanonicalTip,
        _ctx: &Context<Self>,
    ) -> CanonicalTipSnapshot {
        CanonicalTipSnapshot {
            height: self.chain.last().map_or(0, |b| b.number),
            on_chain_tip: self.canonical_committed_tip(),
        }
    }

    #[request_handler]
    async fn handle_submit_commit(
        &mut self,
        msg: chaos_l1_protocol::SubmitCommit,
        _ctx: &Context<Self>,
    ) -> CommitTxOutcome {
        let batch_num = msg.commit.batch_number;
        let tx_nonce = msg.commit.tx_nonce;
        let current_fee = self.chain.last().map_or(20, |b| b.base_fee_gwei);
        if current_fee > msg.max_fee_gwei {
            self.total_gas_spikes += 1;
            CommitTxOutcome::DeferredGasSpike {
                current_base_fee_gwei: current_fee,
            }
        } else if self.drop_next_tx {
            self.drop_next_tx = false;
            self.total_dropped_txs += 1;
            CommitTxOutcome::DroppedByMempool
        } else {
            self.all_commit_submissions.push(msg.commit.clone());
            // Real Ethereum sender-account nonce rules (independent of batch payload):
            // - `tx_nonce < canonical_sender_nonce`: `nonce too low` (`StaleNonceAlreadyMined`)
            // - `tx_nonce > canonical_sender_nonce`: non-executable future nonce (`NonceGapTooHigh`)
            // - `tx_nonce == canonical_sender_nonce`: executable -> check L1 `OnChainProposer`!
            let expected_nonce = self.canonical_sender_nonce();
            if tx_nonce < expected_nonce {
                CommitTxOutcome::StaleNonceAlreadyMined {
                    batch_number: batch_num,
                    tx_nonce,
                }
            } else if tx_nonce > expected_nonce {
                CommitTxOutcome::NonceGapTooHigh {
                    expected: expected_nonce,
                    got: tx_nonce,
                }
            } else if self
                .canonical_committed_batch_numbers()
                .contains(&batch_num)
            {
                // Exact executable sender nonce trying to re-commit an already-committed batch!
                self.duplicate_commit_attempts.push(batch_num);
                CommitTxOutcome::DuplicateBatchRejected {
                    batch_number: batch_num,
                }
            } else if batch_num != self.canonical_committed_tip() + 1 {
                // Real `OnChainProposer` contiguity revert (`require(batch == tip + 1)`):
                CommitTxOutcome::RevertedNonContiguous {
                    expected: self.canonical_committed_tip() + 1,
                    got: batch_num,
                }
            } else {
                // Ethereum same-nonce RBF replacement in mempool:
                if let Some(slot) = self
                    .pending_commits
                    .iter_mut()
                    .find(|c| c.tx_nonce == tx_nonce)
                {
                    *slot = msg.commit;
                } else {
                    self.pending_commits.push(msg.commit);
                }
                CommitTxOutcome::AcceptedToMempool
            }
        }
    }

    #[request_handler]
    async fn handle_ground_truth(
        &mut self,
        _msg: chaos_l1_protocol::GroundTruth,
        _ctx: &Context<Self>,
    ) -> L1GroundTruth {
        L1GroundTruth {
            head_number: self.chain.last().map_or(0, |b| b.number),
            canonical_blocks: self.chain.clone(),
            total_reorgs: self.total_reorgs,
            total_gas_spikes: self.total_gas_spikes,
            total_dropped_txs: self.total_dropped_txs,
            total_stale_rpc_reads: self.total_stale_rpc_reads,
            all_commit_submissions: self.all_commit_submissions.clone(),
            duplicate_commit_attempts: self.duplicate_commit_attempts.clone(),
            recorded_rpc_views: self.recorded_rpc_views.clone(),
        }
    }

    #[request_handler]
    async fn handle_shutdown(&mut self, _msg: chaos_l1_protocol::Shutdown, ctx: &Context<Self>) {
        ctx.stop();
    }
}

/// Snapshot of `L1WatcherActor` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatcherSnapshot {
    pub last_confirmed_l1_block: u64,
    pub consumed_deposit_ids: Vec<u64>,
}

/// Result of `L1WatcherActor::poll_l1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherPollResult {
    Deposits(Vec<L1Deposit>),
    /// Declared safety halt when an L1 reorg exceeds `L1_CONFIRMATION_DEPTH` and
    /// replaces an already-confirmed L1 block hash!
    FinalityReorgDetected {
        l1_block: u64,
        expected_hash: H256,
        observed_hash: H256,
    },
    RpcError(String),
}

#[protocol]
pub trait L1WatcherProtocol: Send + Sync {
    fn poll_l1(&self) -> Response<WatcherPollResult>;
    fn snapshot(&self) -> Response<WatcherSnapshot>;
    fn shutdown(&self) -> Response<()>;
}

/// L2 `L1Watcher` actor: polls `ChaosL1Actor`, checks confirmed block-hash finality
/// continuity, tolerates stale RPC views and shallow L1 reorgs, and yields confirmed
/// deposits in exact canonical order without skips or duplicates.
pub struct L1WatcherActor {
    l1: ActorRef<ChaosL1Actor>,
    last_confirmed_block: u64,
    confirmed_block_hashes: BTreeMap<u64, H256>,
    seen_deposit_ids: BTreeSet<u64>,
    consumed_order: Vec<u64>,
}

impl L1WatcherActor {
    pub fn new(l1: ActorRef<ChaosL1Actor>) -> Self {
        Self {
            l1,
            last_confirmed_block: 0,
            confirmed_block_hashes: BTreeMap::new(),
            seen_deposit_ids: BTreeSet::new(),
            consumed_order: Vec::new(),
        }
    }
}

#[actor(protocol = L1WatcherProtocol)]
impl L1WatcherActor {
    #[request_handler]
    async fn handle_poll_l1(
        &mut self,
        _msg: l1_watcher_protocol::PollL1,
        _ctx: &Context<Self>,
    ) -> WatcherPollResult {
        let view = match self.l1.query_rpc().await {
            Ok(v) => v,
            Err(e) => return WatcherPollResult::RpcError(format!("watcher query_rpc: {e}")),
        };
        let confirmed_tip = view.observed_head.saturating_sub(L1_CONFIRMATION_DEPTH);
        // Check finality continuity on every already-confirmed L1 block that the observed
        // RPC view itself considers confirmed (ignoring the unconfirmed tail of a lagging
        // stale RPC view, while catching any real depth > K finality-breaking L1 reorg!).
        for (&height, &expected_hash) in &self.confirmed_block_hashes {
            if height <= confirmed_tip
                && let Some(blk) = view.canonical_blocks.get(height as usize)
                && blk.hash != expected_hash
            {
                return WatcherPollResult::FinalityReorgDetected {
                    l1_block: height,
                    expected_hash,
                    observed_hash: blk.hash,
                };
            }
        }
        if confirmed_tip <= self.last_confirmed_block {
            return WatcherPollResult::Deposits(Vec::new());
        }
        let mut newly_confirmed = Vec::new();
        for blk in &view.canonical_blocks {
            if blk.number > self.last_confirmed_block && blk.number <= confirmed_tip {
                self.confirmed_block_hashes.insert(blk.number, blk.hash);
                for dep in &blk.deposits {
                    if self.seen_deposit_ids.insert(dep.deposit_id) {
                        self.consumed_order.push(dep.deposit_id);
                        newly_confirmed.push(dep.clone());
                    }
                }
            }
        }
        self.last_confirmed_block = confirmed_tip;
        WatcherPollResult::Deposits(newly_confirmed)
    }

    #[request_handler]
    async fn handle_snapshot(
        &mut self,
        _msg: l1_watcher_protocol::Snapshot,
        _ctx: &Context<Self>,
    ) -> WatcherSnapshot {
        WatcherSnapshot {
            last_confirmed_l1_block: self.last_confirmed_block,
            consumed_deposit_ids: self.consumed_order.clone(),
        }
    }

    #[request_handler]
    async fn handle_shutdown(&mut self, _msg: l1_watcher_protocol::Shutdown, ctx: &Context<Self>) {
        ctx.stop();
    }
}

/// Snapshot of `L1CommitterActor` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitterSnapshot {
    pub genesis_l2_root: H256,
    pub l2_state_root: H256,
    pub highest_sealed_batch: u64,
    pub last_l1_head_number: u64,
    pub sealed_batches: BTreeMap<u64, L2BatchCommit>,
    pub pending_deposits: usize,
}

/// Result returned by `L1CommitterActor::tick_commit`, carrying the authoritative `rpc_view_id`
/// issued by `ChaosL1Actor::query_rpc` so the independent driver oracle can verify seal timing!
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitTickResult {
    pub rpc_view_id: u64,
    pub outcome: Option<(u64, CommitTxOutcome)>,
}

#[protocol]
pub trait L1CommitterProtocol: Send + Sync {
    fn ingest_deposits(&self, deposits: Vec<L1Deposit>) -> Response<usize>;
    fn tick_commit(
        &self,
        l2_tx_salt: u64,
        allow_seal_empty: bool,
    ) -> Response<Result<CommitTickResult, String>>;
    fn snapshot(&self) -> Response<CommitterSnapshot>;
    fn shutdown(&self) -> Response<()>;
}

/// Optional fault-injection knobs for `L1CommitterActor` (planted bugs & watchdog test).
#[derive(Debug, Clone, Copy, Default)]
pub struct CommitterFaultConfig {
    /// Planted bug #5: upon detecting an ACTUAL L1 reorg (ancestry branch replacement, NOT
    /// ordinary head extension!), re-submits an already-committed canonical batch!
    pub planted_double_commit_on_reorg: bool,
    /// Watchdog sensitivity test: deliberately wedges on tick 3 by sleeping past
    /// `ACTOR_PROGRESS_DEADLINE` (caught immediately under `--cfg spawned_sim` virtual time!).
    pub planted_stall_actor: bool,
}

/// L2 `L1Committer` actor: seals L2 batches, reconciles canonical L1 state across reorgs,
/// assigns deterministic per-batch L1 sender nonces for safe replacement-by-fee retries,
/// and commits uncommitted batches without ever double-committing an on-chain batch.
pub struct L1CommitterActor {
    l1: ActorRef<ChaosL1Actor>,
    recorder: HistoryRecorder,
    genesis_l2_root: H256,
    l2_state_root: H256,
    highest_sealed_batch: u64,
    sealed_batches: BTreeMap<u64, L2BatchCommit>,
    pending_deposits: Vec<L1Deposit>,
    in_flight_batch: Option<(u64, u64)>,
    last_l1_head_number: u64,
    last_l1_head_hash: H256,
    ticks: u64,
    faults: CommitterFaultConfig,
}

impl L1CommitterActor {
    pub fn new(
        l1: ActorRef<ChaosL1Actor>,
        recorder: HistoryRecorder,
        seed: u64,
        faults: CommitterFaultConfig,
    ) -> Self {
        let mut init_bytes = [0u8; 32];
        init_bytes[..8].copy_from_slice(&seed.to_be_bytes());
        let genesis_l2_root = ethrex_common::utils::keccak(init_bytes);
        Self {
            l1,
            recorder,
            genesis_l2_root,
            l2_state_root: genesis_l2_root,
            highest_sealed_batch: 0,
            sealed_batches: BTreeMap::new(),
            pending_deposits: Vec::new(),
            in_flight_batch: None,
            last_l1_head_number: 0,
            last_l1_head_hash: H256::zero(),
            ticks: 0,
            faults,
        }
    }
}

fn derive_l2_root(prev: H256, batch_number: u64, deposits: &[u64], salt: u64) -> H256 {
    let mut buf = Vec::with_capacity(48 + deposits.len() * 8);
    buf.extend_from_slice(prev.as_bytes());
    buf.extend_from_slice(&batch_number.to_be_bytes());
    buf.extend_from_slice(&salt.to_be_bytes());
    for d in deposits {
        buf.extend_from_slice(&d.to_be_bytes());
    }
    ethrex_common::utils::keccak(buf)
}

#[actor(protocol = L1CommitterProtocol)]
impl L1CommitterActor {
    #[request_handler]
    async fn handle_ingest_deposits(
        &mut self,
        msg: l1_committer_protocol::IngestDeposits,
        _ctx: &Context<Self>,
    ) -> usize {
        self.pending_deposits.extend(msg.deposits);
        self.pending_deposits.len()
    }

    #[request_handler]
    async fn handle_tick_commit(
        &mut self,
        msg: l1_committer_protocol::TickCommit,
        _ctx: &Context<Self>,
    ) -> Result<CommitTickResult, String> {
        self.ticks += 1;
        if self.faults.planted_stall_actor && self.ticks >= 3 {
            // Deliberately wedge longer than ACTOR_PROGRESS_DEADLINE so the virtual-time
            // watchdog proves it catches stalled actors!
            spawned_rt::tasks::sleep(ACTOR_PROGRESS_DEADLINE + Duration::from_secs(3)).await;
        }

        let view = self
            .l1
            .query_rpc()
            .await
            .map_err(|e| format!("committer query_rpc: {e}"))?;
        let rpc_view_id = view.view_id;

        let mut committed_on_l1: BTreeSet<u64> = BTreeSet::new();
        for blk in &view.canonical_blocks {
            for c in &blk.committed_batches {
                committed_on_l1.insert(c.batch_number);
            }
        }
        let current_head_hash = view
            .canonical_blocks
            .last()
            .map_or(H256::zero(), |b| b.hash);

        // Stale-RPC monotonicity guard: never treat a lagging RPC height as a reorg!
        if view.observed_head < self.last_l1_head_number {
            return Ok(CommitTickResult {
                rpc_view_id,
                outcome: None,
            });
        }

        // Detect an ACTUAL L1 reorg via real block-hash ancestry: did the previously
        // observed L1 block at `last_l1_head_number` get replaced by a different hash?
        let is_actual_reorg = self.last_l1_head_number > 0
            && view
                .canonical_blocks
                .get(self.last_l1_head_number as usize)
                .is_none_or(|b| b.hash != self.last_l1_head_hash);

        self.last_l1_head_number = view.observed_head;
        self.last_l1_head_hash = current_head_hash;

        if let Some((inflight, _submitted_head)) = self.in_flight_batch
            && committed_on_l1.contains(&inflight)
        {
            self.in_flight_batch = None;
        }

        // Planted bug #5 (`L2DoubleCommitOnL1Reorg`): triggers STRICTLY on an ACTUAL L1
        // branch replacement (`is_actual_reorg == true`, NEVER on ordinary head extension!)
        // when a surviving prior batch is still committed on canonical L1, submitting it under
        // the EXACT next executable canonical L1 sender nonce (`committed_on_l1.len() as u64`)
        // so it passes Ethereum nonce checks and hits the L1 contract duplicate guard!
        if self.faults.planted_double_commit_on_reorg
            && is_actual_reorg
            && let Some(&already_committed_batch) = committed_on_l1.iter().next_back()
            && let Some(mut existing) = self.sealed_batches.get(&already_committed_batch).cloned()
        {
            let next_exec_nonce = committed_on_l1.len() as u64;
            existing.tx_nonce = next_exec_nonce;
            let call_ts = self.recorder.next_ts();
            rpc_flight_yield().await;
            let outcome = self
                .l1
                .submit_commit(existing, L2_COMMITTER_MAX_FEE_GWEI)
                .await
                .map_err(|e| format!("planted submit_commit: {e}"))?;
            let ret_ts = self.recorder.next_ts();
            self.recorder.record(
                0,
                L2LedgerInput::SubmitCommit {
                    batch: already_committed_batch,
                    nonce: next_exec_nonce,
                },
                call_ts,
                map_commit_tx_outcome(&outcome),
                ret_ts,
            );
            return Ok(CommitTickResult {
                rpc_view_id,
                outcome: Some((already_committed_batch, outcome)),
            });
        }

        let l1_tip_batch = committed_on_l1.iter().next_back().copied().unwrap_or(0);
        let should_seal =
            !self.pending_deposits.is_empty() || (msg.allow_seal_empty && msg.l2_tx_salt % 2 == 0);
        if should_seal && self.highest_sealed_batch < l1_tip_batch + 2 {
            let batch_number = self.highest_sealed_batch + 1;
            // Deterministic 0-indexed Ethereum sender nonce for contiguous batch `batch_number`.
            let tx_nonce = batch_number - 1;
            let deposit_ids: Vec<u64> = self
                .pending_deposits
                .drain(..)
                .map(|d| d.deposit_id)
                .collect();
            let new_state_root = derive_l2_root(
                self.l2_state_root,
                batch_number,
                &deposit_ids,
                msg.l2_tx_salt,
            );
            let commit = L2BatchCommit {
                batch_number,
                prev_state_root: self.l2_state_root,
                new_state_root,
                tx_salt: msg.l2_tx_salt,
                included_deposit_ids: deposit_ids,
                tx_nonce,
            };
            self.l2_state_root = new_state_root;
            self.highest_sealed_batch = batch_number;
            self.sealed_batches.insert(batch_number, commit);
        }

        let Some(next_uncommitted) =
            (1..=self.highest_sealed_batch).find(|b| !committed_on_l1.contains(b))
        else {
            return Ok(CommitTickResult {
                rpc_view_id,
                outcome: None,
            });
        };

        let Some(commit) = self.sealed_batches.get(&next_uncommitted).cloned() else {
            return Ok(CommitTickResult {
                rpc_view_id,
                outcome: None,
            });
        };
        let commit_nonce = commit.tx_nonce;
        // Avoid duplicate resubmit while an accepted tx is still pending for the current
        // block, while guaranteeing liveness: resubmit immediately on an actual L1 reorg OR
        // once L1 has advanced >= 2 blocks past submission without including the batch
        // (reusing the EXACT same `tx_nonce` for safe Ethereum replacement-by-fee!).
        if let Some((inflight, submitted_head)) = self.in_flight_batch
            && inflight == next_uncommitted
            && !is_actual_reorg
            && view.observed_head < submitted_head.saturating_add(2)
        {
            return Ok(CommitTickResult {
                rpc_view_id,
                outcome: None,
            });
        }

        let call_ts = self.recorder.next_ts();
        rpc_flight_yield().await;
        let outcome = self
            .l1
            .submit_commit(commit, L2_COMMITTER_MAX_FEE_GWEI)
            .await
            .map_err(|e| format!("committer submit_commit: {e}"))?;
        let ret_ts = self.recorder.next_ts();
        self.recorder.record(
            0,
            L2LedgerInput::SubmitCommit {
                batch: next_uncommitted,
                nonce: commit_nonce,
            },
            call_ts,
            map_commit_tx_outcome(&outcome),
            ret_ts,
        );

        match outcome {
            CommitTxOutcome::AcceptedToMempool => {
                self.in_flight_batch = Some((next_uncommitted, view.observed_head));
            }
            CommitTxOutcome::DroppedByMempool
            | CommitTxOutcome::DeferredGasSpike { .. }
            | CommitTxOutcome::StaleNonceAlreadyMined { .. }
            | CommitTxOutcome::NonceGapTooHigh { .. }
            | CommitTxOutcome::RevertedNonContiguous { .. }
            | CommitTxOutcome::DuplicateBatchRejected { .. } => {
                self.in_flight_batch = None;
            }
        }
        Ok(CommitTickResult {
            rpc_view_id,
            outcome: Some((next_uncommitted, outcome)),
        })
    }

    #[request_handler]
    async fn handle_snapshot(
        &mut self,
        _msg: l1_committer_protocol::Snapshot,
        _ctx: &Context<Self>,
    ) -> CommitterSnapshot {
        CommitterSnapshot {
            genesis_l2_root: self.genesis_l2_root,
            l2_state_root: self.l2_state_root,
            highest_sealed_batch: self.highest_sealed_batch,
            last_l1_head_number: self.last_l1_head_number,
            sealed_batches: self.sealed_batches.clone(),
            pending_deposits: self.pending_deposits.len(),
        }
    }

    #[request_handler]
    async fn handle_shutdown(
        &mut self,
        _msg: l1_committer_protocol::Shutdown,
        ctx: &Context<Self>,
    ) {
        ctx.stop();
    }
}

/// Sequential specification of the L2 batch-commitment + L1 inclusion/reorg ledger
/// checked via `spawned_test::linearizability::check` over UNFILTERED actor histories!
#[derive(Debug, Clone)]
pub struct L2LedgerModel;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct L2LedgerState {
    /// Committed `(batch_number, tx_nonce)` pairs per canonical L1 block after genesis (`height 1..=N`).
    pub block_batches: Vec<Vec<(u64, u64)>>,
    /// Canonical Ethereum sender account nonce (0-indexed; increments by 1 per mined tx and
    /// restores to surviving canonical tx count on L1 reorg!).
    pub sender_nonce: u64,
    /// Highest committed batch number currently on canonical L1.
    pub on_chain_tip: u64,
    /// High-water mark of `on_chain_tip` ever committed on L1 (bounds legal concurrent
    /// post-reorg `NonceGapTooHigh`/`RevertedNonContiguous` races while rejecting skipped batches!).
    pub max_observed_on_chain_tip: u64,
    /// Pending uncommitted `(batch_number, tx_nonce)` pairs accepted into the L1 mempool.
    pub pending_mempool: Vec<(u64, u64)>,
}

fn map_commit_tx_outcome(outcome: &CommitTxOutcome) -> L2LedgerOutput {
    match outcome {
        CommitTxOutcome::AcceptedToMempool => L2LedgerOutput::AcceptedToMempool,
        CommitTxOutcome::DroppedByMempool | CommitTxOutcome::DeferredGasSpike { .. } => {
            L2LedgerOutput::TransientRetry
        }
        CommitTxOutcome::StaleNonceAlreadyMined { .. } => L2LedgerOutput::StaleNonceAlreadyMined,
        CommitTxOutcome::NonceGapTooHigh { .. } => L2LedgerOutput::NonceGapTooHigh,
        CommitTxOutcome::RevertedNonContiguous { .. } => L2LedgerOutput::RevertedNonContiguous,
        CommitTxOutcome::DuplicateBatchRejected { .. } => L2LedgerOutput::DuplicateRejected,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum L2LedgerInput {
    /// Committer submits batch `batch` with L1 sender account `nonce`.
    SubmitCommit { batch: u64, nonce: u64 },
    /// Mined L1 block (may include zero or more pending mempool batches).
    L1MineBlock,
    /// L1 reorg requesting rollback of `depth` unfinalized blocks (clamped to current height)
    /// and replacing them with `actual_depth + 1` empty competing-fork blocks.
    L1Reorg { depth: u64 },
    /// Independent concurrent observer reads canonical L1 height & committed batch tip.
    ObserveCanonicalTip,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum L2LedgerOutput {
    AcceptedToMempool,
    TransientRetry,
    StaleNonceAlreadyMined,
    NonceGapTooHigh,
    RevertedNonContiguous,
    DuplicateRejected,
    Mined {
        /// Actual `(batch_number, tx_nonce)` pairs mined in this L1 block.
        included: Vec<(u64, u64)>,
    },
    Reorged {
        reorged: bool,
        remaining_committed_tip: u64,
    },
    ObservedTip {
        height: u64,
        on_chain_tip: u64,
    },
}

impl Model for L2LedgerModel {
    type State = L2LedgerState;
    type Input = L2LedgerInput;
    type Output = L2LedgerOutput;

    fn init(&self) -> Self::State {
        L2LedgerState {
            block_batches: Vec::new(),
            sender_nonce: 0,
            on_chain_tip: 0,
            max_observed_on_chain_tip: 0,
            pending_mempool: Vec::new(),
        }
    }

    fn step(
        &self,
        state: &Self::State,
        input: &Self::Input,
        output: Option<&Self::Output>,
    ) -> Option<Self::State> {
        match (input, output) {
            (
                L2LedgerInput::SubmitCommit { batch, nonce },
                Some(L2LedgerOutput::AcceptedToMempool) | None,
            ) => {
                // Legal iff submitting with the EXACT canonical executable Ethereum sender nonce
                // (`nonce == state.sender_nonce`) AND exact next contiguous batch (`on_chain_tip + 1`).
                // Rejects both nonce reuse (`nonce < sender_nonce`) and nonce gaps (`nonce > sender_nonce`)!
                if *nonce != state.sender_nonce || *batch != state.on_chain_tip + 1 {
                    return None;
                }
                let mut next = state.clone();
                if let Some(slot) = next.pending_mempool.iter_mut().find(|(_, n)| *n == *nonce) {
                    *slot = (*batch, *nonce);
                } else {
                    next.pending_mempool.push((*batch, *nonce));
                }
                Some(next)
            }
            (
                L2LedgerInput::SubmitCommit { batch, nonce },
                Some(L2LedgerOutput::StaleNonceAlreadyMined),
            ) => {
                // Legal ONLY when `nonce < sender_nonce` AND `(*batch, *nonce)` is ALREADY mined
                // on canonical L1 (proving a concurrent `MineBlock` beat this same-nonce replacement).
                if *nonce >= state.sender_nonce {
                    return None;
                }
                let already_mined = state
                    .block_batches
                    .iter()
                    .any(|blk| blk.contains(&(*batch, *nonce)));
                if !already_mined {
                    return None;
                }
                Some(state.clone())
            }
            (
                L2LedgerInput::SubmitCommit { batch, nonce },
                Some(L2LedgerOutput::NonceGapTooHigh),
            ) => {
                // Legal ONLY when a concurrent L1 reorg rolled `sender_nonce` back below an
                // in-flight legitimately reachable commit (`nonce > sender_nonce &&
                // nonce <= max_observed_on_chain_tip && batch == nonce + 1`)!
                if *nonce <= state.sender_nonce
                    || *nonce > state.max_observed_on_chain_tip
                    || *batch != *nonce + 1
                {
                    return None;
                }
                Some(state.clone())
            }
            (
                L2LedgerInput::SubmitCommit { batch, nonce },
                Some(L2LedgerOutput::RevertedNonContiguous),
            ) => {
                if *nonce != state.sender_nonce
                    || *batch <= state.on_chain_tip + 1
                    || *batch > state.max_observed_on_chain_tip + 1
                {
                    return None;
                }
                Some(state.clone())
            }
            (
                L2LedgerInput::SubmitCommit { batch, nonce },
                Some(L2LedgerOutput::TransientRetry),
            ) => {
                // Transient gas-spike/mempool-drop never mutates mempool, sender_nonce, or tip,
                // and must ONLY occur for exact next `(on_chain_tip + 1, sender_nonce)`, a racing
                // already-mined same-nonce replacement, or a racing post-reorg reachable commit.
                let exact_next = *nonce == state.sender_nonce && *batch == state.on_chain_tip + 1;
                let racing_same_nonce = *nonce < state.sender_nonce
                    && state
                        .block_batches
                        .iter()
                        .any(|blk| blk.contains(&(*batch, *nonce)));
                let racing_post_reorg = *nonce > state.sender_nonce
                    && *nonce <= state.max_observed_on_chain_tip
                    && *batch == *nonce + 1;
                if !exact_next && !racing_same_nonce && !racing_post_reorg {
                    return None;
                }
                Some(state.clone())
            }
            (L2LedgerInput::SubmitCommit { .. }, Some(L2LedgerOutput::DuplicateRejected)) => {
                // Any duplicate commit reaching L1 under an executable sender nonce is strictly illegal!
                None
            }
            (L2LedgerInput::L1MineBlock, Some(L2LedgerOutput::Mined { included })) => {
                // Every included `(batch, nonce)` MUST match the exact mined pair accepted into
                // `pending_mempool`, advance `sender_nonce` monotonically, AND extend `on_chain_tip`
                // contiguously!
                let mut tip = state.on_chain_tip;
                let mut next_nonce = state.sender_nonce;
                let mut pending = state.pending_mempool.clone();
                let mut mined_pairs = Vec::with_capacity(included.len());
                for &(b, n) in included {
                    if b != tip + 1 || n != next_nonce {
                        return None;
                    }
                    let pos = pending.iter().position(|&(pb, pn)| pb == b && pn == n)?;
                    let pair = pending.remove(pos);
                    mined_pairs.push(pair);
                    tip = b;
                    next_nonce += 1;
                }
                let mut block_batches = state.block_batches.clone();
                block_batches.push(mined_pairs);
                Some(L2LedgerState {
                    block_batches,
                    sender_nonce: next_nonce,
                    on_chain_tip: tip,
                    max_observed_on_chain_tip: state.max_observed_on_chain_tip.max(tip),
                    pending_mempool: pending,
                })
            }
            (L2LedgerInput::L1MineBlock, None) => {
                let mut block_batches = state.block_batches.clone();
                block_batches.push(Vec::new());
                Some(L2LedgerState {
                    block_batches,
                    sender_nonce: state.sender_nonce,
                    on_chain_tip: state.on_chain_tip,
                    max_observed_on_chain_tip: state.max_observed_on_chain_tip,
                    pending_mempool: state.pending_mempool.clone(),
                })
            }
            (
                L2LedgerInput::L1Reorg { depth },
                Some(L2LedgerOutput::Reorged {
                    reorged,
                    remaining_committed_tip,
                }),
            ) => {
                let max_rewind = state.block_batches.len() as u64;
                if *depth > L1_CONFIRMATION_DEPTH && max_rewind > L1_CONFIRMATION_DEPTH {
                    return None;
                }
                let actual_depth = (*depth).min(max_rewind);
                if actual_depth == 0 {
                    if *reorged || *remaining_committed_tip != state.on_chain_tip {
                        return None;
                    }
                    return Some(state.clone());
                }
                if !*reorged {
                    return None;
                }
                let new_len = state.block_batches.len() - actual_depth as usize;
                let mut block_batches = state.block_batches[..new_len].to_vec();
                let expected_tip = block_batches
                    .iter()
                    .flat_map(|batches| batches.iter().map(|&(b, _)| b))
                    .max()
                    .unwrap_or(0);
                let restored_nonce: u64 = block_batches.iter().map(|blk| blk.len() as u64).sum();
                if *remaining_committed_tip != expected_tip {
                    return None;
                }
                // Competing fork adds `actual_depth + 1` empty blocks and evicts mempool.
                for _ in 0..=actual_depth {
                    block_batches.push(Vec::new());
                }
                Some(L2LedgerState {
                    block_batches,
                    sender_nonce: restored_nonce,
                    on_chain_tip: expected_tip,
                    max_observed_on_chain_tip: state.max_observed_on_chain_tip,
                    pending_mempool: Vec::new(),
                })
            }
            (L2LedgerInput::L1Reorg { depth }, None) => {
                let max_rewind = state.block_batches.len() as u64;
                if *depth > L1_CONFIRMATION_DEPTH && max_rewind > L1_CONFIRMATION_DEPTH {
                    return None;
                }
                let actual_depth = (*depth).min(max_rewind);
                if actual_depth == 0 {
                    return Some(state.clone());
                }
                let new_len = state.block_batches.len() - actual_depth as usize;
                let mut block_batches = state.block_batches[..new_len].to_vec();
                let expected_tip = block_batches
                    .iter()
                    .flat_map(|batches| batches.iter().map(|&(b, _)| b))
                    .max()
                    .unwrap_or(0);
                let restored_nonce: u64 = block_batches.iter().map(|blk| blk.len() as u64).sum();
                for _ in 0..=actual_depth {
                    block_batches.push(Vec::new());
                }
                Some(L2LedgerState {
                    block_batches,
                    sender_nonce: restored_nonce,
                    on_chain_tip: expected_tip,
                    max_observed_on_chain_tip: state.max_observed_on_chain_tip,
                    pending_mempool: Vec::new(),
                })
            }
            (
                L2LedgerInput::ObserveCanonicalTip,
                Some(L2LedgerOutput::ObservedTip {
                    height,
                    on_chain_tip,
                }),
            ) => {
                if *height != state.block_batches.len() as u64
                    || *on_chain_tip != state.on_chain_tip
                {
                    return None;
                }
                Some(state.clone())
            }
            (L2LedgerInput::ObserveCanonicalTip, None) => Some(state.clone()),
            _ => None,
        }
    }
}

/// Negative self-test proving [`L2LedgerModel`] + `spawned_test::linearizability::check`
/// rejects deliberately illegal histories (duplicate commit, skipped batch, silent double-commit,
/// unsolicited inclusion, inclusion after dropped tx, and excessive/finalized rollback).
pub fn verify_linearizability_model_rejects_illegal_histories() -> Result<(), String> {
    // 1. Duplicate commit rejected -> Illegal
    let dup_history = vec![
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 0 },
            0,
            L2LedgerOutput::AcceptedToMempool,
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined {
                included: vec![(1, 0)],
            },
            3,
        ),
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 1 },
            4,
            L2LedgerOutput::DuplicateRejected,
            5,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &dup_history).verdict() != Verdict::Illegal {
        return Err("L2LedgerModel failed to reject duplicate commit history".to_string());
    }

    // 2. Skipped batch (1 -> 3) -> Illegal
    let skip_history = vec![
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 0 },
            0,
            L2LedgerOutput::AcceptedToMempool,
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined {
                included: vec![(1, 0)],
            },
            3,
        ),
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 3, nonce: 1 },
            4,
            L2LedgerOutput::AcceptedToMempool,
            5,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &skip_history).verdict() != Verdict::Illegal {
        return Err("L2LedgerModel failed to reject skipped batch history".to_string());
    }

    // 3. Re-committing already-mined batch 1 as AcceptedToMempool without reorg -> Illegal
    let silent_dup_history = vec![
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 0 },
            0,
            L2LedgerOutput::AcceptedToMempool,
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined {
                included: vec![(1, 0)],
            },
            3,
        ),
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 1 },
            4,
            L2LedgerOutput::AcceptedToMempool,
            5,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &silent_dup_history).verdict() != Verdict::Illegal {
        return Err("L2LedgerModel failed to reject silent double-commit history".to_string());
    }

    // 4. Unsolicited inclusion (mined batch 1 without ever submitting it!) -> Illegal
    let unsolicited_history = vec![Operation::complete(
        1,
        L2LedgerInput::L1MineBlock,
        0,
        L2LedgerOutput::Mined {
            included: vec![(1, 0)],
        },
        1,
    )];
    if check_linearizability(&L2LedgerModel, &unsolicited_history).verdict() != Verdict::Illegal {
        return Err("L2LedgerModel failed to reject unsolicited L1 batch inclusion".to_string());
    }

    // 5. Inclusion after dropped tx (SubmitCommit -> TransientRetry, then Mined([(1, 0)])) -> Illegal
    let after_drop_history = vec![
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 0 },
            0,
            L2LedgerOutput::TransientRetry,
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined {
                included: vec![(1, 0)],
            },
            3,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &after_drop_history).verdict() != Verdict::Illegal {
        return Err(
            "L2LedgerModel failed to reject inclusion after dropped submission".to_string(),
        );
    }

    // 6. Excessive rollback: block 1 has batch 1, block 2 is empty; depth-1 reorg claims tip=0 -> Illegal
    let excessive_rollback_history = vec![
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 0 },
            0,
            L2LedgerOutput::AcceptedToMempool,
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined {
                included: vec![(1, 0)],
            },
            3,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            4,
            L2LedgerOutput::Mined { included: vec![] },
            5,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1Reorg { depth: 1 },
            6,
            L2LedgerOutput::Reorged {
                reorged: true,
                remaining_committed_tip: 0,
            },
            7,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &excessive_rollback_history).verdict()
        != Verdict::Illegal
    {
        return Err("L2LedgerModel failed to reject excessive rollback history".to_string());
    }

    // 7. Beyond-confirmation finality rollback (depth > L1_CONFIRMATION_DEPTH) -> Illegal
    let finality_rollback_history = vec![
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            0,
            L2LedgerOutput::Mined { included: vec![] },
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined { included: vec![] },
            3,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            4,
            L2LedgerOutput::Mined { included: vec![] },
            5,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1Reorg {
                depth: L1_CONFIRMATION_DEPTH + 1,
            },
            6,
            L2LedgerOutput::Reorged {
                reorged: true,
                remaining_committed_tip: 0,
            },
            7,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &finality_rollback_history).verdict()
        != Verdict::Illegal
    {
        return Err("L2LedgerModel failed to reject beyond-confirmation rollback".to_string());
    }

    // 8. Non-contiguous batch 99 transient retry at genesis -> Illegal
    let bogus_retry_history = vec![Operation::complete(
        0,
        L2LedgerInput::SubmitCommit {
            batch: 99,
            nonce: 98,
        },
        0,
        L2LedgerOutput::TransientRetry,
        1,
    )];
    if check_linearizability(&L2LedgerModel, &bogus_retry_history).verdict() != Verdict::Illegal {
        return Err(
            "L2LedgerModel failed to reject non-contiguous SubmitCommit(99) TransientRetry"
                .to_string(),
        );
    }

    // 9. Stale ObserveCanonicalTip after sequential MineBlock -> Illegal
    let stale_observer_history = vec![
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            0,
            L2LedgerOutput::Mined { included: vec![] },
            1,
        ),
        Operation::complete(
            2,
            L2LedgerInput::ObserveCanonicalTip,
            2,
            L2LedgerOutput::ObservedTip {
                height: 0,
                on_chain_tip: 0,
            },
            3,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &stale_observer_history).verdict() != Verdict::Illegal
    {
        return Err(
            "L2LedgerModel failed to reject stale ObserveCanonicalTip after sequential MineBlock"
                .to_string(),
        );
    }

    // 10. Bogus StaleNonceAlreadyMined for an unmined batch or mismatched nonce -> Illegal
    let bogus_stale_nonce_history = vec![
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 0 },
            0,
            L2LedgerOutput::AcceptedToMempool,
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined {
                included: vec![(1, 0)],
            },
            3,
        ),
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 1 },
            4,
            L2LedgerOutput::StaleNonceAlreadyMined,
            5,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &bogus_stale_nonce_history).verdict()
        != Verdict::Illegal
    {
        return Err(
            "L2LedgerModel failed to reject StaleNonceAlreadyMined with mismatched fresh nonce"
                .to_string(),
        );
    }

    // 11. Bogus RevertedNonContiguous for an unreachable skipped batch (batch 5 at genesis) -> Illegal
    let bogus_revert_history = vec![Operation::complete(
        0,
        L2LedgerInput::SubmitCommit { batch: 5, nonce: 0 },
        0,
        L2LedgerOutput::RevertedNonContiguous,
        1,
    )];
    if check_linearizability(&L2LedgerModel, &bogus_revert_history).verdict() != Verdict::Illegal {
        return Err(
            "L2LedgerModel failed to reject RevertedNonContiguous for unreachable skipped batch"
                .to_string(),
        );
    }

    // 12. Sender-nonce reuse across different batches (batch 1 nonce 0 -> Mine -> batch 2 nonce 0) -> Illegal!
    let nonce_reuse_history = vec![
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 0 },
            0,
            L2LedgerOutput::AcceptedToMempool,
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined {
                included: vec![(1, 0)],
            },
            3,
        ),
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 2, nonce: 0 },
            4,
            L2LedgerOutput::AcceptedToMempool,
            5,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            6,
            L2LedgerOutput::Mined {
                included: vec![(2, 0)],
            },
            7,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &nonce_reuse_history).verdict() != Verdict::Illegal {
        return Err(
            "L2LedgerModel failed to reject Ethereum sender-nonce reuse across batch 1 and batch 2"
                .to_string(),
        );
    }

    // 13. Non-executable future sender-nonce gap at genesis (nonce 5 while canonical sender_nonce == 0) -> Illegal!
    let nonce_gap_accepted_history = vec![Operation::complete(
        0,
        L2LedgerInput::SubmitCommit { batch: 1, nonce: 5 },
        0,
        L2LedgerOutput::AcceptedToMempool,
        1,
    )];
    if check_linearizability(&L2LedgerModel, &nonce_gap_accepted_history).verdict()
        != Verdict::Illegal
    {
        return Err("L2LedgerModel failed to reject future-nonce gap acceptance".to_string());
    }
    let nonce_gap_bogus_history = vec![Operation::complete(
        0,
        L2LedgerInput::SubmitCommit { batch: 6, nonce: 5 },
        0,
        L2LedgerOutput::NonceGapTooHigh,
        1,
    )];
    if check_linearizability(&L2LedgerModel, &nonce_gap_bogus_history).verdict() != Verdict::Illegal
    {
        return Err(
            "L2LedgerModel failed to reject NonceGapTooHigh for unreachable future nonce at genesis"
                .to_string(),
        );
    }

    // 14. Post-admission mined-nonce corruption (submitted (1, 0), mined as (1, 9)) -> Illegal!
    let corrupted_mined_nonce_history = vec![
        Operation::complete(
            0,
            L2LedgerInput::SubmitCommit { batch: 1, nonce: 0 },
            0,
            L2LedgerOutput::AcceptedToMempool,
            1,
        ),
        Operation::complete(
            1,
            L2LedgerInput::L1MineBlock,
            2,
            L2LedgerOutput::Mined {
                included: vec![(1, 9)],
            },
            3,
        ),
    ];
    if check_linearizability(&L2LedgerModel, &corrupted_mined_nonce_history).verdict()
        != Verdict::Illegal
    {
        return Err(
            "L2LedgerModel failed to reject post-admission mined-nonce corruption".to_string(),
        );
    }

    Ok(())
}

/// Summary metrics from running the L2 ↔ Chaos L1 actor simulation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct L2SimReport {
    pub steps_run: u64,
    pub confirmed_deposits_consumed: usize,
    pub canonical_batches_committed: usize,
    pub l1_reorgs: u64,
    pub l1_gas_spikes: u64,
    pub l1_dropped_txs: u64,
    pub l1_stale_rpc_reads: u64,
    pub watchdog_checks_passed: u64,
    pub linearizability_ops_checked: usize,
    /// Cross-client overlapping ledger operation pairs verified by Porcupine.
    pub overlapping_ledger_pairs: usize,
    /// Cross-client overlapping mutating pairs (`SubmitCommit` overlapping `L1MineBlock`/`L1Reorg`).
    pub overlapping_write_pairs: usize,
    /// Deterministic ordering-sensitive witness: exact sequence of canonical L1 heights
    /// returned by Client 2 (`ObserveCanonicalTip`) across every concurrent `step()`.
    /// Because every `MineBlock`/`Reorg` deterministically increments height by +1 (zero
    /// dependence on mempool/gas outcomes!), two fixed-seed runs with DIFFERENT
    /// `observer_heights` vectors mathematically prove the same observer read serialized on
    /// OPPOSITE sides of the same L1 producer mutation!
    pub observer_heights: Vec<u64>,
    /// Semantic digest covering final L2 state root, all committed batches (roots, salts,
    /// deposits), confirmed deposit stream, and complete linearizability history.
    pub state_digest: H256,
}

/// L2 invariant violation surfaced by the coupled VOPR or `--cfg spawned_sim` tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L2Violation {
    DoubleCommit { batch_number: u64 },
    SkippedDeposit { deposit_id: u64 },
    DuplicateDeposit { deposit_id: u64 },
    DepositBatchStreamMismatch { detail: String },
    StateRootChainBroken { batch_number: u64, detail: String },
    UnsettledWork { detail: String },
    NonContiguousBatches { expected: u64, found: u64 },
    LinearizabilityViolation { explanation: String },
    L1FinalityReorgDetected { l1_block: u64 },
    ActorWatchdogStall { actor: String, detail: String },
    ActorError(String),
}

impl std::fmt::Display for L2Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DoubleCommit { batch_number } => {
                write!(f, "L2 double-committed batch #{batch_number} on L1")
            }
            Self::SkippedDeposit { deposit_id } => {
                write!(f, "L2 skipped canonical confirmed L1 deposit #{deposit_id}")
            }
            Self::DuplicateDeposit { deposit_id } => {
                write!(f, "L2 consumed duplicate deposit #{deposit_id}")
            }
            Self::DepositBatchStreamMismatch { detail } => {
                write!(f, "L2 committed batch deposit stream mismatch: {detail}")
            }
            Self::StateRootChainBroken {
                batch_number,
                detail,
            } => write!(
                f,
                "L2 state-root chain broken at batch #{batch_number}: {detail}"
            ),
            Self::UnsettledWork { detail } => write!(f, "L2 unsettled work on settle: {detail}"),
            Self::NonContiguousBatches { expected, found } => write!(
                f,
                "L2 committed non-contiguous batch number (expected {expected}, found {found})"
            ),
            Self::LinearizabilityViolation { explanation } => {
                write!(f, "L2 linearizability check failed: {explanation}")
            }
            Self::L1FinalityReorgDetected { l1_block } => {
                write!(
                    f,
                    "L1 finality reorg replaced confirmed L1 block #{l1_block}"
                )
            }
            Self::ActorWatchdogStall { actor, detail } => {
                write!(
                    f,
                    "spawned actor watchdog detected stall in {actor}: {detail}"
                )
            }
            Self::ActorError(e) => write!(f, "L2 actor error: {e}"),
        }
    }
}

/// Models client-to-L1 RPC flight time so concurrent clients (`L1CommitterActor`,
/// L1 block producer, L1 observer) genuinely overlap in flight:
/// - Under `--cfg spawned_sim`: deterministic 1µs virtual-time sleep (zero wall-clock cost,
///   exact virtual-time arrival collision for PCT `d=3` and Bounded-DFS exploration!).
/// - Under standard single-threaded Tokio: deterministic cooperative `yield_now()` (zero OS
///   timer-wheel jitter so `ethrex-vopr --verify-determinism` stays 100% reproducible!).
async fn rpc_flight_yield() {
    #[cfg(spawned_sim)]
    {
        spawned_rt::tasks::sleep(Duration::from_micros(1)).await;
    }
    #[cfg(not(spawned_sim))]
    {
        tokio::task::yield_now().await;
    }
}

/// Helper running an actor RPC future under a virtual-time progress deadline
/// (`spawned_rt::tasks::timeout`) so any wedged actor is caught deterministically!
async fn with_progress_deadline<T, F>(actor_name: &str, fut: F) -> Result<T, L2Violation>
where
    F: std::future::Future<Output = T>,
{
    spawned_rt::tasks::timeout(ACTOR_PROGRESS_DEADLINE, fut)
        .await
        .map_err(|_| L2Violation::ActorWatchdogStall {
            actor: actor_name.to_string(),
            detail: format!("exceeded progress deadline of {ACTOR_PROGRESS_DEADLINE:?}"),
        })
}

/// Independent driver-owned expected L2 batch transition specification (NEVER shares
/// root-derivation code with `L1CommitterActor`!).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExpectedL2Batch {
    batch_number: u64,
    tx_nonce: u64,
    prev_state_root: H256,
    new_state_root: H256,
    tx_salt: u64,
    included_deposit_ids: Vec<u64>,
}

fn oracle_compute_genesis_root(seed: u64) -> H256 {
    let mut raw = [0u8; 32];
    raw[0..8].copy_from_slice(&seed.to_be_bytes());
    ethrex_common::utils::keccak(raw)
}

fn oracle_compute_batch_root(prev: H256, batch_number: u64, deposits: &[u64], salt: u64) -> H256 {
    let mut payload = Vec::with_capacity(32 + 8 + 8 + deposits.len() * 8);
    payload.extend_from_slice(prev.as_bytes());
    payload.extend_from_slice(&batch_number.to_be_bytes());
    payload.extend_from_slice(&salt.to_be_bytes());
    for &dep_id in deposits {
        payload.extend_from_slice(&dep_id.to_be_bytes());
    }
    ethrex_common::utils::keccak(&payload)
}

/// Live handle to the running `spawned 0.9.2` L2 sequencer + Chaos L1 actor triad.
pub struct L2ChaosCluster {
    l1: ActorRef<ChaosL1Actor>,
    watcher: ActorRef<L1WatcherActor>,
    committer: ActorRef<L1CommitterActor>,
    /// Shared Herlihy-Wing boundary recorder capturing client-side `[call_ts, ret_ts]` intervals
    /// across independent concurrent clients (`L1CommitterActor`, L1 producer, L1 observer).
    recorder: HistoryRecorder,
    /// Out-of-band `spawned 0.9.2` stall watchdog (detectors D1–D4, zero schedule perturbation!).
    watchdog: Watchdog,
    /// Independently computed driver-owned L2 genesis, monotonicity state & transition ledger!
    expected_genesis_l2_root: H256,
    oracle_l2_root: H256,
    oracle_highest_sealed: u64,
    oracle_last_l1_head_number: u64,
    oracle_pending_deposits: Vec<u64>,
    oracle_expected_batches: BTreeMap<u64, ExpectedL2Batch>,
    watchdog_checks_passed: u64,
    steps_run: u64,
}

async fn exec_l1_chaos_recorded(
    l1: &ActorRef<ChaosL1Actor>,
    recorder: &HistoryRecorder,
    action: L1ChaosAction,
) -> Result<L1ChaosOutcome, L2Violation> {
    let recorded_input = match &action {
        L1ChaosAction::MineBlock { .. } => Some(L2LedgerInput::L1MineBlock),
        L1ChaosAction::Reorg {
            depth,
            allow_beyond_confirmation: false,
            ..
        } => Some(L2LedgerInput::L1Reorg { depth: *depth }),
        _ => None,
    };
    let call_ts = recorder.next_ts();
    if recorded_input.is_some() {
        rpc_flight_yield().await;
    }
    let outcome = with_progress_deadline("ChaosL1Actor", l1.apply_chaos(action))
        .await?
        .map_err(|e| L2Violation::ActorError(format!("l1 chaos action: {e}")))?;
    let ret_ts = recorder.next_ts();
    if let Some(input) = recorded_input {
        let output = match input {
            L2LedgerInput::L1MineBlock => L2LedgerOutput::Mined {
                included: outcome.included_batches.clone(),
            },
            L2LedgerInput::L1Reorg { .. } => L2LedgerOutput::Reorged {
                reorged: outcome.reorged,
                remaining_committed_tip: outcome.remaining_committed_tip,
            },
            L2LedgerInput::SubmitCommit { .. } | L2LedgerInput::ObserveCanonicalTip => {
                unreachable!()
            }
        };
        recorder.record(1, input, call_ts, output, ret_ts);
    }
    Ok(outcome)
}

fn summarize_history_concurrency(
    history: &[Operation<L2LedgerInput, L2LedgerOutput>],
) -> (usize, usize, Vec<u64>) {
    let mut overlapping_pairs = 0usize;
    let mut overlapping_write_pairs = 0usize;
    for i in 0..history.len() {
        let a = &history[i];
        let a_ret = a.ret().unwrap_or(u64::MAX);
        let a_is_write = !matches!(a.input, L2LedgerInput::ObserveCanonicalTip);
        for b in &history[(i + 1)..] {
            let b_ret = b.ret().unwrap_or(u64::MAX);
            if a.client != b.client && a.call < b_ret && b.call < a_ret {
                overlapping_pairs += 1;
                let b_is_write = !matches!(b.input, L2LedgerInput::ObserveCanonicalTip);
                if a_is_write && b_is_write {
                    overlapping_write_pairs += 1;
                }
            }
        }
    }
    // Extract Client 2's sequential `ObserveCanonicalTip` height vector sorted by Client 2's
    // own sequential call order. Because every `MineBlock`/`Reorg` deterministically advances
    // L1 height by +1 regardless of mempool/gas nondeterminism, differing `observer_heights`
    // vectors across fixed-seed schedules mathematically prove opposite serialization orders!
    let mut obs_ops: Vec<&Operation<L2LedgerInput, L2LedgerOutput>> = history
        .iter()
        .filter(|op| op.client == 2 && matches!(op.input, L2LedgerInput::ObserveCanonicalTip))
        .collect();
    obs_ops.sort_by_key(|op| op.call);
    let observer_heights: Vec<u64> = obs_ops
        .into_iter()
        .filter_map(|op| match op.output() {
            Some(L2LedgerOutput::ObservedTip { height, .. }) => Some(*height),
            _ => None,
        })
        .collect();
    (overlapping_pairs, overlapping_write_pairs, observer_heights)
}

impl L2ChaosCluster {
    pub async fn start(seed: u64, faults: CommitterFaultConfig) -> Result<Self, L2Violation> {
        let recorder = HistoryRecorder::new();
        let l1 = ChaosL1Actor::new(seed)
            .start()
            .await
            .map_err(|e| L2Violation::ActorError(format!("start ChaosL1Actor: {e}")))?;
        let watcher = L1WatcherActor::new(l1.clone())
            .start()
            .await
            .map_err(|e| L2Violation::ActorError(format!("start L1WatcherActor: {e}")))?;
        let committer = L1CommitterActor::new(l1.clone(), recorder.clone(), seed, faults)
            .start()
            .await
            .map_err(|e| L2Violation::ActorError(format!("start L1CommitterActor: {e}")))?;

        let watchdog = Watchdog::manual(
            WatchdogConfig::new()
                .long_poll(Some(Duration::from_millis(500)))
                .long_turn(Some(ACTOR_PROGRESS_DEADLINE))
                .long_mailbox(Some((64, 16)))
                .starvation(Some(Duration::from_millis(500))),
        );

        let expected_genesis_l2_root = oracle_compute_genesis_root(seed);
        Ok(Self {
            l1,
            watcher,
            committer,
            recorder,
            watchdog,
            expected_genesis_l2_root,
            oracle_l2_root: expected_genesis_l2_root,
            oracle_highest_sealed: 0,
            oracle_last_l1_head_number: 0,
            oracle_pending_deposits: Vec::new(),
            oracle_expected_batches: BTreeMap::new(),
            watchdog_checks_passed: 0,
            steps_run: 0,
        })
    }

    /// Independently models `L1CommitterActor`'s stale-RPC monotonicity guard, seal
    /// eligibility (`!pending_deposits.is_empty() || (allow_seal_empty && salt % 2 == 0)`),
    /// and 2-batch outstanding limit (`highest_sealed < l1_tip_batch + 2`) using the
    /// authoritative `RecordedRpcView` stored by `ChaosL1Actor` for `rpc_view_id`!
    async fn reconcile_oracle_after_commit_tick(
        &mut self,
        tick_salt: u64,
        allow_seal_empty: bool,
        tick_res: &CommitTickResult,
    ) -> Result<(), L2Violation> {
        // Surface an immediate duplicate-commit violation before checking seal timing so
        // planted double-commit bugs always report `L2Violation::DoubleCommit`!
        if let Some((batch_number, CommitTxOutcome::DuplicateBatchRejected { .. })) =
            tick_res.outcome
        {
            return Err(L2Violation::DoubleCommit { batch_number });
        }

        let truth = with_progress_deadline("ChaosL1Actor", self.l1.ground_truth())
            .await?
            .map_err(|e| L2Violation::ActorError(format!("oracle sync ground_truth: {e}")))?;
        let Some(&recorded_view) = truth.recorded_rpc_views.get(&tick_res.rpc_view_id) else {
            return Err(L2Violation::ActorError(format!(
                "committer referenced unknown rpc_view_id={}",
                tick_res.rpc_view_id
            )));
        };

        let is_stale_rpc = recorded_view.observed_head < self.oracle_last_l1_head_number;
        if is_stale_rpc && tick_res.outcome.is_some() {
            return Err(L2Violation::StateRootChainBroken {
                batch_number: self.oracle_highest_sealed,
                detail: format!(
                    "committer submitted work {:?} on a regressed stale RPC view (rpc_head={} < watermark={})",
                    tick_res.outcome, recorded_view.observed_head, self.oracle_last_l1_head_number
                ),
            });
        }
        let oracle_should_seal = if is_stale_rpc {
            false
        } else {
            self.oracle_last_l1_head_number = recorded_view.observed_head;
            let trigger = !self.oracle_pending_deposits.is_empty()
                || (allow_seal_empty && tick_salt % 2 == 0);
            trigger && self.oracle_highest_sealed < recorded_view.committed_tip + 2
        };

        if oracle_should_seal {
            let batch_number = self.oracle_highest_sealed + 1;
            let drained_deposits = std::mem::take(&mut self.oracle_pending_deposits);
            let new_root = oracle_compute_batch_root(
                self.oracle_l2_root,
                batch_number,
                &drained_deposits,
                tick_salt,
            );
            self.oracle_expected_batches.insert(
                batch_number,
                ExpectedL2Batch {
                    batch_number,
                    tx_nonce: batch_number - 1,
                    prev_state_root: self.oracle_l2_root,
                    new_state_root: new_root,
                    tx_salt: tick_salt,
                    included_deposit_ids: drained_deposits,
                },
            );
            self.oracle_l2_root = new_root;
            self.oracle_highest_sealed = batch_number;
        }

        let snap = with_progress_deadline("L1CommitterActor", self.committer.snapshot())
            .await?
            .map_err(|e| L2Violation::ActorError(format!("oracle sync snapshot: {e}")))?;
        if snap.last_l1_head_number != self.oracle_last_l1_head_number {
            return Err(L2Violation::StateRootChainBroken {
                batch_number: snap.highest_sealed_batch,
                detail: format!(
                    "committer observed-head watermark {} != independent oracle watermark {} (is_stale_rpc={is_stale_rpc})",
                    snap.last_l1_head_number, self.oracle_last_l1_head_number
                ),
            });
        }
        if snap.highest_sealed_batch != self.oracle_highest_sealed {
            return Err(L2Violation::StateRootChainBroken {
                batch_number: snap.highest_sealed_batch,
                detail: format!(
                    "committer seal-timing mismatch: committer highest_sealed={} != independent oracle {} (oracle_should_seal={oracle_should_seal}, rpc_head={}, rpc_tip={})",
                    snap.highest_sealed_batch,
                    self.oracle_highest_sealed,
                    recorded_view.observed_head,
                    recorded_view.committed_tip
                ),
            });
        }
        Ok(())
    }

    /// Executes one deterministic chaos step with GENUINE CONCURRENT OVERLAP across four
    /// independently spawned tasks:
    /// - Client 0 (`L1CommitterActor::tick_commit` -> `SubmitCommit`)
    /// - Client 1 (L1 block producer task -> `MineBlock`/`Reorg`)
    /// - Client 2 (independent L1 canonical observer task -> `ObserveCanonicalTip`)
    /// - `L1WatcherActor::poll_l1`
    ///
    /// Because all four tasks are spawned concurrently (never pre-enqueued onto `ChaosL1Actor`'s
    /// FIFO mailbox before spawn!), PCT `d=3` and Bounded DFS genuinely interleave client RPC
    /// arrivals and produce real overlapping `[call_ts, ret_ts]` intervals verified by Porcupine!
    pub async fn step(
        &mut self,
        rng: &mut VoprRng,
        reorg_prob_pct: u8,
        gas_spike_prob_pct: u8,
        stale_rpc_prob_pct: u8,
        tx_drop_prob_pct: u8,
    ) -> Result<(), L2Violation> {
        self.steps_run += 1;

        let stale = rng.chance_pct(stale_rpc_prob_pct);
        let _ = exec_l1_chaos_recorded(&self.l1, &self.recorder, L1ChaosAction::SetStaleRpc(stale))
            .await?;

        let drop_tx = rng.chance_pct(tx_drop_prob_pct);
        let _ = exec_l1_chaos_recorded(
            &self.l1,
            &self.recorder,
            L1ChaosAction::SetDropNextTx(drop_tx),
        )
        .await?;

        let l1_action = if rng.chance_pct(reorg_prob_pct) {
            let depth = rng.gen_inclusive(1, L1_CONFIRMATION_DEPTH);
            let fork_salt = rng.next_u64();
            L1ChaosAction::Reorg {
                depth,
                allow_beyond_confirmation: false,
                fork_salt,
            }
        } else {
            let base_fee_gwei = if rng.chance_pct(gas_spike_prob_pct) {
                rng.gen_inclusive(L2_COMMITTER_MAX_FEE_GWEI + 10, 250)
            } else {
                rng.gen_inclusive(10, 45)
            };
            let dep_count = rng.gen_inclusive_usize(0, 2);
            let mut new_deposits = Vec::with_capacity(dep_count);
            for _ in 0..dep_count {
                new_deposits.push((rng.gen_inclusive(1_000, 100_000), rng.next_u64()));
            }
            L1ChaosAction::MineBlock {
                base_fee_gwei,
                new_deposits,
            }
        };

        let salt = rng.next_u64();

        // Spawn 4 independent concurrent client tasks so the scheduler genuinely chooses
        // arrival ordering and produces real overlapping Herlihy-Wing intervals!
        let l1_for_prod = self.l1.clone();
        let rec_for_prod = self.recorder.clone();
        let l1_handle = spawned_rt::tasks::spawn(async move {
            exec_l1_chaos_recorded(&l1_for_prod, &rec_for_prod, l1_action).await
        });

        let l1_for_obs = self.l1.clone();
        let rec_for_obs = self.recorder.clone();
        let observer_handle = spawned_rt::tasks::spawn(async move {
            let call_ts = rec_for_obs.next_ts();
            rpc_flight_yield().await;
            let snap = with_progress_deadline("ChaosL1Actor", l1_for_obs.observe_canonical_tip())
                .await?
                .map_err(|e| L2Violation::ActorError(format!("observe_canonical_tip: {e}")))?;
            let ret_ts = rec_for_obs.next_ts();
            rec_for_obs.record(
                2,
                L2LedgerInput::ObserveCanonicalTip,
                call_ts,
                L2LedgerOutput::ObservedTip {
                    height: snap.height,
                    on_chain_tip: snap.on_chain_tip,
                },
                ret_ts,
            );
            Ok::<CanonicalTipSnapshot, L2Violation>(snap)
        });

        let committer_ref = self.committer.clone();
        let committer_handle = spawned_rt::tasks::spawn(async move {
            with_progress_deadline("L1CommitterActor", committer_ref.tick_commit(salt, true))
                .await?
                .map_err(|e| L2Violation::ActorError(format!("committer tick_commit: {e}")))?
                .map_err(L2Violation::ActorError)
        });

        let watcher_ref = self.watcher.clone();
        let watcher_handle = spawned_rt::tasks::spawn(async move {
            with_progress_deadline("L1WatcherActor", watcher_ref.poll_l1())
                .await?
                .map_err(|e| L2Violation::ActorError(format!("watcher poll_l1: {e}")))
        });

        let (l1_join, obs_join, commit_join, poll_join) =
            tokio::join!(l1_handle, observer_handle, committer_handle, watcher_handle);

        let _l1_outcome =
            l1_join.map_err(|e| L2Violation::ActorError(format!("l1 task join: {e}")))??;
        let _obs_snap =
            obs_join.map_err(|e| L2Violation::ActorError(format!("observer task join: {e}")))??;
        let tick_res = commit_join
            .map_err(|e| L2Violation::ActorError(format!("committer task join: {e}")))??;
        self.reconcile_oracle_after_commit_tick(salt, true, &tick_res)
            .await?;

        let poll_out =
            poll_join.map_err(|e| L2Violation::ActorError(format!("watcher task join: {e}")))??;
        match poll_out {
            WatcherPollResult::Deposits(confirmed) => {
                if !confirmed.is_empty() {
                    let dep_ids: Vec<u64> = confirmed.iter().map(|d| d.deposit_id).collect();
                    with_progress_deadline(
                        "L1CommitterActor",
                        self.committer.ingest_deposits(confirmed),
                    )
                    .await?
                    .map_err(|e| L2Violation::ActorError(format!("committer ingest: {e}")))?;
                    self.oracle_pending_deposits.extend(dep_ids);
                }
            }
            WatcherPollResult::FinalityReorgDetected { l1_block, .. } => {
                return Err(L2Violation::L1FinalityReorgDetected { l1_block });
            }
            WatcherPollResult::RpcError(e) => return Err(L2Violation::ActorError(e)),
        }

        spawned_rt::tasks::sleep(Duration::from_millis(1)).await;
        self.check_watchdog_liveness()?;
        self.check_safety_invariants(false).await
    }

    /// Explicitly injects a beyond-confirmation (`depth > L1_CONFIRMATION_DEPTH`) L1 reorg
    /// and polls the watcher to verify finality-reorg detection!
    pub async fn inject_beyond_confirmation_reorg(
        &mut self,
        depth: u64,
        fork_salt: u64,
    ) -> Result<(), L2Violation> {
        let _ = exec_l1_chaos_recorded(&self.l1, &self.recorder, L1ChaosAction::SetStaleRpc(false))
            .await?;
        let _ = exec_l1_chaos_recorded(
            &self.l1,
            &self.recorder,
            L1ChaosAction::Reorg {
                depth,
                allow_beyond_confirmation: true,
                fork_salt,
            },
        )
        .await?;

        let poll_out = with_progress_deadline("L1WatcherActor", self.watcher.poll_l1())
            .await?
            .map_err(|e| L2Violation::ActorError(format!("watcher poll after deep reorg: {e}")))?;
        match poll_out {
            WatcherPollResult::FinalityReorgDetected { l1_block, .. } => {
                Err(L2Violation::L1FinalityReorgDetected { l1_block })
            }
            WatcherPollResult::Deposits(_) => Ok(()),
            WatcherPollResult::RpcError(e) => Err(L2Violation::ActorError(e)),
        }
    }

    /// Quiets all L1 faults, drains EVERY pending deposit & sealed batch onto canonical L1
    /// (checking safety invariants on EVERY SINGLE settlement poll so premature watcher
    /// consumption can never escape!), checks complete deposit-stream & independent
    /// driver-oracle root-chain invariants + Porcupine concurrent linearizability, and shuts
    /// down all actors cleanly.
    pub async fn settle_and_verify(mut self) -> Result<L2SimReport, L2Violation> {
        let _ = exec_l1_chaos_recorded(&self.l1, &self.recorder, L1ChaosAction::SetStaleRpc(false))
            .await?;
        let _ = exec_l1_chaos_recorded(
            &self.l1,
            &self.recorder,
            L1ChaosAction::SetDropNextTx(false),
        )
        .await?;

        for settle_idx in 0..(L1_CONFIRMATION_DEPTH + 6) {
            let _outcome = exec_l1_chaos_recorded(
                &self.l1,
                &self.recorder,
                L1ChaosAction::MineBlock {
                    base_fee_gwei: 20,
                    new_deposits: Vec::new(),
                },
            )
            .await?;

            let poll_out = with_progress_deadline("L1WatcherActor", self.watcher.poll_l1())
                .await?
                .map_err(|e| L2Violation::ActorError(format!("settle watcher poll: {e}")))?;
            match poll_out {
                WatcherPollResult::Deposits(confirmed) => {
                    if !confirmed.is_empty() {
                        let dep_ids: Vec<u64> = confirmed.iter().map(|d| d.deposit_id).collect();
                        with_progress_deadline(
                            "L1CommitterActor",
                            self.committer.ingest_deposits(confirmed),
                        )
                        .await?
                        .map_err(|e| L2Violation::ActorError(format!("settle ingest: {e}")))?;
                        self.oracle_pending_deposits.extend(dep_ids);
                    }
                }
                WatcherPollResult::FinalityReorgDetected { l1_block, .. } => {
                    return Err(L2Violation::L1FinalityReorgDetected { l1_block });
                }
                WatcherPollResult::RpcError(e) => return Err(L2Violation::ActorError(e)),
            }

            let settle_salt = settle_idx * 2 + 1;
            let tick_res = with_progress_deadline(
                "L1CommitterActor",
                self.committer.tick_commit(settle_salt, false),
            )
            .await?
            .map_err(|e| L2Violation::ActorError(format!("settle commit: {e}")))?
            .map_err(L2Violation::ActorError)?;
            self.reconcile_oracle_after_commit_tick(settle_salt, false, &tick_res)
                .await?;

            // Enforce confirmed-prefix watcher safety & oracle parity on EVERY settlement poll!
            self.check_safety_invariants(false).await?;
        }

        self.check_watchdog_liveness()?;
        self.check_safety_invariants(true).await?;

        // Porcupine-style concurrent linearizability check over the COMPLETE UNFILTERED
        // history recorded at the independent Herlihy-Wing client RPC boundaries!
        let history = self.recorder.snapshot();
        let lin_report = check_linearizability(&L2LedgerModel, &history);
        if lin_report.verdict() != Verdict::Linearizable {
            return Err(L2Violation::LinearizabilityViolation {
                explanation: lin_report.explain(&L2LedgerModel, &history),
            });
        }
        let (overlapping_ledger_pairs, overlapping_write_pairs, observer_heights) =
            summarize_history_concurrency(&history);

        let truth = with_progress_deadline("ChaosL1Actor", self.l1.ground_truth())
            .await?
            .map_err(|e| L2Violation::ActorError(format!("final ground_truth: {e}")))?;
        let watcher_snap = with_progress_deadline("L1WatcherActor", self.watcher.snapshot())
            .await?
            .map_err(|e| L2Violation::ActorError(format!("final watcher snapshot: {e}")))?;
        let canonical_batches: usize = truth
            .canonical_blocks
            .iter()
            .map(|b| b.committed_batches.len())
            .sum();

        // FoundationDB/Antithesis-style `sometimes!` reachability assertions evaluated by
        // `#[spawned_concurrency::sim_test(..., sometimes = [...])]` and `explore()` under
        // `--cfg spawned_sim` (only emitted when chaos fault probabilities were exercised!).
        if self.steps_run >= 16 {
            sometimes(
                truth.total_reorgs > 0 && canonical_batches > 0,
                "l2_l1_reorg_recovered",
            );
            sometimes(truth.total_stale_rpc_reads > 0, "l2_stale_rpc_tolerated");
            sometimes(truth.total_gas_spikes > 0, "l2_gas_spike_deferred");
            sometimes(truth.total_dropped_txs > 0, "l2_tx_drop_retried");
            sometimes(
                canonical_batches > 0 && !watcher_snap.consumed_deposit_ids.is_empty(),
                "l2_deposit_batch_committed",
            );
            sometimes(overlapping_write_pairs > 0, "l2_concurrent_ledger_overlap");
        }

        // Compute semantic L2 state digest (roots, salts, deposits, history) for determinism!
        let mut digest_buf = Vec::new();
        digest_buf.extend_from_slice(self.expected_genesis_l2_root.as_bytes());
        digest_buf.extend_from_slice(self.oracle_l2_root.as_bytes());
        for blk in &truth.canonical_blocks {
            digest_buf.extend_from_slice(&blk.number.to_be_bytes());
            digest_buf.extend_from_slice(blk.hash.as_bytes());
            for c in &blk.committed_batches {
                digest_buf.extend_from_slice(&c.batch_number.to_be_bytes());
                digest_buf.extend_from_slice(c.prev_state_root.as_bytes());
                digest_buf.extend_from_slice(c.new_state_root.as_bytes());
                digest_buf.extend_from_slice(&c.tx_salt.to_be_bytes());
                digest_buf.extend_from_slice(&(c.included_deposit_ids.len() as u64).to_be_bytes());
                for &d in &c.included_deposit_ids {
                    digest_buf.extend_from_slice(&d.to_be_bytes());
                }
            }
        }
        digest_buf
            .extend_from_slice(&(watcher_snap.consumed_deposit_ids.len() as u64).to_be_bytes());
        for &d in &watcher_snap.consumed_deposit_ids {
            digest_buf.extend_from_slice(&d.to_be_bytes());
        }
        digest_buf.extend_from_slice(&(history.len() as u64).to_be_bytes());
        for op in &history {
            digest_buf.extend_from_slice(format!("{op:?}").as_bytes());
        }
        let state_digest = ethrex_common::utils::keccak(&digest_buf);

        let report = L2SimReport {
            steps_run: self.steps_run,
            confirmed_deposits_consumed: watcher_snap.consumed_deposit_ids.len(),
            canonical_batches_committed: canonical_batches,
            l1_reorgs: truth.total_reorgs,
            l1_gas_spikes: truth.total_gas_spikes,
            l1_dropped_txs: truth.total_dropped_txs,
            l1_stale_rpc_reads: truth.total_stale_rpc_reads,
            watchdog_checks_passed: self.watchdog_checks_passed,
            linearizability_ops_checked: history.len(),
            overlapping_ledger_pairs,
            overlapping_write_pairs,
            observer_heights,
            state_digest,
        };

        let _ = self.committer.shutdown().await;
        let _ = self.watcher.shutdown().await;
        let _ = self.l1.shutdown().await;
        let _ = self.committer.wait_exit().await;
        let _ = self.watcher.wait_exit().await;
        let _ = self.l1.wait_exit().await;

        Ok(report)
    }

    fn check_watchdog_liveness(&mut self) -> Result<(), L2Violation> {
        let cluster_actors = [
            ("ChaosL1Actor", self.l1.id()),
            ("L1WatcherActor", self.watcher.id()),
            ("L1CommitterActor", self.committer.id()),
        ];

        // 1. Out-of-band `spawned 0.9.2` Watchdog pass (detectors D1-D4; zero schedule impact!).
        for report in self.watchdog.check_now() {
            if report.action == ReportAction::Reported
                && let Some(actor_id) = report.actor_id
                && let Some((name, _)) = cluster_actors.iter().find(|(_, id)| *id == actor_id)
            {
                return Err(L2Violation::ActorWatchdogStall {
                    actor: (*name).to_string(),
                    detail: format!(
                        "Watchdog::check_now detected {} stall (observed={:?}, mailbox={:?})",
                        report.detector.as_str(),
                        report.observed,
                        report.mailbox_len
                    ),
                });
            }
        }

        // 2. Direct per-actor introspection invariants (live, zero wedged deferred work, bounded mailbox).
        for (name, id) in cluster_actors {
            let Some(info) = introspection::info(id) else {
                return Err(L2Violation::ActorWatchdogStall {
                    actor: name.to_string(),
                    detail: "actor missing from introspection table".to_string(),
                });
            };
            if info.deferred_outstanding > 0 {
                return Err(L2Violation::ActorWatchdogStall {
                    actor: name.to_string(),
                    detail: format!("wedged deferred_outstanding={}", info.deferred_outstanding),
                });
            }
            if let Some(mb) = info.mailbox.value()
                && mb.len > 64
            {
                return Err(L2Violation::ActorWatchdogStall {
                    actor: name.to_string(),
                    detail: format!("starved mailbox backlog len={}", mb.len),
                });
            }
        }
        self.watchdog_checks_passed += 1;
        Ok(())
    }

    async fn check_safety_invariants(&self, require_settled: bool) -> Result<(), L2Violation> {
        let truth = with_progress_deadline("ChaosL1Actor", self.l1.ground_truth())
            .await?
            .map_err(|e| L2Violation::ActorError(format!("ground_truth: {e}")))?;
        let watcher_snap = with_progress_deadline("L1WatcherActor", self.watcher.snapshot())
            .await?
            .map_err(|e| L2Violation::ActorError(format!("watcher snapshot: {e}")))?;
        let committer_snap = with_progress_deadline("L1CommitterActor", self.committer.snapshot())
            .await?
            .map_err(|e| L2Violation::ActorError(format!("committer snapshot: {e}")))?;

        // Invariant 0: Committer genesis & current L2 state roots AND complete sealed-batch
        // ledger MUST match our independent driver-owned transition oracle 1-for-1!
        if committer_snap.genesis_l2_root != self.expected_genesis_l2_root {
            return Err(L2Violation::StateRootChainBroken {
                batch_number: 0,
                detail: format!(
                    "committer genesis root {:#x} != independent expected {:#x}",
                    committer_snap.genesis_l2_root, self.expected_genesis_l2_root
                ),
            });
        }
        if committer_snap.l2_state_root != self.oracle_l2_root {
            return Err(L2Violation::StateRootChainBroken {
                batch_number: committer_snap.highest_sealed_batch,
                detail: format!(
                    "committer l2_state_root {:#x} != independent oracle root {:#x}",
                    committer_snap.l2_state_root, self.oracle_l2_root
                ),
            });
        }
        if committer_snap.sealed_batches.len() != self.oracle_expected_batches.len() {
            return Err(L2Violation::StateRootChainBroken {
                batch_number: committer_snap.highest_sealed_batch,
                detail: format!(
                    "sealed batch count {} != driver oracle count {}",
                    committer_snap.sealed_batches.len(),
                    self.oracle_expected_batches.len()
                ),
            });
        }
        for (&bnum, exp) in &self.oracle_expected_batches {
            let Some(sealed) = committer_snap.sealed_batches.get(&bnum) else {
                return Err(L2Violation::StateRootChainBroken {
                    batch_number: bnum,
                    detail: "driver-expected batch missing from committer sealed_batches"
                        .to_string(),
                });
            };
            if sealed.tx_nonce != exp.tx_nonce
                || sealed.prev_state_root != exp.prev_state_root
                || sealed.new_state_root != exp.new_state_root
                || sealed.tx_salt != exp.tx_salt
                || sealed.included_deposit_ids != exp.included_deposit_ids
            {
                return Err(L2Violation::StateRootChainBroken {
                    batch_number: bnum,
                    detail: format!(
                        "sealed batch #{bnum} diverged from independent driver oracle (nonce {} vs {}, salt {} vs {}, root {:#x} vs {:#x})",
                        sealed.tx_nonce,
                        exp.tx_nonce,
                        sealed.tx_salt,
                        exp.tx_salt,
                        sealed.new_state_root,
                        exp.new_state_root
                    ),
                });
            }
        }

        // Invariant 1: ZERO duplicate batch-number commit attempts on canonical L1.
        if let Some(&dup) = truth.duplicate_commit_attempts.first() {
            return Err(L2Violation::DoubleCommit { batch_number: dup });
        }

        // Invariant 2: Canonical L1 committed batches must be strictly contiguous 1..=M,
        // with zero duplicates, matching our independent driver-owned transition oracle!
        let mut expected_batch = 1u64;
        let mut seen_batches = BTreeSet::new();
        let mut committed_deposit_stream = Vec::new();
        for blk in &truth.canonical_blocks {
            for c in &blk.committed_batches {
                if !seen_batches.insert(c.batch_number) {
                    return Err(L2Violation::DoubleCommit {
                        batch_number: c.batch_number,
                    });
                }
                if c.batch_number != expected_batch {
                    return Err(L2Violation::NonContiguousBatches {
                        expected: expected_batch,
                        found: c.batch_number,
                    });
                }
                let Some(exp) = self.oracle_expected_batches.get(&c.batch_number) else {
                    return Err(L2Violation::StateRootChainBroken {
                        batch_number: c.batch_number,
                        detail: "committed batch absent from independent driver transition oracle"
                            .to_string(),
                    });
                };
                if c.tx_nonce != expected_batch - 1
                    || c.tx_nonce != exp.tx_nonce
                    || c.prev_state_root != exp.prev_state_root
                    || c.new_state_root != exp.new_state_root
                    || c.tx_salt != exp.tx_salt
                    || c.included_deposit_ids != exp.included_deposit_ids
                {
                    return Err(L2Violation::StateRootChainBroken {
                        batch_number: c.batch_number,
                        detail: format!(
                            "committed batch #{} diverged from independent driver oracle (nonce {} vs {}, root {:#x} vs {:#x}, salt {} vs {})",
                            c.batch_number,
                            c.tx_nonce,
                            exp.tx_nonce,
                            c.new_state_root,
                            exp.new_state_root,
                            c.tx_salt,
                            exp.tx_salt
                        ),
                    });
                }
                committed_deposit_stream.extend_from_slice(&c.included_deposit_ids);
                expected_batch += 1;
            }
        }

        // Invariant 3: Watcher never duplicates a deposit AND never consumes an unconfirmed
        // deposit prematurely (`watcher_snap.consumed_deposit_ids` must be an exact prefix
        // of the canonical confirmed deposit stream at every tick!).
        let mut seen_deposits = BTreeSet::new();
        for &dep_id in &watcher_snap.consumed_deposit_ids {
            if !seen_deposits.insert(dep_id) {
                return Err(L2Violation::DuplicateDeposit { deposit_id: dep_id });
            }
        }
        let confirmed_tip = truth.head_number.saturating_sub(L1_CONFIRMATION_DEPTH);
        let mut expected_confirmed_stream = Vec::new();
        for blk in &truth.canonical_blocks {
            if blk.number <= confirmed_tip {
                for dep in &blk.deposits {
                    expected_confirmed_stream.push(dep.deposit_id);
                }
            }
        }
        if !expected_confirmed_stream.starts_with(&watcher_snap.consumed_deposit_ids) {
            return Err(L2Violation::DepositBatchStreamMismatch {
                detail: format!(
                    "watcher consumed deposits {:?} is not an exact ordered prefix of confirmed canonical deposits {expected_confirmed_stream:?}",
                    watcher_snap.consumed_deposit_ids
                ),
            });
        }

        // Invariant 4 (on settle): Complete deposit & batch settlement!
        //   - Watcher consumed deposit stream AND committed L1 batch deposit stream BOTH equal
        //     `expected_confirmed_stream` in exact order!
        //   - Zero pending deposits left in the committer and zero uncommitted sealed batches!
        if require_settled {
            if watcher_snap.consumed_deposit_ids != expected_confirmed_stream {
                return Err(L2Violation::DepositBatchStreamMismatch {
                    detail: format!(
                        "settled watcher deposits {:?} != canonical confirmed deposits {expected_confirmed_stream:?}",
                        watcher_snap.consumed_deposit_ids
                    ),
                });
            }
            if committer_snap.pending_deposits != 0 {
                return Err(L2Violation::UnsettledWork {
                    detail: format!(
                        "{} pending deposits never sealed into a batch",
                        committer_snap.pending_deposits
                    ),
                });
            }
            let committed_count = (expected_batch - 1) as usize;
            if committed_count != committer_snap.highest_sealed_batch as usize {
                return Err(L2Violation::UnsettledWork {
                    detail: format!(
                        "only {committed_count}/{} sealed batches committed on L1",
                        committer_snap.highest_sealed_batch
                    ),
                });
            }
            if committed_deposit_stream != expected_confirmed_stream {
                return Err(L2Violation::DepositBatchStreamMismatch {
                    detail: format!(
                        "committed batch deposits {committed_deposit_stream:?} != canonical confirmed deposits {expected_confirmed_stream:?}"
                    ),
                });
            }
        }

        Ok(())
    }
}

/// Direct sensitivity test proving `spawned 0.9.2`'s out-of-band `Watchdog::check_now()`
/// (NOT just `with_progress_deadline`!) detects a wedged `L1CommitterActor` turn via
/// `Detector::LongTurn` (`ReportAction::Reported`) under virtual time!
pub async fn verify_direct_watchdog_detects_long_turn(seed: u64) -> Result<(), String> {
    let recorder = HistoryRecorder::new();
    let l1 = ChaosL1Actor::new(seed)
        .start()
        .await
        .map_err(|e| format!("start l1: {e}"))?;
    let committer = L1CommitterActor::new(
        l1.clone(),
        recorder,
        seed,
        CommitterFaultConfig {
            planted_double_commit_on_reorg: false,
            planted_stall_actor: true,
        },
    )
    .start()
    .await
    .map_err(|e| format!("start committer: {e}"))?;
    let committer_id = committer.id();
    let watchdog = Watchdog::manual(
        WatchdogConfig::new()
            .long_turn(Some(Duration::from_millis(500)))
            .long_poll(None)
            .long_mailbox(None)
            .starvation(None),
    );

    // Ticks 1 & 2 finish immediately; tick 3 wedges inside `L1CommitterActor` for >5s.
    let _ = committer.tick_commit(1, false).await;
    let _ = committer.tick_commit(2, false).await;

    let stalled_turn = committer.tick_commit(3, false);
    let probe_watchdog = async {
        // First sample sees the turn open; advance virtual time past 500ms and sample again!
        spawned_rt::tasks::sleep(Duration::from_millis(50)).await;
        let _ = watchdog.check_now();
        spawned_rt::tasks::sleep(Duration::from_millis(700)).await;
        watchdog.check_now()
    };

    let (_turn_res, reports) = tokio::join!(stalled_turn, probe_watchdog);
    let _ = committer.shutdown().await;
    let _ = l1.shutdown().await;
    let _ = committer.wait_exit().await;
    let _ = l1.wait_exit().await;

    let detected = reports.iter().any(|r| {
        r.actor_id == Some(committer_id)
            && r.detector == Detector::LongTurn
            && r.action == ReportAction::Reported
    });
    if !detected {
        return Err(format!(
            "Watchdog::check_now() failed to report Detector::LongTurn for wedged committer (reports={reports:?})"
        ));
    }
    Ok(())
}

/// Runs a standalone deterministic L2 Sequencer ↔ Chaos L1 actor simulation for `steps`.
/// Callable directly inside `#[spawned_concurrency::sim_test]` under `--cfg spawned_sim`.
pub async fn run_l2_chaos_sim(
    seed: u64,
    steps: usize,
    faults: CommitterFaultConfig,
) -> Result<L2SimReport, L2Violation> {
    let mut rng = VoprRng::from_seed(seed ^ 0x1200_cafe_0902);
    let mut cluster = L2ChaosCluster::start(seed, faults).await?;
    for _ in 0..steps {
        cluster.step(&mut rng, 25, 25, 30, 25).await?;
    }
    cluster.settle_and_verify().await
}
