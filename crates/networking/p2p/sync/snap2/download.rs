//! The snap/2 range download.
//!
//! From devp2p `caps/snap.md`, "Synchronization algorithm":
//!
//! > Snapshot download: ranges of state values are requested in key-order. The
//! > download starts at state root `R₀` of the initial pivot block and all
//! > responses are verified against `R₀`. As the pivot block advances, the
//! > current root is updated to `R₁`, ... `Rₙ` from the pivot. The state
//! > iteration does not restart when the pivot moves, i.e. it always advances
//! > the key until the end of state is reached. Contract storage and code is
//! > fetched concurrently with accounts.
//!
//! Fetching storage concurrently with accounts is what keeps this honest. A
//! storage range proof verifies against the account's storage root, so the
//! account leaf carrying that root has to come from the same pivot the storage
//! is requested at. snap/1 downloads every account first and every storage
//! afterwards, and closes the gap by healing the account trie back to the
//! current pivot before each storage pass — a repair snap/2 cannot make,
//! because it removes `GetTrieNodes`.
//!
//! So an account range advances only once its accounts *and* their storage are
//! in. Work still inside a pending range is dropped and re-requested when the
//! pivot moves, which is why the frontier the access-list gate reads never
//! names a leaf whose storage was verified against a different root.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime};

use ethrex_common::{
    BigEndianHash, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{AccountState, BlockHeader},
};
use ethrex_storage::Store;
use tokio::task::{Id as TaskId, JoinError, JoinSet};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::{
    metrics::{CurrentStepValue, METRICS},
    peer_handler::PeerHandler,
    peer_table::{PeerTableServerProtocol as _, SnapPeerSelection},
    rlpx::p2p::SUPPORTED_SNAP_CAPABILITIES,
    snap::{
        async_fs,
        constants::{HASH_MAX, RANGE_FILE_CHUNK_SIZE},
        telemetry::SNAP_TELEMETRY,
    },
    sync::{
        SnapBlockSyncState, SyncDiagnostics, SyncError, block_is_stale,
        code_collector::CodeHashCollector,
        full::SyncTargetGuard,
        snap2::{
            DownloadCursor, FlatState, HashRange, catch_up, catch_up_exceeds_retention,
            catchup::unless_superseded,
            cursor::next_hash,
            worker::{
                AccountRangeOutcome, AccountReply, RangeFailure, StorageRangeOutcome, StorageReply,
                fetch_account_range, fetch_storage_ranges, verify_account_range,
                verify_storage_ranges,
            },
        },
        update_pivot,
    },
    utils::{
        AccountsWithStorage, dump_accounts_to_file, dump_storages_to_file,
        get_account_state_snapshot_file, get_account_state_snapshots_dir,
        get_account_storages_snapshot_file, get_account_storages_snapshots_dir,
    },
};

/// How long the download may go without verified forward progress before it
/// is treated as wedged rather than slow. Generous, because a thin or busy
/// peer set can go quiet for a while without anything being wrong.
///
/// Forward progress is a verified response that moves some frontier: an
/// account batch landing or committing, or a contract's slots moving past
/// where they stood. Request activity does not count. A download that keeps
/// handing work to a peer which never answers usefully is busy by every local
/// measure and still getting nowhere, so "did we dispatch anything" cannot
/// tell the two apart; and a contract too large for one response can keep the
/// last range open for many minutes while every page of it is progress.
const STALL_TIMEOUT: Duration = Duration::from_secs(300);

/// How many intervals the rest of a contract's slot space is split into once
/// one response proves it too large to come in whole. Each interval is
/// requested on its own, so a large contract is fetched from that many peers
/// at once instead of one page at a time.
const LARGE_CONTRACT_STORAGE_PARTITIONS: usize = 16;

/// Maximum number of ranges kept open simultaneously.
///
/// Rotating turns inside a bounded sliding window keeps peer selection fair
/// across active ranges (a range holding a large contract cannot starve the
/// rest) while capping in-flight batch memory, limiting batches abandoned on
/// a pivot move, and retiring completed ranges steadily.
const MAX_ACTIVE_RANGES: usize = 64;

/// How long the requests still out when the pivot moves may take to come
/// back before they are abandoned. Every request carries its own timeout, far
/// below this; it only guards against one that never resolves.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the tasks still out at [`DRAIN_TIMEOUT`] get to stop once aborted.
/// A task stops at its next await, and one busy verifying a large response may
/// not reach it soon; past this the drain stops waiting for it.
const ABORT_GRACE: Duration = Duration::from_secs(5);

/// With this many ranges or fewer left, the download reports where it stands
/// every [`HEARTBEAT_INTERVAL`]. The last ranges are the ones that can hold a
/// download open for a long time, and the ones whose state is worth seeing.
const ENDGAME_RANGES: usize = 5;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// One interval of a contract's slot space, named by the contract and the
/// interval's last slot. A contract fetched in one go has a single interval
/// ending at [`HASH_MAX`].
type StorageKey = (H256, H256);

/// A slot interval the download still owes, and the root to verify it
/// against. The root holds only at the pivot whose response carried the
/// account leaf, so it is dropped and re-read when the pivot moves.
#[derive(Debug, Clone, Copy)]
struct StorageWork {
    root: H256,
    /// The first slot not yet served.
    next: H256,
    /// The last slot the interval owns.
    last: H256,
}

impl StorageWork {
    /// The whole slot space of a contract nothing has been served for yet.
    fn whole(root: H256) -> Self {
        Self {
            root,
            next: H256::zero(),
            last: HASH_MAX,
        }
    }

    /// Whether this covers a contract's entire slot space, so it can share a
    /// request with other contracts.
    fn is_whole(&self) -> bool {
        self.next.is_zero() && self.last == HASH_MAX
    }
}

/// One account-hash range being served, with the storage its accounts raised.
///
/// The unit of progress is one account response and the storage it raises, not
/// the whole range. `next` moves only when such a batch is complete, and that
/// is also when the cursor is told, so the two never disagree: an account below
/// `next` has been served together with its storage, and an account above it
/// has not been served at all. Anything in between would be a leaf the
/// catch-up skips as unfetched and the download never re-serves, which is a
/// silently wrong state root.
///
/// A range therefore has at most one batch outstanding. Concurrency comes from
/// running up to [`MAX_ACTIVE_RANGES`] ranges at once, not from pipelining
/// within one.
struct RangeTask {
    next: H256,
    last: H256,
    accounts_done: bool,
    accounts_inflight: bool,
    /// The highest account hash of the batch in flight, once its accounts have
    /// landed. `next` moves here when the batch's storage is all in.
    served_through: Option<H256>,
    /// The account leaves of the batch in flight. They reach the flat state
    /// only when the batch commits: a batch abandoned at a pivot move is
    /// re-served at the new pivot, and a leaf it held for an account that is
    /// gone by then would otherwise stay behind, a key no response and no
    /// access list ever touches again.
    pending_accounts: Vec<(H256, AccountState)>,
    awaiting_storage: BTreeMap<StorageKey, StorageWork>,
    storage_inflight: usize,
    /// The furthest any verified account response for this range has reached.
    /// A batch abandoned at a pivot move is served again from `next`, which
    /// repeats work already counted, so only a response reaching past this is
    /// progress. Kept across abandoned batches.
    high_water: Option<H256>,
}

impl RangeTask {
    fn new(range: HashRange) -> Self {
        Self {
            next: range.next,
            last: range.last,
            accounts_done: false,
            accounts_inflight: false,
            served_through: None,
            pending_accounts: Vec::new(),
            awaiting_storage: BTreeMap::new(),
            storage_inflight: 0,
            high_water: None,
        }
    }

    /// Whether a batch's accounts and storage are all in, so the frontier can
    /// move to `served_through`.
    fn batch_ready(&self) -> bool {
        self.served_through.is_some()
            && self.awaiting_storage.is_empty()
            && self.storage_inflight == 0
    }

    /// Whether everything this range owns is downloaded.
    fn is_complete(&self) -> bool {
        self.accounts_done && self.served_through.is_none()
    }

    /// Forget the batch in flight, as a pivot move requires: its accounts sit
    /// below no frontier, so only re-serving them at the new pivot can make
    /// them right. `next` is untouched, so the work lost is one batch.
    fn abandon_batch(&mut self) {
        self.awaiting_storage.clear();
        self.pending_accounts.clear();
        self.served_through = None;
        self.accounts_done = false;
    }
}

/// A worker's answer, tagged with the range that raised it.
enum Response {
    Accounts {
        range: RangeId,
        outcome: AccountRangeOutcome,
    },
    Storage {
        range: RangeId,
        requested: Vec<(StorageKey, StorageWork)>,
        outcome: StorageRangeOutcome,
    },
}

/// Identifies a range for the lifetime of the download. Ranges are dropped as
/// they finish, so a position in the collection would name a different range
/// once an earlier one is gone, and a response still in flight would be folded
/// into the wrong frontier.
type RangeId = usize;

/// What a worker task hands back.
enum WorkerOutput {
    Accounts(AccountRangeOutcome),
    Storage(StorageRangeOutcome),
}

/// A request out with a peer, recorded so its answer can be folded back in.
struct Dispatched {
    range: RangeId,
    peer_id: H256,
    work: DispatchedWork,
}

enum DispatchedWork {
    Accounts,
    Storage(Vec<(StorageKey, StorageWork)>),
}

/// The download's worker tasks.
///
/// Every task is owned here, so one that panics or is aborted still answers:
/// its join error is turned into a [`RangeFailure::WorkerTerminated`] for the
/// work it held, which releases the range's in-flight count and owes the work
/// again. A detached task that died silently would leave that count up for
/// good, and a drain waiting on it would never finish. Dropping the download
/// also cancels whatever is still out.
#[derive(Default)]
struct Workers {
    tasks: JoinSet<WorkerOutput>,
    owners: HashMap<TaskId, Dispatched>,
}

impl Workers {
    fn spawn(
        &mut self,
        dispatched: Dispatched,
        worker: impl Future<Output = WorkerOutput> + Send + 'static,
    ) {
        let handle = self.tasks.spawn(worker);
        self.owners.insert(handle.id(), dispatched);
    }

    fn len(&self) -> usize {
        self.owners.len()
    }

    /// An answer that is already in, if any.
    fn try_next(&mut self) -> Option<Response> {
        loop {
            let joined = self.tasks.try_join_next_with_id()?;
            if let Some(response) = self.resolve(joined) {
                return Some(response);
            }
        }
    }

    /// The next answer, or `None` once nothing is out.
    async fn next(&mut self) -> Option<Response> {
        loop {
            let joined = self.tasks.join_next_with_id().await?;
            if let Some(response) = self.resolve(joined) {
                return Some(response);
            }
        }
    }

    /// Abort every task still out and answer for all of them, waiting at most
    /// `grace` for them to stop.
    ///
    /// An aborted task answers once it stops, as a terminated worker. One that
    /// has not stopped by then is dropped from the set and answered for the
    /// same way, so the work it held is owed again; its result, if it ever
    /// finishes, is discarded.
    async fn abandon(&mut self, grace: Duration) -> Vec<Response> {
        self.tasks.abort_all();
        let deadline = Instant::now()
            .checked_add(grace)
            .unwrap_or_else(Instant::now);
        let mut responses = Vec::new();
        while let Ok(Some(response)) = tokio::time::timeout_at(deadline, self.next()).await {
            responses.push(response);
        }
        // Dropping the set detaches the tasks it still holds. They are aborted
        // already and stop at their next await.
        self.tasks = JoinSet::new();
        responses.extend(
            self.owners
                .drain()
                .map(|(_, dispatched)| terminated(dispatched)),
        );
        responses
    }

    fn resolve(&mut self, joined: Result<(TaskId, WorkerOutput), JoinError>) -> Option<Response> {
        let (id, output) = match joined {
            Ok((id, output)) => (id, Some(output)),
            Err(err) => {
                if err.is_panic() {
                    warn!("snap/2 download worker panicked; its work is owed again");
                } else {
                    debug!("snap/2 download worker cancelled; its work is owed again");
                }
                (err.id(), None)
            }
        };
        let dispatched = self.owners.remove(&id)?;
        Some(match (dispatched.work, output) {
            (DispatchedWork::Accounts, Some(WorkerOutput::Accounts(outcome))) => {
                Response::Accounts {
                    range: dispatched.range,
                    outcome,
                }
            }
            (DispatchedWork::Storage(requested), Some(WorkerOutput::Storage(outcome))) => {
                Response::Storage {
                    range: dispatched.range,
                    requested,
                    outcome,
                }
            }
            (work, _) => terminated(Dispatched { work, ..dispatched }),
        })
    }
}

/// The answer for a request whose worker died or was dropped before it
/// answered: the work it held is owed again.
fn terminated(dispatched: Dispatched) -> Response {
    let Dispatched {
        range,
        peer_id,
        work,
    } = dispatched;
    match work {
        DispatchedWork::Accounts => Response::Accounts {
            range,
            outcome: AccountRangeOutcome::failed(
                peer_id,
                RangeFailure::WorkerTerminated,
                Duration::ZERO,
            ),
        },
        DispatchedWork::Storage(requested) => {
            let accounts = requested.iter().map(|((account, _), _)| *account).collect();
            Response::Storage {
                range,
                requested,
                outcome: StorageRangeOutcome::failed(
                    peer_id,
                    accounts,
                    RangeFailure::WorkerTerminated,
                    Duration::ZERO,
                ),
            }
        }
    }
}

/// How a peer's request went, for scoring it.
#[derive(Debug, Clone, Copy)]
enum PeerVerdict {
    Served {
        verified_bytes: u64,
        rtt: Duration,
    },
    Failed {
        failure: RangeFailure,
        rtt: Duration,
    },
}

/// What the download needs from the network and the chain.
///
/// The node drives it with its peer set; tests drive the same loop with
/// scripted peers and a paused clock.
trait SnapNetwork: Send {
    /// A peer reserved for one request. Dropping it releases the reservation.
    type Peer: Send + 'static;

    fn peer_id(peer: &Self::Peer) -> H256;

    /// How many whole contracts the peer takes in one storage request.
    fn storage_batch_size(peer: &Self::Peer) -> usize;

    /// Reserve a peer for one request, or `None` if none is free.
    fn select_peer(&mut self)
    -> impl Future<Output = Result<Option<Self::Peer>, SyncError>> + Send;

    fn fetch_accounts(
        peer: Self::Peer,
        pivot: BlockHeader,
        start: H256,
        end: H256,
    ) -> impl Future<Output = (AccountReply, Duration)> + Send + 'static;

    fn fetch_storage(
        peer: Self::Peer,
        pivot: BlockHeader,
        accounts: Vec<H256>,
        start: H256,
        limit: H256,
    ) -> impl Future<Output = (StorageReply, Duration)> + Send + 'static;

    /// Score a peer for how its request went.
    fn record(&self, peer_id: H256, verdict: PeerVerdict);

    /// Whether `pivot` has aged out of what peers serve.
    fn pivot_is_stale(&self, pivot: &BlockHeader) -> bool;

    /// A newer pivot to move to from `pivot`.
    fn next_pivot(
        &mut self,
        pivot: &BlockHeader,
    ) -> impl Future<Output = Result<BlockHeader, SyncError>> + Send;

    /// Roll the flat state forward from `from` to `to`.
    fn catch_up(
        &mut self,
        flat: &FlatState,
        cursor: &DownloadCursor,
        from: &BlockHeader,
        to: &BlockHeader,
    ) -> impl Future<Output = Result<(), SyncError>> + Send;
}

/// The node's peer set and chain, as the download sees them.
struct LiveNetwork<'a> {
    peers: &'a mut PeerHandler,
    store: &'a Store,
    block_sync_state: &'a mut SnapBlockSyncState,
    diagnostics: &'a Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    target: &'a SyncTargetGuard,
}

impl SnapNetwork for LiveNetwork<'_> {
    type Peer = SnapPeerSelection;

    fn peer_id(peer: &Self::Peer) -> H256 {
        peer.0
    }

    fn storage_batch_size(peer: &Self::Peer) -> usize {
        peer.3.storage_batch_size
    }

    async fn select_peer(&mut self) -> Result<Option<Self::Peer>, SyncError> {
        Ok(self
            .peers
            .select_snap_peer(&SUPPORTED_SNAP_CAPABILITIES)
            .await?)
    }

    fn fetch_accounts(
        peer: Self::Peer,
        pivot: BlockHeader,
        start: H256,
        end: H256,
    ) -> impl Future<Output = (AccountReply, Duration)> + Send + 'static {
        let (_, connection, permit, tuning, sched_guard) = peer;
        async move {
            let reply = fetch_account_range(connection, permit, tuning, &pivot, start, end).await;
            drop(sched_guard);
            reply
        }
    }

    fn fetch_storage(
        peer: Self::Peer,
        pivot: BlockHeader,
        accounts: Vec<H256>,
        start: H256,
        limit: H256,
    ) -> impl Future<Output = (StorageReply, Duration)> + Send + 'static {
        let (_, connection, permit, tuning, sched_guard) = peer;
        async move {
            let reply =
                fetch_storage_ranges(connection, permit, tuning, &pivot, accounts, start, limit)
                    .await;
            drop(sched_guard);
            reply
        }
    }

    fn record(&self, peer_id: H256, verdict: PeerVerdict) {
        let now = std::time::Instant::now();
        match verdict {
            PeerVerdict::Served {
                verified_bytes,
                rtt,
            } => {
                self.peers
                    .snap_scheduler
                    .record_success(peer_id, verified_bytes, rtt, now);
                let _ = self.peers.peer_table.record_success(peer_id);
            }
            // The task died on our side; the peer did nothing wrong.
            PeerVerdict::Failed {
                failure: RangeFailure::WorkerTerminated,
                ..
            } => {}
            // Scoring a failure is what stops the download reselecting a peer
            // that cannot answer. A peer stalled behind a fork it could not
            // follow still advertises snap/2 and still wins peer selection, so
            // without this the download retries it forever at full score and
            // never progresses.
            PeerVerdict::Failed {
                failure: RangeFailure::InvalidProof,
                ..
            } => {
                self.peers.snap_scheduler.record_invalid_proof(peer_id, now);
                let _ = self.peers.peer_table.record_critical_failure(peer_id);
            }
            PeerVerdict::Failed { rtt, .. } => {
                self.peers
                    .snap_scheduler
                    .record_timeout_or_empty(peer_id, rtt, now);
                let _ = self.peers.peer_table.record_failure(peer_id);
            }
        }
    }

    fn pivot_is_stale(&self, pivot: &BlockHeader) -> bool {
        block_is_stale(pivot)
    }

    async fn next_pivot(&mut self, pivot: &BlockHeader) -> Result<BlockHeader, SyncError> {
        update_pivot(
            pivot.number,
            pivot.timestamp,
            self.peers,
            self.block_sync_state,
            self.diagnostics,
        )
        .await
    }

    async fn catch_up(
        &mut self,
        flat: &FlatState,
        cursor: &DownloadCursor,
        from: &BlockHeader,
        to: &BlockHeader,
    ) -> Result<(), SyncError> {
        let catch_up = catch_up(
            self.store,
            self.peers,
            flat,
            cursor,
            from,
            to,
            self.diagnostics,
        );
        unless_superseded(self.store, self.target, catch_up).await
    }
}

/// Buffers leaves and spills them to the sorted chunk files the flat state
/// absorbs in bulk. Writing each response straight through would turn the
/// download into one point write per leaf.
struct ChunkWriter {
    accounts: Vec<(H256, AccountState)>,
    storages: Vec<AccountsWithStorage>,
    buffered_slots: usize,
    accounts_dir: PathBuf,
    storages_dir: PathBuf,
    next_chunk: u64,
}

impl ChunkWriter {
    async fn new(accounts_dir: PathBuf, storages_dir: PathBuf) -> Result<Self, SyncError> {
        async_fs::ensure_dir_exists(&accounts_dir).await?;
        async_fs::ensure_dir_exists(&storages_dir).await?;
        Ok(Self {
            accounts: Vec::new(),
            storages: Vec::new(),
            buffered_slots: 0,
            accounts_dir,
            storages_dir,
            next_chunk: 0,
        })
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn push_storages(&mut self, account_hash: H256, slots: Vec<(H256, U256)>) {
        if slots.is_empty() {
            return;
        }
        self.buffered_slots += slots.len();
        self.storages.push(AccountsWithStorage {
            accounts: vec![account_hash],
            storages: slots,
        });
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn is_full(&self) -> bool {
        self.accounts.len() * size_of::<AccountState>() >= RANGE_FILE_CHUNK_SIZE
            || self.buffered_slots * size_of::<(H256, U256)>() >= RANGE_FILE_CHUNK_SIZE
    }

    #[allow(clippy::arithmetic_side_effects)]
    fn flush(&mut self) -> Result<(), SyncError> {
        if self.accounts.is_empty() && self.storages.is_empty() {
            return Ok(());
        }
        let write_start = std::time::Instant::now();
        if !self.accounts.is_empty() {
            let path = get_account_state_snapshot_file(&self.accounts_dir, self.next_chunk);
            dump_accounts_to_file(&path, std::mem::take(&mut self.accounts))
                .map_err(|err| SyncError::FileSystem(format!("{:?}: {:?}", err.path, err.error)))?;
        }
        if !self.storages.is_empty() {
            let path = get_account_storages_snapshot_file(&self.storages_dir, self.next_chunk);
            let persisted = u64::try_from(self.buffered_slots).unwrap_or(u64::MAX);
            dump_storages_to_file(&path, std::mem::take(&mut self.storages))
                .map_err(|err| SyncError::FileSystem(format!("{:?}: {:?}", err.path, err.error)))?;
            SNAP_TELEMETRY.record_persisted_slots(persisted);
            self.buffered_slots = 0;
        }
        SNAP_TELEMETRY.record_disk_write(write_start.elapsed());
        self.next_chunk += 1;
        Ok(())
    }
}

/// How far the download has come, to tell a slow download from a wedged one
/// and to say where it stands.
struct Progress {
    /// When a verified response last moved some frontier forward.
    last_useful: Instant,
    /// When an account batch was last committed.
    last_account_commit: Instant,
    last_heartbeat: Instant,
    verified_slots: u64,
    completed_contracts: u64,
    /// Account leaves committed to the flat state. A batch abandoned at a pivot
    /// move is served again, so its accounts count when they commit, not when
    /// they arrive.
    committed_accounts: u64,
}

impl Progress {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            last_useful: now,
            last_account_commit: now,
            last_heartbeat: now,
            verified_slots: 0,
            completed_contracts: 0,
            committed_accounts: 0,
        }
    }

    fn record_useful(&mut self) {
        self.last_useful = Instant::now();
    }

    fn record_account_commit(&mut self) {
        let now = Instant::now();
        self.last_useful = now;
        self.last_account_commit = now;
    }

    /// Leave `paused` out of the idle time: time spent moving the pivot is
    /// not time the download sat without progress. Idle time from before the
    /// pause still counts, so a download that was already getting nowhere
    /// does not get a fresh budget from every pivot move.
    fn exclude(&mut self, paused: Duration) {
        let now = Instant::now();
        self.last_useful = self
            .last_useful
            .checked_add(paused)
            .map_or(now, |shifted| shifted.min(now));
    }

    fn idle(&self) -> Duration {
        self.last_useful.elapsed()
    }
}

/// Download the whole state, keeping the flat state consistent with the pivot
/// as it moves.
///
/// Returns the pivot the flat state ends up describing. That is the header the
/// reconstruction must verify against, and the pivot is frozen from the moment
/// this returns.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_state(
    peers: &mut PeerHandler,
    store: &Store,
    flat: &FlatState,
    cursor: &mut DownloadCursor,
    pivot: BlockHeader,
    block_sync_state: &mut SnapBlockSyncState,
    code_hash_collector: &mut CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    target: &SyncTargetGuard,
) -> Result<BlockHeader, SyncError> {
    let mut network = LiveNetwork {
        peers,
        store,
        block_sync_state,
        diagnostics,
        target,
    };
    download_state_via(
        &mut network,
        flat,
        cursor,
        pivot,
        code_hash_collector,
        datadir,
        diagnostics,
        target.cancel_token(),
        &mut Progress::new(),
    )
    .await
}

/// [`download_state`] over any [`SnapNetwork`].
#[allow(clippy::too_many_arguments)]
async fn download_state_via<N: SnapNetwork>(
    network: &mut N,
    flat: &FlatState,
    cursor: &mut DownloadCursor,
    mut pivot: BlockHeader,
    code_hash_collector: &mut CodeHashCollector,
    datadir: &Path,
    diagnostics: &Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    cancel_token: &tokio_util::sync::CancellationToken,
    progress: &mut Progress,
) -> Result<BlockHeader, SyncError> {
    let accounts_dir = get_account_state_snapshots_dir(datadir);
    let storages_dir = get_account_storages_snapshots_dir(datadir);
    let mut writer = ChunkWriter::new(accounts_dir.clone(), storages_dir.clone()).await?;
    let mut workers = Workers::default();
    let mut turn: RangeId = 0;
    let mut tasks: BTreeMap<RangeId, RangeTask> = cursor
        .pending_account_ranges()
        .iter()
        .copied()
        .enumerate()
        .map(|(id, range)| (id, RangeTask::new(range)))
        .collect();
    begin_download_metrics(&pivot, tasks.len()).await;

    while !tasks.is_empty() {
        // The pivot has aged out of what peers will serve. Roll the flat state
        // forward before any further range request, so every later response
        // lands on a frontier the access lists have already covered.
        if network.pivot_is_stale(&pivot) {
            let refresh_start = Instant::now();
            drain_workers(
                network,
                &mut workers,
                &mut tasks,
                &mut writer,
                cursor,
                code_hash_collector,
                diagnostics,
                progress,
            )
            .await?;
            // Batches the drain finished are committed now, at the pivot they
            // were served at; abandoning them would throw away work that is
            // complete and re-request it at the next pivot.
            commit_ready_batches(
                &mut tasks,
                &mut writer,
                flat,
                cursor,
                &accounts_dir,
                &storages_dir,
                progress,
                diagnostics,
            )
            .await?;
            // Every slot the cursor counts as served has to be readable before
            // an access list patches it.
            publish(&mut writer, flat, &accounts_dir, &storages_dir).await?;

            // Fetching the new pivot's headers is part of moving the pivot, not
            // a header download of its own.
            METRICS.current_step.set(CurrentStepValue::Snap2CatchUp);
            let next = network.next_pivot(&pivot).await?;
            if catch_up_exceeds_retention(&pivot, &next) {
                // caps/snap.md: past the retention window the access lists the
                // catch-up needs are gone, and the node "must discard partial
                // state and restart synchronization".
                warn!(
                    from = pivot.number,
                    to = next.number,
                    "snap/2 catch-up gap exceeds BAL retention; discarding partial state"
                );
                return Err(SyncError::Snap2CatchUpStalled(
                    pivot.number,
                    "gap exceeds BAL retention".to_string(),
                ));
            }
            network.catch_up(flat, cursor, &pivot, &next).await?;
            pivot = next;
            METRICS
                .snap2_pivot_block
                .store(pivot.number, Ordering::Relaxed);
            METRICS
                .current_step
                .set(CurrentStepValue::Snap2DownloadingState);

            // The roots the outstanding storage would verify against belong to
            // the old pivot, and the batches they came from are abandoned.
            for task in tasks.values_mut() {
                task.abandon_batch();
            }
            progress.exclude(refresh_start.elapsed());
            continue;
        }

        let mut progressed = false;
        while let Some(response) = workers.try_next() {
            if handle_response(
                network,
                response,
                &mut tasks,
                &mut writer,
                cursor,
                code_hash_collector,
                diagnostics,
                progress,
            )
            .await?
            {
                progress.record_useful();
            }
            progressed = true;
        }

        if writer.is_full() {
            writer.flush()?;
        }

        // A frontier only moves once the leaves behind it are readable, or an
        // access list gated on it would patch keys the flat state does not hold
        // yet.
        if commit_ready_batches(
            &mut tasks,
            &mut writer,
            flat,
            cursor,
            &accounts_dir,
            &storages_dir,
            progress,
            diagnostics,
        )
        .await?
        {
            continue;
        }

        if progress.idle() >= STALL_TIMEOUT {
            // No peer has served anything that moved the download for long
            // enough that none is serving usefully. Retrying forever is
            // indistinguishable from a slow sync and never resolves, so
            // surface it: the caller discards the partial state and the next
            // cycle picks a fresh pivot and peer set.
            log_endgame(&tasks, cursor, progress, &workers);
            return Err(SyncError::Snap2DownloadStalled(
                pivot.number,
                format!(
                    "no verified progress for {}s with {} ranges outstanding",
                    STALL_TIMEOUT.as_secs(),
                    tasks.len()
                ),
            ));
        }
        if tasks.len() <= ENDGAME_RANGES && progress.last_heartbeat.elapsed() >= HEARTBEAT_INTERVAL
        {
            log_endgame(&tasks, cursor, progress, &workers);
            progress.last_heartbeat = Instant::now();
        }

        let scheduled = schedule(network, &mut tasks, &pivot, &mut workers, &mut turn).await?;
        if !scheduled && !progressed {
            // Everything is out with a peer, or no peer is free.
            let wait_start = std::time::Instant::now();
            tokio::time::sleep(Duration::from_millis(10)).await;
            SNAP_TELEMETRY.record_wait_peer(wait_start.elapsed());
        }
    }

    publish(&mut writer, flat, &accounts_dir, &storages_dir).await?;
    crate::sync::remove_dir_under_cycle_barrier_cancellable(accounts_dir, cancel_token.clone())
        .await?;
    crate::sync::remove_dir_under_cycle_barrier_cancellable(storages_dir, cancel_token.clone())
        .await?;
    let finished = Some(SystemTime::now());
    *METRICS.account_tries_download_end_time.lock().await = finished;
    *METRICS.storage_tries_download_end_time.lock().await = finished;

    info!(
        block = pivot.number,
        verified_slots = progress.verified_slots,
        completed_contracts = progress.completed_contracts,
        committed_accounts = progress.committed_accounts,
        "snap/2 state download complete, pivot frozen"
    );
    Ok(pivot)
}

/// Report a download attempt as the current step, with its counters starting
/// from zero: a retry starts over with an empty flat state, so totals carried
/// from a discarded attempt would overstate what is on disk.
#[allow(clippy::as_conversions)]
async fn begin_download_metrics(pivot: &BlockHeader, ranges: usize) {
    METRICS.downloaded_account_tries.store(0, Ordering::Relaxed);
    METRICS.storage_leaves_downloaded.reset();
    METRICS
        .snap2_ranges_total
        .store(ranges as u64, Ordering::Relaxed);
    METRICS
        .snap2_ranges_remaining
        .store(ranges as u64, Ordering::Relaxed);
    METRICS
        .snap2_pivot_block
        .store(pivot.number, Ordering::Relaxed);
    let started = Some(SystemTime::now());
    *METRICS.account_tries_download_start_time.lock().await = started;
    *METRICS.storage_tries_download_start_time.lock().await = started;
    *METRICS.account_tries_download_end_time.lock().await = None;
    *METRICS.storage_tries_download_end_time.lock().await = None;
    // Last, so the progress report sees the step only once the counters it
    // reads have been reset for this attempt.
    METRICS
        .current_step
        .set(CurrentStepValue::Snap2DownloadingState);
}

/// Make everything buffered readable through the flat state.
async fn publish(
    writer: &mut ChunkWriter,
    flat: &FlatState,
    accounts_dir: &Path,
    storages_dir: &Path,
) -> Result<(), SyncError> {
    writer.flush()?;
    let absorb_start = std::time::Instant::now();
    flat.absorb_account_chunks(accounts_dir).await?;
    flat.absorb_storage_chunks(storages_dir).await?;
    SNAP_TELEMETRY.record_disk_write(absorb_start.elapsed());
    Ok(())
}

/// Move the frontier of every range whose batch is complete, returning
/// whether any did.
///
/// The batch's account leaves join the flat state here, together with the
/// frontier move, and a range served to its end is dropped: left in place it
/// would request a span past its own last hash, and the cursor would apply
/// that to the range after it.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::too_many_arguments
)]
async fn commit_ready_batches(
    tasks: &mut BTreeMap<RangeId, RangeTask>,
    writer: &mut ChunkWriter,
    flat: &FlatState,
    cursor: &mut DownloadCursor,
    accounts_dir: &Path,
    storages_dir: &Path,
    progress: &mut Progress,
    diagnostics: &Arc<tokio::sync::RwLock<SyncDiagnostics>>,
) -> Result<bool, SyncError> {
    if !tasks.values().any(RangeTask::batch_ready) {
        return Ok(false);
    }
    let mut committed = 0;
    for task in tasks.values_mut().filter(|task| task.batch_ready()) {
        committed += task.pending_accounts.len() as u64;
        writer.accounts.append(&mut task.pending_accounts);
    }
    publish(writer, flat, accounts_dir, storages_dir).await?;
    progress.committed_accounts += committed;
    METRICS
        .downloaded_account_tries
        .fetch_add(committed, Ordering::Relaxed);
    for task in tasks.values_mut() {
        if !task.batch_ready() {
            continue;
        }
        let Some(served_through) = task.served_through.take() else {
            continue;
        };
        cursor.advance_accounts(served_through);
        // Reaching the range's end finishes it. Without this the range
        // would keep requesting a span that starts past its own last
        // hash and never complete.
        task.accounts_done = served_through >= task.last;
        match next_hash(served_through) {
            Some(next) => task.next = next,
            // Served through the top of the whole hash space.
            None => task.accounts_done = true,
        }
    }
    tasks.retain(|_, task| !task.is_complete());
    METRICS
        .snap2_ranges_remaining
        .store(tasks.len() as u64, Ordering::Relaxed);
    diagnostics
        .write()
        .await
        .phase_progress
        .insert("snap2_ranges_remaining".to_string(), tasks.len() as u64);
    progress.record_account_commit();
    Ok(true)
}

/// Hand out as much work as there are free peers for, returning whether
/// anything was scheduled.
///
/// Ranges take turns, starting after the last one handed work in the previous
/// pass. Starting from the first range every time would hand a slow range
/// every peer that frees up, pass after pass, while the ranges after it wait.
///
/// Only the first [`MAX_ACTIVE_RANGES`] ranges left take turns. A range past
/// them gets no work until one of them completes and makes room.
#[allow(clippy::arithmetic_side_effects)]
async fn schedule<N: SnapNetwork>(
    network: &mut N,
    tasks: &mut BTreeMap<RangeId, RangeTask>,
    pivot: &BlockHeader,
    workers: &mut Workers,
    turn: &mut RangeId,
) -> Result<bool, SyncError> {
    let mut scheduled = false;
    // Range ids are handed out once, in order, and a range leaves `tasks` only
    // when `commit_ready_batches` drops it as complete; no id is ever added
    // back. So a range that enters the window stays in it until it completes,
    // and a range with a batch open is never left out.
    let window: Vec<RangeId> = tasks.keys().copied().take(MAX_ACTIVE_RANGES).collect();
    let (before_turn, from_turn) = window.split_at(window.partition_point(|&id| id < *turn));
    let order = from_turn.iter().chain(before_turn).copied();

    for index in order {
        let Some(task) = tasks.get_mut(&index) else {
            continue;
        };
        // Storage first: it is what holds a range back from advancing.
        while !task.awaiting_storage.is_empty() {
            let Some(peer) = network.select_peer().await? else {
                return Ok(scheduled);
            };
            let Some(batch) = next_storage_batch(task, N::storage_batch_size(&peer)) else {
                break;
            };

            task.storage_inflight += 1;
            scheduled = true;
            *turn = index.saturating_add(1);

            let peer_id = N::peer_id(&peer);
            let accounts: Vec<H256> = batch.iter().map(|((account, _), _)| *account).collect();
            let roots: Vec<H256> = batch.iter().map(|(_, work)| work.root).collect();
            // A batch is either one interval of one contract, or whole
            // contracts sharing a request for their entire slot space.
            let (start, limit) = match batch.as_slice() {
                [(_, work)] => (work.next, work.last),
                _ => (H256::zero(), HASH_MAX),
            };
            let fetch = N::fetch_storage(peer, pivot.clone(), accounts.clone(), start, limit);
            workers.spawn(
                Dispatched {
                    range: index,
                    peer_id,
                    work: DispatchedWork::Storage(batch),
                },
                async move {
                    let (reply, rtt) = fetch.await;
                    WorkerOutput::Storage(verify_storage_ranges(
                        peer_id, accounts, &roots, start, limit, reply, rtt,
                    ))
                },
            );
        }

        // One batch at a time: the next account request may only go out once
        // this range's frontier has caught up to the last one, or the two
        // batches would overlap in the window the catch-up gate reads.
        if task.accounts_done || task.accounts_inflight || task.served_through.is_some() {
            continue;
        }
        let Some(peer) = network.select_peer().await? else {
            return Ok(scheduled);
        };
        task.accounts_inflight = true;
        scheduled = true;
        *turn = index.saturating_add(1);

        let peer_id = N::peer_id(&peer);
        let state_root = pivot.state_root;
        let (start, end) = (task.next, task.last);
        let fetch = N::fetch_accounts(peer, pivot.clone(), start, end);
        workers.spawn(
            Dispatched {
                range: index,
                peer_id,
                work: DispatchedWork::Accounts,
            },
            async move {
                let (reply, rtt) = fetch.await;
                WorkerOutput::Accounts(verify_account_range(
                    peer_id, state_root, start, end, reply, rtt,
                ))
            },
        );
    }

    Ok(scheduled)
}

/// Take the next storage work to request.
///
/// A request carries one slot interval for the whole batch, so a contract
/// resuming part-way through its slots, or one interval of a contract split
/// into several, goes out on its own; contracts wanting their whole slot space
/// are batched up to the selected peer's adaptive `batch_size`.
fn next_storage_batch(
    task: &mut RangeTask,
    batch_size: usize,
) -> Option<Vec<(StorageKey, StorageWork)>> {
    let interval = task
        .awaiting_storage
        .iter()
        .find(|(_, work)| !work.is_whole())
        .map(|(key, work)| (*key, *work));
    if let Some((key, work)) = interval {
        task.awaiting_storage.remove(&key);
        return Some(vec![(key, work)]);
    }

    let batch: Vec<(StorageKey, StorageWork)> = task
        .awaiting_storage
        .iter()
        .take(batch_size.max(1))
        .map(|(key, work)| (*key, *work))
        .collect();
    if batch.is_empty() {
        return None;
    }
    for (key, _) in &batch {
        task.awaiting_storage.remove(key);
    }
    Some(batch)
}

/// Split the slots from `next` to the top of the space into up to `count`
/// adjacent, non-overlapping intervals. A span too small to split stays whole.
fn partition_slot_space(next: H256, count: usize) -> Vec<HashRange> {
    let start = next.into_uint();
    // The number of slots after `next`, so every part but the last spans
    // exactly `width` slots and the last takes the rest.
    let width = U256::MAX
        .checked_sub(start)
        .and_then(|after| after.checked_div(U256::from(count.max(1))))
        .unwrap_or_default();
    let Some(width_less_one) = width.checked_sub(U256::one()) else {
        // Fewer slots left than parts: not worth splitting.
        return vec![HashRange::new(next, HASH_MAX)];
    };
    let mut ranges = Vec::with_capacity(count);
    let mut lower = start;
    for _ in 1..count {
        let (Some(following), Some(upper)) =
            (lower.checked_add(width), lower.checked_add(width_less_one))
        else {
            break;
        };
        ranges.push(HashRange::new(
            H256::from_uint(&lower),
            H256::from_uint(&upper),
        ));
        lower = following;
    }
    ranges.push(HashRange::new(H256::from_uint(&lower), HASH_MAX));
    ranges
}

/// Fold one worker's answer back into its range, returning whether it moved
/// the download forward.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::too_many_arguments
)]
async fn handle_response<N: SnapNetwork>(
    network: &N,
    response: Response,
    tasks: &mut BTreeMap<RangeId, RangeTask>,
    writer: &mut ChunkWriter,
    cursor: &mut DownloadCursor,
    code_hash_collector: &mut CodeHashCollector,
    diagnostics: &Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    progress: &mut Progress,
) -> Result<bool, SyncError> {
    match response {
        Response::Accounts { range, outcome } => {
            let Some(task) = tasks.get_mut(&range) else {
                return Ok(false);
            };
            task.accounts_inflight = false;
            if let Some(failure) = outcome.failure {
                network.record(
                    outcome.peer_id,
                    PeerVerdict::Failed {
                        failure,
                        rtt: outcome.rtt,
                    },
                );
                diagnostics.write().await.snap2_ranges_unverified += 1;
                return Ok(false);
            }
            network.record(
                outcome.peer_id,
                PeerVerdict::Served {
                    verified_bytes: outcome.verified_bytes,
                    rtt: outcome.rtt,
                },
            );
            SNAP_TELEMETRY.record_verified_network_bytes(outcome.verified_bytes);
            diagnostics.write().await.snap2_ranges_served += 1;
            // A verified response holding no account inside this range means
            // the range is exhausted: every account the peer had from here on
            // belongs to a later range and was filtered out. Treat it as served
            // to the end, or the range is rescheduled forever and the frontier
            // never moves, while every response still verifies.
            let served_through = outcome
                .accounts
                .last()
                .map(|(account_hash, _)| *account_hash)
                .unwrap_or(task.last);

            for (account_hash, account) in &outcome.accounts {
                if account.code_hash != *EMPTY_KECCAK_HASH {
                    code_hash_collector.add(account.code_hash);
                    code_hash_collector.flush_if_needed().await?;
                }
                if account.storage_root == *EMPTY_TRIE_HASH {
                    // A contract whose slots were all cleared since an earlier
                    // pivot served part of them has nothing left to fetch: the
                    // catch-up deleted the part already served, and the rest
                    // is gone. Its open slot ranges would otherwise outlive
                    // the download.
                    if cursor.storage_ranges(*account_hash).is_some() {
                        cursor.complete_storage(*account_hash);
                    }
                    continue;
                }
                // A contract part-way through its slots resumes every interval
                // the cursor still holds open, against the root this pivot
                // just served.
                match cursor.storage_ranges(*account_hash) {
                    Some(ranges) => {
                        for range in ranges {
                            task.awaiting_storage.insert(
                                (*account_hash, range.last),
                                StorageWork {
                                    root: account.storage_root,
                                    next: range.next,
                                    last: range.last,
                                },
                            );
                        }
                    }
                    None if cursor.is_storage_complete(*account_hash) => continue,
                    None => {
                        task.awaiting_storage.insert(
                            (*account_hash, HASH_MAX),
                            StorageWork::whole(account.storage_root),
                        );
                    }
                }
            }
            task.pending_accounts.extend(outcome.accounts);

            // The frontier moves to here once this batch's storage is in. A
            // response that ends the range still has to wait for that, so the
            // range is only marked done after the commit.
            let through = if outcome.remaining.is_some() {
                served_through
            } else {
                task.last
            };
            task.served_through = Some(through);
            debug_assert!(
                through >= task.next || task.next > task.last,
                "frontier must not move backwards"
            );
            // A batch served again after a pivot move reaches no further than
            // before; counting it would let a range whose storage never comes
            // in look busy at every move. Its commit, if it gets there, counts.
            let reached_further = task.high_water.is_none_or(|reached| through > reached);
            if reached_further {
                task.high_water = Some(through);
            }
            Ok(reached_further)
        }
        Response::Storage {
            range,
            requested,
            outcome,
        } => {
            let Some(task) = tasks.get_mut(&range) else {
                return Ok(false);
            };
            task.storage_inflight = task.storage_inflight.saturating_sub(1);

            if let Some(failure) = outcome.failure {
                // Nothing usable came back; every interval in the batch is
                // still owed. Score the peer for the same reason as above.
                network.record(
                    outcome.peer_id,
                    PeerVerdict::Failed {
                        failure,
                        rtt: outcome.rtt,
                    },
                );
                let requeued = requested.len() as u64;
                task.awaiting_storage.extend(requested);
                let mut diag = diagnostics.write().await;
                diag.snap2_ranges_unverified += 1;
                diag.snap2_storage_requeued += requeued;
                return Ok(false);
            }
            network.record(
                outcome.peer_id,
                PeerVerdict::Served {
                    verified_bytes: outcome.verified_bytes,
                    rtt: outcome.rtt,
                },
            );
            SNAP_TELEMETRY.record_verified_network_bytes(outcome.verified_bytes);
            {
                let mut diag = diagnostics.write().await;
                diag.snap2_ranges_served += 1;
                diag.snap2_storage_requeued += outcome.unserved.len() as u64;
                diag.snap2_storage_partial += outcome
                    .served
                    .iter()
                    .filter(|served| served.remaining.is_some())
                    .count() as u64;
            }

            // A request never names the same contract twice.
            let mut owed: BTreeMap<H256, (StorageKey, StorageWork)> = requested
                .into_iter()
                .map(|(key, work)| (key.0, (key, work)))
                .collect();
            let mut advanced = false;
            for served in outcome.served {
                let account_hash = served.account_hash;
                let Some((key, work)) = owed.remove(&account_hash) else {
                    continue;
                };
                let served_through = served.slots.last().map(|(slot_hash, _)| *slot_hash);
                SNAP_TELEMETRY.record_storage_batch_verified(served.slots.len(), 1, 0);
                METRICS
                    .storage_leaves_downloaded
                    .inc_by(served.slots.len() as u64);
                progress.verified_slots += served.slots.len() as u64;
                writer.push_storages(account_hash, served.slots);

                match served.remaining {
                    // Part of the interval came in.
                    Some(next) if next > work.next => {
                        advanced = true;
                        // Only a contract the cursor holds no slot ranges for
                        // is split. Once split it stays in its intervals: the
                        // last one left, however much it holds, pages in on
                        // its own rather than splitting again.
                        let unsplit =
                            work.last == HASH_MAX && cursor.storage_ranges(account_hash).is_none();
                        if unsplit {
                            // The rest of the contract is too large for one
                            // response: split it so its intervals go to
                            // several peers at once.
                            let intervals =
                                partition_slot_space(next, LARGE_CONTRACT_STORAGE_PARTITIONS);
                            for interval in &intervals {
                                task.awaiting_storage.insert(
                                    (account_hash, interval.last),
                                    StorageWork {
                                        root: work.root,
                                        next: interval.next,
                                        last: interval.last,
                                    },
                                );
                            }
                            cursor.open_storage_ranges(account_hash, intervals);
                        } else {
                            if let Some(through) = served_through {
                                cursor.advance_storage_range(account_hash, key.1, through);
                            }
                            task.awaiting_storage
                                .insert(key, StorageWork { next, ..work });
                        }
                    }
                    // Verified, but not past where the interval stood: still
                    // owed exactly as it was.
                    Some(_) => {
                        task.awaiting_storage.insert(key, work);
                    }
                    // The interval is served to its end, possibly by a proof
                    // that nothing is left in it.
                    None => {
                        advanced = true;
                        if cursor.storage_ranges(account_hash).is_some() {
                            cursor.complete_storage_range(account_hash, key.1);
                        } else {
                            cursor.complete_storage(account_hash);
                        }
                        if cursor.is_storage_complete(account_hash) {
                            progress.completed_contracts += 1;
                        }
                    }
                }
            }
            // The tail the peer truncated is simply owed again.
            task.awaiting_storage.extend(owed.into_values());
            Ok(advanced)
        }
    }
}

/// Collect every outstanding answer before the pivot changes under them.
///
/// Requests time out on their own, so this normally ends within one request
/// timeout. Anything still out after [`DRAIN_TIMEOUT`] is abandoned and
/// answered with a [`RangeFailure::WorkerTerminated`], within
/// [`ABORT_GRACE`] more, so the drain ends with every range's in-flight count
/// back at zero either way.
#[allow(clippy::too_many_arguments)]
async fn drain_workers<N: SnapNetwork>(
    network: &N,
    workers: &mut Workers,
    tasks: &mut BTreeMap<RangeId, RangeTask>,
    writer: &mut ChunkWriter,
    cursor: &mut DownloadCursor,
    code_hash_collector: &mut CodeHashCollector,
    diagnostics: &Arc<tokio::sync::RwLock<SyncDiagnostics>>,
    progress: &mut Progress,
) -> Result<(), SyncError> {
    let deadline = Instant::now()
        .checked_add(DRAIN_TIMEOUT)
        .unwrap_or_else(Instant::now);
    let mut abandoned: Option<std::vec::IntoIter<Response>> = None;
    loop {
        let response = if let Some(rest) = abandoned.as_mut() {
            match rest.next() {
                Some(response) => response,
                None => break,
            }
        } else {
            match tokio::time::timeout_at(deadline, workers.next()).await {
                Ok(Some(response)) => response,
                Ok(None) => break,
                Err(_elapsed) => {
                    warn!(
                        outstanding = workers.len(),
                        "snap/2 requests outlived the pivot drain; abandoning them"
                    );
                    abandoned = Some(workers.abandon(ABORT_GRACE).await.into_iter());
                    continue;
                }
            }
        };
        if handle_response(
            network,
            response,
            tasks,
            writer,
            cursor,
            code_hash_collector,
            diagnostics,
            progress,
        )
        .await?
        {
            progress.record_useful();
        }
    }
    debug_assert!(
        tasks
            .values()
            .all(|task| !task.accounts_inflight && task.storage_inflight == 0),
        "every request out with a peer must have answered"
    );
    Ok(())
}

/// Say where the download stands: which ranges and contracts are left, how
/// much of them is open, and how long since anything moved.
#[allow(clippy::arithmetic_side_effects)]
fn log_endgame(
    tasks: &BTreeMap<RangeId, RangeTask>,
    cursor: &DownloadCursor,
    progress: &Progress,
    workers: &Workers,
) {
    /// Enough contracts to name the ones holding the download open.
    const MAX_CONTRACTS_LOGGED: usize = 4;

    let mut contracts: Vec<H256> = tasks
        .values()
        .flat_map(|task| task.awaiting_storage.keys().map(|(account, _)| *account))
        .chain(workers.owners.values().flat_map(|dispatched| {
            match &dispatched.work {
                DispatchedWork::Storage(requested) => requested
                    .iter()
                    .map(|((account, _), _)| *account)
                    .collect::<Vec<_>>(),
                DispatchedWork::Accounts => Vec::new(),
            }
        }))
        .collect();
    contracts.sort_unstable();
    contracts.dedup();
    let open_intervals: usize = contracts
        .iter()
        .map(|account| {
            cursor
                .storage_ranges(*account)
                .map_or(0, <[HashRange]>::len)
        })
        .sum();
    let range_ids: Vec<RangeId> = tasks.keys().copied().collect();
    let accounts_inflight = tasks.values().filter(|task| task.accounts_inflight).count();
    let storage_inflight: usize = tasks.values().map(|task| task.storage_inflight).sum();
    let shown: Vec<String> = contracts
        .iter()
        .take(MAX_CONTRACTS_LOGGED)
        .map(|account| format!("{account:#x}"))
        .collect();
    info!(
        ranges = tasks.len(),
        ?range_ids,
        contracts = contracts.len(),
        active_contracts = ?shown,
        open_intervals,
        verified_slots = progress.verified_slots,
        idle_secs = progress.idle().as_secs(),
        since_account_commit_secs = progress.last_account_commit.elapsed().as_secs(),
        accounts_inflight,
        storage_inflight,
        "snap/2 download: last ranges"
    );
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    use ethrex_rlp::decode::RLPDecode;
    use tokio::sync::{OwnedSemaphorePermit, Semaphore};

    use super::*;
    use crate::{
        rlpx::snap::{AccountRange, StorageRanges},
        sync::snap2::test_peer::{EmptyShape, State},
    };

    const SECOND: Duration = Duration::from_secs(1);

    /// What a scripted peer does with one request.
    #[derive(Clone, Copy, Debug)]
    enum Act {
        /// Answer from the state at the requested pivot.
        Serve,
        /// Fail the request without an answer.
        Fail(RangeFailure),
        /// Answer with nothing and no proof.
        EmptyWithoutProof,
        /// Answer with one value altered, so the proof no longer holds.
        Tamper,
        /// Panic in the worker task.
        Panic,
        /// Never answer.
        Hang,
    }

    #[derive(Clone, Copy, Debug)]
    struct Step {
        act: Act,
        delay: Duration,
    }

    fn serve(delay: Duration) -> Step {
        Step {
            act: Act::Serve,
            delay,
        }
    }

    /// One request, as the script sees it.
    struct Call {
        peer: usize,
        pivot: u64,
        storage: bool,
        /// How many requests of the same kind came before this one.
        nth: usize,
    }

    struct PeerSpec {
        /// Most accounts or slots served in one answer.
        budget: usize,
        empty: EmptyShape,
    }

    #[derive(Debug)]
    struct StorageRequest {
        pivot: u64,
        accounts: Vec<H256>,
        limit: H256,
    }

    /// What the scripted network observed.
    #[derive(Default)]
    struct Log {
        account_requests: Vec<(u64, H256)>,
        /// For each account request, how many storage requests came before it.
        storage_requests_before: Vec<usize>,
        storage_requests: Vec<StorageRequest>,
        /// Bounded single-contract requests out right now.
        open_intervals: BTreeSet<(H256, H256)>,
        /// A bounded request for an interval already out.
        overlaps: usize,
        /// Most bounded requests for one contract out at once.
        max_parallel_intervals: usize,
        empty_replies: usize,
        verdicts: Vec<PeerVerdict>,
    }

    struct World {
        chain: Vec<(BlockHeader, State)>,
        peers: Vec<PeerSpec>,
        script: Box<dyn Fn(&Call) -> Step + Send + Sync>,
        log: Mutex<Log>,
    }

    impl World {
        fn state_at(&self, pivot: u64) -> &State {
            &self
                .chain
                .iter()
                .find(|(header, _)| header.number == pivot)
                .expect("a scripted pivot")
                .1
        }
    }

    struct FakePeer {
        world: Arc<World>,
        index: usize,
        _permit: OwnedSemaphorePermit,
    }

    /// What one catch-up saw of the cursor.
    struct CatchUpSeen {
        fetched_accounts: Vec<H256>,
        open_intervals: BTreeMap<H256, usize>,
    }

    /// A network of scripted peers over a scripted chain. Each peer serves one
    /// request at a time.
    struct FakeNetwork {
        world: Arc<World>,
        permits: Vec<Arc<Semaphore>>,
        next_peer: usize,
        started: Instant,
        /// How long after the start each pivot of the chain goes stale.
        stale_after: Vec<Duration>,
        catch_up_delay: Duration,
        catch_ups: Vec<CatchUpSeen>,
    }

    impl FakeNetwork {
        fn new(
            chain: Vec<State>,
            peers: Vec<PeerSpec>,
            script: impl Fn(&Call) -> Step + Send + Sync + 'static,
        ) -> Self {
            let chain = chain
                .into_iter()
                .enumerate()
                .map(|(number, state)| {
                    let header = BlockHeader {
                        number: number as u64,
                        state_root: state.state_root(),
                        ..Default::default()
                    };
                    (header, state)
                })
                .collect();
            let permits = peers.iter().map(|_| Arc::new(Semaphore::new(1))).collect();
            Self {
                world: Arc::new(World {
                    chain,
                    peers,
                    script: Box::new(script),
                    log: Mutex::new(Log::default()),
                }),
                permits,
                next_peer: 0,
                started: Instant::now(),
                stale_after: Vec::new(),
                catch_up_delay: Duration::ZERO,
                catch_ups: Vec::new(),
            }
        }

        fn header(&self, number: usize) -> BlockHeader {
            self.world.chain[number].0.clone()
        }

        fn log(&self) -> std::sync::MutexGuard<'_, Log> {
            self.world.log.lock().expect("log")
        }
    }

    impl SnapNetwork for FakeNetwork {
        type Peer = FakePeer;

        fn peer_id(peer: &Self::Peer) -> H256 {
            H256::from_low_u64_be(peer.index as u64 + 1)
        }

        fn storage_batch_size(_peer: &Self::Peer) -> usize {
            8
        }

        async fn select_peer(&mut self) -> Result<Option<Self::Peer>, SyncError> {
            let count = self.permits.len();
            for offset in 0..count {
                let index = (self.next_peer + offset) % count;
                if let Ok(permit) = Arc::clone(&self.permits[index]).try_acquire_owned() {
                    self.next_peer = (index + 1) % count;
                    return Ok(Some(FakePeer {
                        world: Arc::clone(&self.world),
                        index,
                        _permit: permit,
                    }));
                }
            }
            Ok(None)
        }

        async fn fetch_accounts(
            peer: Self::Peer,
            pivot: BlockHeader,
            start: H256,
            end: H256,
        ) -> (AccountReply, Duration) {
            let world = Arc::clone(&peer.world);
            let step = {
                let mut log = world.log.lock().expect("log");
                let nth = log.account_requests.len();
                log.account_requests.push((pivot.number, start));
                let before = log.storage_requests.len();
                log.storage_requests_before.push(before);
                (world.script)(&Call {
                    peer: peer.index,
                    pivot: pivot.number,
                    storage: false,
                    nth,
                })
            };
            tokio::time::sleep(step.delay).await;
            let budget = world.peers[peer.index].budget;
            let state = world.state_at(pivot.number);
            let reply = match step.act {
                Act::Serve => Ok(state.serve_accounts(start, end, budget)),
                Act::Fail(failure) => Err(failure),
                Act::EmptyWithoutProof => Ok(AccountRange {
                    id: 0,
                    accounts: Vec::new(),
                    proof: Vec::new(),
                }),
                Act::Tamper => {
                    let mut reply = state.serve_accounts(start, end, budget);
                    if let Some(unit) = reply.accounts.first_mut() {
                        unit.account.balance += U256::one();
                    }
                    Ok(reply)
                }
                Act::Panic => panic!("scripted worker panic"),
                Act::Hang => std::future::pending().await,
            };
            drop(peer);
            (reply, step.delay)
        }

        async fn fetch_storage(
            peer: Self::Peer,
            pivot: BlockHeader,
            accounts: Vec<H256>,
            start: H256,
            limit: H256,
        ) -> (StorageReply, Duration) {
            let world = Arc::clone(&peer.world);
            let interval = match accounts.as_slice() {
                [account] if !start.is_zero() || limit != HASH_MAX => Some((*account, limit)),
                _ => None,
            };
            let step = {
                let mut log = world.log.lock().expect("log");
                let nth = log.storage_requests.len();
                log.storage_requests.push(StorageRequest {
                    pivot: pivot.number,
                    accounts: accounts.clone(),
                    limit,
                });
                if let Some((account, limit)) = interval {
                    if !log.open_intervals.insert((account, limit)) {
                        log.overlaps += 1;
                    }
                    let parallel = log
                        .open_intervals
                        .iter()
                        .filter(|(open, _)| *open == account)
                        .count();
                    log.max_parallel_intervals = log.max_parallel_intervals.max(parallel);
                }
                (world.script)(&Call {
                    peer: peer.index,
                    pivot: pivot.number,
                    storage: true,
                    nth,
                })
            };
            tokio::time::sleep(step.delay).await;
            if let Some(key) = interval {
                world.log.lock().expect("log").open_intervals.remove(&key);
            }
            let spec = &world.peers[peer.index];
            let state = world.state_at(pivot.number);
            let reply = match step.act {
                Act::Serve => {
                    let reply =
                        state.serve_storage(&accounts, start, limit, spec.budget, spec.empty);
                    if reply.slots.iter().all(Vec::is_empty) {
                        world.log.lock().expect("log").empty_replies += 1;
                    }
                    Ok(reply)
                }
                Act::Fail(failure) => Err(failure),
                Act::EmptyWithoutProof => Ok(StorageRanges {
                    id: 0,
                    slots: Vec::new(),
                    proof: Vec::new(),
                }),
                Act::Tamper => {
                    let mut reply =
                        state.serve_storage(&accounts, start, limit, spec.budget, spec.empty);
                    if let Some(slot) = reply.slots.first_mut().and_then(|s| s.first_mut()) {
                        slot.data += U256::one();
                    }
                    Ok(reply)
                }
                Act::Panic => panic!("scripted worker panic"),
                Act::Hang => std::future::pending().await,
            };
            drop(peer);
            (reply, step.delay)
        }

        fn record(&self, _peer_id: H256, verdict: PeerVerdict) {
            self.log().verdicts.push(verdict);
        }

        fn pivot_is_stale(&self, pivot: &BlockHeader) -> bool {
            self.stale_after
                .get(pivot.number as usize)
                .is_some_and(|after| self.started.elapsed() >= *after)
        }

        async fn next_pivot(&mut self, pivot: &BlockHeader) -> Result<BlockHeader, SyncError> {
            self.world
                .chain
                .get(pivot.number as usize + 1)
                .map(|(header, _)| header.clone())
                .ok_or(SyncError::NoBlockHeaders)
        }

        async fn catch_up(
            &mut self,
            flat: &FlatState,
            cursor: &DownloadCursor,
            from: &BlockHeader,
            to: &BlockHeader,
        ) -> Result<(), SyncError> {
            tokio::time::sleep(self.catch_up_delay).await;
            let (before, after) = (
                self.world.state_at(from.number),
                self.world.state_at(to.number),
            );
            roll_forward(flat, cursor, before, after);
            let fetched_accounts = after
                .accounts
                .keys()
                .chain(before.accounts.keys())
                .filter(|account| cursor.is_account_fetched(**account))
                .copied()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let open_intervals = before
                .slots
                .keys()
                .filter_map(|account| {
                    cursor
                        .storage_ranges(*account)
                        .map(|ranges| (*account, ranges.len()))
                })
                .collect();
            self.catch_ups.push(CatchUpSeen {
                fetched_accounts,
                open_intervals,
            });
            Ok(())
        }
    }

    /// Patch the flat state from `before` to `after` the way an access list
    /// does: only keys the download has already served, leaving storage roots
    /// as they are.
    fn roll_forward(flat: &FlatState, cursor: &DownloadCursor, before: &State, after: &State) {
        let contracts: BTreeSet<H256> = before
            .slots
            .keys()
            .chain(after.slots.keys())
            .copied()
            .collect();
        for account in contracts {
            let (old, new) = (before.slots.get(&account), after.slots.get(&account));
            let slots: BTreeSet<H256> = old
                .into_iter()
                .flatten()
                .chain(new.into_iter().flatten())
                .map(|(slot, _)| *slot)
                .collect();
            for slot in slots {
                let was = old
                    .and_then(|slots| slots.get(&slot))
                    .copied()
                    .unwrap_or_default();
                let is = new
                    .and_then(|slots| slots.get(&slot))
                    .copied()
                    .unwrap_or_default();
                if was == is || !cursor.is_storage_fetched(account, slot) {
                    continue;
                }
                if is.is_zero() {
                    flat.delete_slot(account, slot).expect("delete slot");
                } else {
                    flat.put_slot(account, slot, is).expect("put slot");
                }
            }
        }
        let accounts: BTreeSet<H256> = before
            .accounts
            .keys()
            .chain(after.accounts.keys())
            .copied()
            .collect();
        for account in accounts {
            let (was, is) = (before.accounts.get(&account), after.accounts.get(&account));
            if was == is || !cursor.is_account_fetched(account) {
                continue;
            }
            match is {
                Some(state) => flat.put_account(account, state).expect("put account"),
                None => flat.delete_account(account).expect("delete account"),
            }
        }
    }

    /// The flat state holds exactly `state`'s accounts and slots. Storage
    /// roots are not compared: the reconstruction recomputes them.
    fn assert_flat_matches(flat: &FlatState, state: &State) {
        let accounts: BTreeMap<H256, AccountState> = flat
            .iter_accounts()
            .map(|entry| {
                let (hash, encoded) = entry.expect("account");
                (
                    hash,
                    AccountState::decode(&encoded).expect("decode account"),
                )
            })
            .collect();
        assert_eq!(
            accounts.keys().collect::<Vec<_>>(),
            state.accounts.keys().collect::<Vec<_>>(),
            "accounts in the flat state"
        );
        for (hash, expected) in &state.accounts {
            let got = accounts[hash];
            assert_eq!(
                (got.nonce, got.balance, got.code_hash),
                (expected.nonce, expected.balance, expected.code_hash),
                "account {hash:?}"
            );
            let slots: BTreeMap<H256, U256> = flat
                .iter_slots(*hash)
                .map(|entry| {
                    let (slot, encoded) = entry.expect("slot");
                    (slot, U256::decode(&encoded).expect("decode slot"))
                })
                .collect();
            assert_eq!(
                slots,
                state.slots.get(hash).cloned().unwrap_or_default(),
                "slots of {hash:?}"
            );
        }
    }

    /// What a download runs against, kept alive for the test's assertions.
    struct Harness {
        dir: tempfile::TempDir,
        flat: FlatState,
        collector: CodeHashCollector,
        diagnostics: Arc<tokio::sync::RwLock<SyncDiagnostics>>,
        cursor: DownloadCursor,
        /// Account leaves the last run committed.
        committed_accounts: u64,
    }

    impl Harness {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let flat = FlatState::open(dir.path()).expect("flat state");
            let collector = CodeHashCollector::new(dir.path().join("code_hashes"));
            Self {
                dir,
                flat,
                collector,
                diagnostics: Arc::new(tokio::sync::RwLock::new(SyncDiagnostics::default())),
                cursor: DownloadCursor::new(1),
                committed_accounts: 0,
            }
        }

        async fn run(&mut self, network: &mut FakeNetwork) -> Result<BlockHeader, SyncError> {
            let pivot = network.header(0);
            let cancel_token = tokio_util::sync::CancellationToken::new();
            let mut progress = Progress::new();
            let result = download_state_via(
                network,
                &self.flat,
                &mut self.cursor,
                pivot,
                &mut self.collector,
                self.dir.path(),
                &self.diagnostics,
                &cancel_token,
                &mut progress,
            )
            .await;
            self.committed_accounts = progress.committed_accounts;
            result
        }
    }

    fn account(byte: u8) -> H256 {
        H256::repeat_byte(byte)
    }

    /// `count` slots spread evenly over the whole slot space.
    fn spread_slots(count: u64) -> Vec<(H256, U256)> {
        let step = U256::MAX / U256::from(count + 1);
        (1..=count)
            .map(|n| (H256::from_uint(&(step * U256::from(n))), U256::from(n)))
            .collect()
    }

    fn peers(count: usize, budget: usize) -> Vec<PeerSpec> {
        (0..count)
            .map(|index| PeerSpec {
                budget,
                empty: if index % 2 == 0 {
                    EmptyShape::NoList
                } else {
                    EmptyShape::EmptyList
                },
            })
            .collect()
    }

    /// The last range holding one contract far too large for a response SHALL
    /// keep downloading for as long as each page verifies and moves it on,
    /// well past the stall timeout, and finish with every slot in place.
    #[tokio::test(start_paused = true)]
    async fn a_large_contract_paging_in_for_minutes_does_not_stall() {
        let state = State::default()
            .with_account(account(0x10), 7)
            .with_contract(account(0x80), spread_slots(1_200))
            .with_account(account(0xf0), 9);
        // One peer, four slots a page, two seconds a page.
        let mut network = FakeNetwork::new(vec![state.clone()], peers(1, 4), |_| serve(2 * SECOND));
        let mut harness = Harness::new();

        let pivot = harness.run(&mut network).await.expect("download completes");

        assert_eq!(pivot.number, 0);
        assert!(
            network.started.elapsed() >= STALL_TIMEOUT + STALL_TIMEOUT / 2,
            "the download ran for {:?}, too short to prove anything",
            network.started.elapsed()
        );
        assert_flat_matches(&harness.flat, &state);
        assert!(harness.cursor.is_complete());
    }

    /// Requests that time out, come back empty without proof, or fail
    /// verification SHALL not count as progress: the download gives up after
    /// the stall timeout with the error that discards and restarts it.
    #[tokio::test(start_paused = true)]
    async fn answers_that_move_nothing_end_in_a_stall() {
        let state = State::default()
            .with_contract(account(0x40), spread_slots(16))
            .with_contract(account(0x80), spread_slots(16));
        let mut network = FakeNetwork::new(vec![state], peers(3, 64), |call| {
            if !call.storage {
                return serve(SECOND);
            }
            let act = match call.peer {
                0 => Act::Fail(RangeFailure::Timeout),
                1 => Act::EmptyWithoutProof,
                _ => Act::Tamper,
            };
            Step { act, delay: SECOND }
        });
        let mut harness = Harness::new();

        let result = harness.run(&mut network).await;

        assert!(
            matches!(result, Err(SyncError::Snap2DownloadStalled(0, _))),
            "{result:?}"
        );
        let elapsed = network.started.elapsed();
        assert!(elapsed >= STALL_TIMEOUT, "stalled after {elapsed:?}");
        assert!(
            elapsed < STALL_TIMEOUT + 10 * SECOND,
            "stalled after {elapsed:?}"
        );
        let log = network.log();
        assert!(log.storage_requests.len() > 100, "the download kept asking");
        for expected in [
            RangeFailure::Timeout,
            RangeFailure::EmptyWithoutProof,
            RangeFailure::InvalidProof,
        ] {
            assert!(
                log.verdicts.iter().any(|verdict| matches!(
                    verdict,
                    PeerVerdict::Failed { failure, .. } if *failure == expected
                )),
                "no {expected:?} was scored"
            );
        }
    }

    /// A contract too large for one response SHALL be split into intervals
    /// served concurrently and out of order, each holding only its own slots:
    /// an empty interval is closed by the proof past its end, the empty tail
    /// by a proof of absence. A pivot move in the middle SHALL keep every open
    /// interval and resume all of them at the new root, and the result SHALL
    /// hold the new pivot's slots exactly.
    #[tokio::test(start_paused = true)]
    async fn a_large_contract_is_split_and_survives_a_pivot_move() {
        let contract = account(0x80);
        let first: Vec<(H256, U256)> = (1..=8u64)
            .map(|n| (H256::from_low_u64_be(n), U256::from(n)))
            .collect();
        // Eight slots a page: the first page ends at slot 8 and the rest of
        // the space is split from slot 9 on.
        let intervals =
            partition_slot_space(H256::from_low_u64_be(9), LARGE_CONTRACT_STORAGE_PARTITIONS);
        assert_eq!(intervals.len(), LARGE_CONTRACT_STORAGE_PARTITIONS);
        let mut slots = first;
        for (index, interval) in intervals.iter().enumerate() {
            // Interval 4 stays empty, and so do the last two.
            if index == 4 || index >= 14 {
                continue;
            }
            let low = interval.next.into_uint();
            let step = (interval.last.into_uint() - low) / U256::from(41);
            for n in 1..=40u64 {
                slots.push((
                    H256::from_uint(&(low + step * U256::from(n))),
                    U256::from(index as u64 * 100 + n),
                ));
            }
        }
        let before = State::default()
            .with_account(account(0x10), 1)
            .with_contract(contract, slots.clone())
            .with_account(account(0xf0), 2);

        // At the next pivot a served slot changes, unserved ones change, one
        // is cleared, one appears, and an account's balance moves.
        let mut after = before.clone();
        let changed = after.slots.get_mut(&contract).expect("contract");
        changed.insert(H256::from_low_u64_be(3), U256::from(333));
        changed.insert(slots[100].0, U256::from(4_242));
        changed.remove(&slots[300].0);
        let low = intervals[9].next.into_uint();
        changed.insert(H256::from_uint(&(low + U256::from(7))), U256::from(77));
        after
            .accounts
            .get_mut(&account(0xf0))
            .expect("account")
            .balance = U256::from(3);
        let after = after.sealed();

        let mut network = FakeNetwork::new(vec![before, after.clone()], peers(3, 8), |call| {
            serve(Duration::from_secs([1, 3, 2][call.peer]))
        });
        network.stale_after = vec![12 * SECOND];
        network.catch_up_delay = 5 * SECOND;
        let mut harness = Harness::new();

        let pivot = harness.run(&mut network).await.expect("download completes");

        assert_eq!(pivot.number, 1);
        assert_flat_matches(&harness.flat, &after);
        assert!(harness.cursor.is_complete());

        let seen = &network.catch_ups;
        assert_eq!(seen.len(), 1);
        let open_at_move = seen[0].open_intervals.get(&contract).copied().unwrap_or(0);
        assert!(
            open_at_move >= 2,
            "the move came after the split: {open_at_move}"
        );
        let log = network.log();
        assert_eq!(log.overlaps, 0, "an interval was out twice at once");
        assert!(
            log.max_parallel_intervals >= 2,
            "intervals were served one at a time"
        );
        let resumed: BTreeSet<H256> = log
            .storage_requests
            .iter()
            .filter(|request| request.pivot == 1 && request.accounts == [contract])
            .map(|request| request.limit)
            .collect();
        assert!(
            resumed.len() >= open_at_move,
            "{} intervals were open at the move but only {} resumed",
            open_at_move,
            resumed.len()
        );
        assert!(
            log.storage_requests
                .iter()
                .any(|request| request.limit == intervals[4].last),
            "the empty middle interval was requested"
        );
        assert!(log.empty_replies >= 1, "the empty tail was proven absent");
    }

    /// Time spent moving the pivot SHALL not count as idle time: a download
    /// that sat without progress for most of the timeout, then spent a while
    /// catching up, resumes rather than stalling the moment it is back.
    #[tokio::test(start_paused = true)]
    async fn moving_the_pivot_does_not_count_toward_the_stall() {
        let state = State::default()
            .with_account(account(0x10), 1)
            .with_contract(account(0x80), spread_slots(8));
        let mut network =
            FakeNetwork::new(vec![state.clone(), state.clone()], peers(1, 64), |call| {
                if call.pivot == 0 {
                    Step {
                        act: Act::Fail(RangeFailure::Timeout),
                        delay: SECOND,
                    }
                } else {
                    serve(SECOND)
                }
            });
        network.stale_after = vec![290 * SECOND];
        network.catch_up_delay = 30 * SECOND;
        let mut harness = Harness::new();

        let pivot = harness.run(&mut network).await.expect("download completes");

        assert_eq!(pivot.number, 1);
        assert!(network.started.elapsed() >= 320 * SECOND);
        assert_flat_matches(&harness.flat, &state);
    }

    /// Idle time from before a pivot move SHALL still count after it: a move
    /// does not hand a download that is getting nowhere a fresh timeout.
    #[tokio::test(start_paused = true)]
    async fn idle_time_before_a_pivot_move_still_counts() {
        let state = State::default().with_contract(account(0x80), spread_slots(8));
        let mut network = FakeNetwork::new(vec![state.clone(), state], peers(1, 64), |_| Step {
            act: Act::Fail(RangeFailure::Timeout),
            delay: SECOND,
        });
        network.stale_after = vec![290 * SECOND];
        network.catch_up_delay = 30 * SECOND;
        let mut harness = Harness::new();

        let result = harness.run(&mut network).await;

        assert!(
            matches!(result, Err(SyncError::Snap2DownloadStalled(1, _))),
            "{result:?}"
        );
        let elapsed = network.started.elapsed();
        assert!(
            elapsed < 320 * SECOND + 30 * SECOND,
            "the move restarted the idle clock: stalled after {elapsed:?}"
        );
    }

    /// A batch the drain before a pivot move completes SHALL be committed at
    /// the pivot it was served at, before the catch-up, so the catch-up
    /// patches it and the range is not requested again.
    #[tokio::test(start_paused = true)]
    async fn a_batch_finished_by_the_drain_commits_before_the_move() {
        let before = State::default()
            .with_account(account(0x10), 1)
            .with_account(account(0x20), 2)
            .with_account(account(0x30), 3);
        let mut after = before.clone();
        after
            .accounts
            .get_mut(&account(0x20))
            .expect("account")
            .balance = U256::from(20);
        let mut network = FakeNetwork::new(vec![before, after.clone()], peers(1, 64), |_| {
            serve(5 * SECOND)
        });
        network.stale_after = vec![SECOND];
        let mut harness = Harness::new();

        let pivot = harness.run(&mut network).await.expect("download completes");

        assert_eq!(pivot.number, 1);
        assert_eq!(
            network.log().account_requests.len(),
            1,
            "the range was requested again"
        );
        let seen = &network.catch_ups;
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].fetched_accounts,
            vec![account(0x10), account(0x20), account(0x30)],
            "the catch-up ran before the batch was committed"
        );
        assert_flat_matches(&harness.flat, &after);
    }

    /// An account leaf from a batch abandoned at a pivot move SHALL not reach
    /// the flat state: if the account is gone at the new pivot, nothing would
    /// ever remove it. Nor SHALL it count as downloaded: the accounts counted
    /// are the ones committed, each once.
    #[tokio::test(start_paused = true)]
    async fn an_abandoned_batch_leaves_no_leaf_behind() {
        let gone = account(0x20);
        let contract = account(0x40);
        let before = State::default()
            .with_account(gone, 1)
            .with_contract(contract, spread_slots(64));
        let mut after = before.clone();
        after.accounts.remove(&gone);
        // Accounts come back quickly, storage slowly, a few slots at a time,
        // so the move lands while the batch still waits for its storage.
        let mut network = FakeNetwork::new(vec![before, after.clone()], peers(1, 8), |call| {
            serve(if call.storage { 4 * SECOND } else { SECOND })
        });
        network.stale_after = vec![3 * SECOND];
        let mut harness = Harness::new();

        let pivot = harness.run(&mut network).await.expect("download completes");

        assert_eq!(pivot.number, 1);
        assert!(
            harness.flat.get_account(gone).expect("read").is_none(),
            "a leaf from the abandoned batch survived"
        );
        assert_flat_matches(&harness.flat, &after);
        assert_eq!(
            harness.committed_accounts,
            after.accounts.len() as u64,
            "accounts counted"
        );
    }

    /// A contract whose slots are all cleared while it is part-way through
    /// SHALL have its open slot ranges retired when it is served again with
    /// an empty storage root, so the cursor completes with the download.
    #[tokio::test(start_paused = true)]
    async fn a_contract_emptied_across_a_move_retires_its_slot_ranges() {
        let contract = account(0x40);
        let before = State::default()
            .with_account(account(0x10), 1)
            .with_contract(contract, spread_slots(64));
        let mut after = before.clone();
        after.slots.insert(contract, BTreeMap::new());
        let after = after.sealed();
        assert_eq!(after.accounts[&contract].storage_root, *EMPTY_TRIE_HASH);
        let mut network = FakeNetwork::new(vec![before, after.clone()], peers(1, 8), |call| {
            serve(if call.storage { 2 * SECOND } else { SECOND })
        });
        network.stale_after = vec![6 * SECOND];
        let mut harness = Harness::new();

        let pivot = harness.run(&mut network).await.expect("download completes");

        assert_eq!(pivot.number, 1);
        assert!(
            network.catch_ups[0].open_intervals.contains_key(&contract),
            "the move came while the contract was part-way through"
        );
        assert!(harness.cursor.storage_ranges(contract).is_none());
        assert!(harness.cursor.is_complete());
        assert_flat_matches(&harness.flat, &after);
    }

    /// A worker task that panics SHALL answer as a failure for the work it
    /// held, so that work is requested again and the download finishes.
    #[tokio::test(start_paused = true)]
    async fn a_panicking_worker_is_retried() {
        let state = State::default()
            .with_account(account(0x10), 1)
            .with_contract(account(0x80), spread_slots(32));
        let mut network = FakeNetwork::new(vec![state.clone()], peers(2, 8), |call| {
            if call.storage && call.nth == 0 {
                Step {
                    act: Act::Panic,
                    delay: SECOND,
                }
            } else {
                serve(SECOND)
            }
        });
        let mut harness = Harness::new();

        tokio::time::timeout(60 * SECOND, harness.run(&mut network))
            .await
            .expect("the download must not hang on a dead worker")
            .expect("download completes");

        assert_flat_matches(&harness.flat, &state);
        assert!(
            network.log().verdicts.iter().any(|verdict| matches!(
                verdict,
                PeerVerdict::Failed {
                    failure: RangeFailure::WorkerTerminated,
                    ..
                }
            )),
            "the panic surfaced as a failure"
        );
    }

    /// A worker that panics, or never answers, while the download drains for
    /// a pivot move SHALL not hold the move up: the drain ends, a hung request
    /// is abandoned after the drain timeout, and the download finishes at the
    /// new pivot.
    #[tokio::test(start_paused = true)]
    async fn a_dead_or_hung_worker_does_not_hold_the_pivot_move() {
        for act in [Act::Panic, Act::Hang] {
            let state = State::default()
                .with_account(account(0x10), 1)
                .with_contract(account(0x80), spread_slots(32));
            let mut network = FakeNetwork::new(
                vec![state.clone(), state.clone()],
                peers(2, 8),
                move |call| {
                    if call.storage && call.pivot == 0 && call.nth == 0 {
                        Step { act, delay: SECOND }
                    } else {
                        serve(SECOND)
                    }
                },
            );
            // Stale while the first storage request is out.
            network.stale_after = vec![SECOND + SECOND / 2];
            let mut harness = Harness::new();

            tokio::time::timeout(120 * SECOND, harness.run(&mut network))
                .await
                .unwrap_or_else(|_| panic!("{act:?}: the pivot move hung"))
                .unwrap_or_else(|err| panic!("{act:?}: {err}"));

            assert_flat_matches(&harness.flat, &state);
            if matches!(act, Act::Hang) {
                assert!(network.started.elapsed() >= DRAIN_TIMEOUT);
            }
        }
    }

    /// A worker that does not stop when aborted, such as one busy verifying a
    /// response, SHALL not hold up the drain: past the grace it is dropped and
    /// answered for, so the work it held is owed again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worker_that_ignores_the_abort_is_answered_for_after_the_grace() {
        let mut workers = Workers::default();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        workers.spawn(
            Dispatched {
                range: 0,
                peer_id: H256::repeat_byte(1),
                work: DispatchedWork::Accounts,
            },
            async move {
                let _ = started_tx.send(());
                // Holds its thread, so the abort cannot stop it.
                std::thread::sleep(2 * SECOND);
                WorkerOutput::Accounts(AccountRangeOutcome::failed(
                    H256::repeat_byte(1),
                    RangeFailure::Timeout,
                    Duration::ZERO,
                ))
            },
        );
        workers.spawn(
            Dispatched {
                range: 1,
                peer_id: H256::repeat_byte(2),
                work: DispatchedWork::Accounts,
            },
            std::future::pending::<WorkerOutput>(),
        );
        started_rx
            .recv_timeout(5 * SECOND)
            .expect("the blocking worker started");

        let started = std::time::Instant::now();
        let responses = workers.abandon(Duration::from_millis(200)).await;
        let took = started.elapsed();

        assert!(took < SECOND, "abandoning the workers took {took:?}");
        assert_eq!(workers.len(), 0, "a worker is still owned");
        let mut ranges: Vec<RangeId> = responses
            .iter()
            .map(|response| match response {
                Response::Accounts { range, outcome } => {
                    assert_eq!(outcome.failure, Some(RangeFailure::WorkerTerminated));
                    *range
                }
                Response::Storage { range, .. } => panic!("no storage was out: {range}"),
            })
            .collect();
        ranges.sort_unstable();
        assert_eq!(ranges, vec![0, 1], "every worker was answered for");
    }

    /// An account batch served again at every pivot move SHALL not count as
    /// progress when its storage never comes in: the download stalls instead
    /// of moving pivots for as long as the chain lasts.
    #[tokio::test(start_paused = true)]
    async fn an_account_batch_served_again_at_every_move_still_stalls() {
        let state = State::default()
            .with_account(account(0x10), 1)
            .with_contract(account(0x40), spread_slots(8));
        let pivots = 40;
        let mut network = FakeNetwork::new(vec![state; pivots], peers(1, 64), |call| Step {
            act: if call.storage {
                Act::Fail(RangeFailure::Timeout)
            } else {
                Act::Serve
            },
            delay: SECOND,
        });
        // A new pivot every 20 seconds, for longer than the stall timeout.
        network.stale_after = (1..=pivots as u32).map(|n| 20 * n * SECOND).collect();
        let mut harness = Harness::new();

        let result = harness.run(&mut network).await;

        assert!(
            matches!(result, Err(SyncError::Snap2DownloadStalled(..))),
            "{result:?}"
        );
        let log = network.log();
        let moves = log
            .account_requests
            .iter()
            .filter(|(pivot, _)| *pivot > 0)
            .count();
        assert!(moves >= 10, "the batch was served again {moves} times");
        let elapsed = network.started.elapsed();
        assert!(
            elapsed < STALL_TIMEOUT + 60 * SECOND,
            "stalled after {elapsed:?}"
        );
    }

    /// A split contract SHALL stay in its intervals: once the others are done,
    /// a partial answer for the last one pages it in rather than splitting it
    /// again.
    #[tokio::test(start_paused = true)]
    async fn the_last_interval_of_a_split_contract_is_not_split_again() {
        let contract = account(0x80);
        let budget = 4u64;
        // One page of slots at the bottom of the space splits the rest; three
        // pages spread through the last interval of that split.
        let intervals = partition_slot_space(
            H256::from_low_u64_be(budget + 1),
            LARGE_CONTRACT_STORAGE_PARTITIONS,
        );
        let last = intervals.last().expect("intervals").next.into_uint();
        let step = (U256::MAX - last) / U256::from(3 * budget + 1);
        let mut slots: Vec<(H256, U256)> = (1..=budget)
            .map(|n| (H256::from_low_u64_be(n), U256::from(n)))
            .collect();
        slots.extend((1..=3 * budget).map(|n| {
            (
                H256::from_uint(&(last + step * U256::from(n))),
                U256::from(100 + n),
            )
        }));
        let state = State::default()
            .with_account(account(0x10), 1)
            .with_contract(contract, slots);
        let mut network = FakeNetwork::new(vec![state.clone()], peers(1, budget as usize), |_| {
            serve(SECOND)
        });
        let mut harness = Harness::new();

        harness.run(&mut network).await.expect("download completes");

        assert_flat_matches(&harness.flat, &state);
        assert!(harness.cursor.is_complete());
        let log = network.log();
        let limits: BTreeSet<H256> = log
            .storage_requests
            .iter()
            .filter(|request| request.accounts == [contract])
            .map(|request| request.limit)
            .collect();
        let split: BTreeSet<H256> = intervals.iter().map(|interval| interval.last).collect();
        assert!(
            limits.is_subset(&split),
            "requests past the first split: {:?}",
            limits.difference(&split).collect::<Vec<_>>()
        );
        let tail_pages = log
            .storage_requests
            .iter()
            .filter(|request| request.accounts == [contract] && request.limit == HASH_MAX)
            .count();
        assert!(
            tail_pages >= 3,
            "the last interval paged in {tail_pages} times"
        );
    }

    /// With one peer, a range whose large contract always has storage owed
    /// SHALL not keep the peer from the next range: ranges take turns.
    #[tokio::test(start_paused = true)]
    async fn a_busy_range_does_not_starve_the_next_one() {
        let state = State::default()
            .with_contract(account(0x10), spread_slots(64))
            .with_account(account(0xf0), 2);
        let mut network = FakeNetwork::new(vec![state.clone()], peers(1, 4), |_| serve(SECOND));
        let mut harness = Harness::new();
        harness.cursor = DownloadCursor::new(2);
        let second_range = harness.cursor.pending_account_ranges()[1].next;

        harness.run(&mut network).await.expect("download completes");

        assert_flat_matches(&harness.flat, &state);
        let log = network.log();
        let first_request = log
            .account_requests
            .iter()
            .position(|(_, start)| *start == second_range)
            .expect("the second range was requested");
        let storage_before = log.storage_requests_before[first_request];
        let storage_total = log.storage_requests.len();
        assert!(
            storage_before <= 1,
            "the second range waited for {storage_before} of {storage_total} storage requests"
        );
    }

    /// With more ranges than [`MAX_ACTIVE_RANGES`] and a free peer for each,
    /// a range past the first [`MAX_ACTIVE_RANGES`] SHALL not be requested
    /// until an earlier one completes, and the download SHALL still finish
    /// with every account and slot in place.
    #[tokio::test(start_paused = true)]
    async fn ranges_past_the_active_window_wait_for_an_earlier_one_to_complete() {
        let range_count = MAX_ACTIVE_RANGES + 8;
        let mut harness = Harness::new();
        harness.cursor = DownloadCursor::new(range_count);
        let ranges = harness.cursor.pending_account_ranges().to_vec();
        // One contract at the end of every range, so each range takes an
        // account request and a storage request, and cannot complete before
        // its storage is requested.
        let state = ranges
            .iter()
            .enumerate()
            .fold(State::default(), |state, (index, range)| {
                state.with_contract(range.last, spread_slots((index % 4) as u64 + 1))
            });
        let mut network = FakeNetwork::new(vec![state.clone()], peers(range_count, 64), |_| {
            serve(SECOND)
        });

        harness.run(&mut network).await.expect("download completes");

        assert_flat_matches(&harness.flat, &state);
        assert!(harness.cursor.is_complete());
        // Every range ever opened is either still open, and so one of at most
        // MAX_ACTIVE_RANGES, or complete, which takes a storage request for
        // its contract first.
        let log = network.log();
        let mut opened = BTreeSet::new();
        for (request, (_, start)) in log.account_requests.iter().enumerate() {
            opened.insert(ranges.partition_point(|range| range.last < *start));
            let storage_requested: BTreeSet<H256> = log
                .storage_requests
                .iter()
                .take(log.storage_requests_before[request])
                .flat_map(|storage| storage.accounts.iter().copied())
                .collect();
            assert!(
                opened.len() <= MAX_ACTIVE_RANGES + storage_requested.len(),
                "{} ranges opened with storage requested for {} contracts",
                opened.len(),
                storage_requested.len()
            );
        }
        assert_eq!(opened.len(), range_count, "every range was requested");
    }
}
