//! Execution witnesses: building one from what a block's execution read and the state updates
//! it made, and building them for imported blocks on a background thread, off the path that
//! answers the payload.
//!
//! A witness holds the trie nodes the block's execution reads and its state update touches in
//! the parent state, the bytecodes it runs, and the headers `BLOCKHASH` reaches. The nodes are
//! recorded by replaying, against the parent state, the reads execution logged and the updates
//! it produced; the replay needs the parent state pinned, and nothing else of the import.
//!
//! The storage tries of distinct accounts are replayed in parallel, on a small pool of their
//! own: block execution relies on the global one, and a witness is built while the next block
//! may already be executing.
//!
//! EthrexDB keeps no trie nodes to replay against; there the nodes are proofs of the parent
//! state instead (see [`proofs`]), built on the same pool and put in the same two shapes.

mod proofs;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
#[cfg(feature = "rayon")]
use std::sync::LazyLock;
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_common::constants::EMPTY_TRIE_HASH;
#[cfg(feature = "rayon")]
use ethrex_common::serde_utils;
use ethrex_common::types::block_execution_witness::{
    ExecutionWitness, sort_witness_headers, write_witness_json,
};
use ethrex_common::types::{AccountState, AccountUpdate, Block, BlockHeader, ChainConfig};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{Store, TrieReadContext, WitnessPublisher, hash_address, hash_key};
use ethrex_trie::{
    FxHashMap, InconsistentTreeError, Nibbles, Node, NodeHash, NodeRef, Trie, TrieDB, TrieError,
};
use ethrex_vm::backends::levm::db::WitnessReads;
#[cfg(feature = "rayon")]
use rayon::prelude::*;
use rustc_hash::FxHashSet;
use tracing::{info, warn};

use crate::error::ChainError;

pub(crate) use proofs::{ProofReader, collect_proof_witness_parts};

/// Asked between the steps of a witness build, which stops once it holds.
pub(crate) type ShouldStop<'a> = &'a (dyn Fn() -> bool + Sync);

/// The error of a witness build stopped before it finished.
pub(crate) fn stopped() -> ChainError {
    ChainError::WitnessGeneration("Execution witness build stopped before it finished".to_string())
}

/// Fails with [`stopped`] once `should_stop` holds.
fn go_on(should_stop: ShouldStop<'_>) -> Result<(), ChainError> {
    if should_stop() {
        return Err(stopped());
    }
    Ok(())
}

/// What a block's witness is built from, besides the parent state it is replayed against.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct WitnessInputs {
    header: BlockHeader,
    withdrawal_addresses: Vec<Address>,
    account_updates: Vec<AccountUpdate>,
    reads: WitnessReads,
}

impl WitnessInputs {
    pub(crate) fn new(
        block: &Block,
        account_updates: Vec<AccountUpdate>,
        reads: WitnessReads,
    ) -> Self {
        Self {
            header: block.header.clone(),
            withdrawal_addresses: block
                .body
                .withdrawals
                .iter()
                .flatten()
                .map(|withdrawal| withdrawal.address)
                .collect(),
            account_updates,
            reads,
        }
    }
}

/// A witness as read from the parent state and the store, before it is put in either of its
/// two shapes ([`ExecutionWitness`] or the JSON of an
/// [`RpcExecutionWitness`](ethrex_common::types::block_execution_witness::RpcExecutionWitness)).
#[cfg_attr(test, derive(Clone))]
pub(crate) struct WitnessParts {
    initial_state_root: H256,
    /// The state root the block's updates lead to, when the build hashed it.
    post_state_root: Option<H256>,
    /// Every trie node read, state and storage, each at least once.
    nodes: Vec<RecordedNode>,
    /// Accounts whose storage trie roots the witness carries, when the nodes reach them.
    storage_accounts: BTreeSet<Address>,
    codes: Vec<Vec<u8>>,
    block_headers_bytes: Vec<Vec<u8>>,
    first_block_number: u64,
    /// How the build went, for the log.
    stats: BuildStats,
}

/// A trie node read from the parent state: the bytes it is stored as, their hash, and the node
/// they decode to.
///
/// The witness carries the stored bytes. They are the node's canonical encoding, as the trie
/// wrote it or as a peer served it under the hash its parent refers to it by, so they are what
/// encoding the decoded node again would give, without encoding it.
#[derive(Clone, Debug)]
pub(crate) struct RecordedNode {
    /// The Keccak hash of `encoded`, which the node's parent refers to it by.
    hash: H256,
    node: Node,
    encoded: Vec<u8>,
}

impl RecordedNode {
    fn new(node: Node, encoded: Vec<u8>) -> Self {
        Self::with_hash(keccak(&encoded), node, encoded)
    }

    /// A node its parent refers to by `hash`, which is the hash of its stored bytes.
    fn with_hash(hash: H256, node: Node, encoded: Vec<u8>) -> Self {
        #[cfg(test)]
        assert_eq!(
            hash,
            keccak(&encoded),
            "a node is stored as its parent hashed it"
        );
        Self {
            hash,
            node,
            encoded,
        }
    }
}

/// Whether a witness build hashes the state the block's updates lead to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PostState {
    /// Hash it, so it can be checked against the block's header.
    Hash,
    /// Leave it unhashed: the block's import checked it. The nodes the updates read do not
    /// depend on the storage roots they write, so the witness is the same.
    Skip,
}

/// How long each phase of a witness build took, and how much it read, for the log.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CollectStats {
    /// Reading the withdrawal recipients and the accounts execution read from the state trie.
    pub(crate) state_ms: f64,
    /// Replaying the storage tries, in parallel.
    pub(crate) storage_ms: f64,
    /// The longest replay of a single account.
    pub(crate) max_account_ms: f64,
    pub(crate) codes_ms: f64,
    /// Applying the block's updates to the state trie.
    pub(crate) apply_ms: f64,
    /// Hashing the state the updates lead to.
    pub(crate) root_ms: f64,
    pub(crate) headers_ms: f64,
    /// Accounts read or updated.
    pub(crate) accounts: usize,
    /// Slots execution read, each time it read one.
    pub(crate) slots: usize,
    /// Trie nodes the build read, before deduplication.
    pub(crate) nodes: usize,
}

/// How long each phase of serializing a witness took, for the log.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct JsonStats {
    /// Finding the nodes the embedded tries hold.
    pub(crate) walk_ms: f64,
    /// Node encodings the walk took, before repeats are dropped.
    pub(crate) walked: usize,
    /// Putting the lists in canonical order.
    pub(crate) sort_ms: f64,
    /// Writing the JSON.
    pub(crate) write_ms: f64,
}

impl std::fmt::Display for CollectStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "state_ms={:.1} storage_ms={:.1} max_account_ms={:.1} codes_ms={:.1} apply_ms={:.1} \
             root_ms={:.1} headers_ms={:.1} accounts={} slots={} nodes={}",
            self.state_ms,
            self.storage_ms,
            self.max_account_ms,
            self.codes_ms,
            self.apply_ms,
            self.root_ms,
            self.headers_ms,
            self.accounts,
            self.slots,
            self.nodes
        )
    }
}

/// How a witness build went, for the log: a replay against the parent state's trie nodes, or
/// proofs of the parent state.
#[derive(Clone, Copy, Debug)]
pub(crate) enum BuildStats {
    Replay(CollectStats),
    Proofs(proofs::ProofStats),
}

impl std::fmt::Display for BuildStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Replay(stats) => std::fmt::Display::fmt(stats, f),
            Self::Proofs(stats) => std::fmt::Display::fmt(stats, f),
        }
    }
}

impl std::fmt::Display for JsonStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "walk_ms={:.1} walked={} sort_ms={:.1} write_ms={:.1}",
            self.walk_ms, self.walked, self.sort_ms, self.write_ms
        )
    }
}

fn elapsed_ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1e3
}

/// The pool witnesses are built on, apart from the global one, which block execution relies
/// on: half the cores, between two and six threads. A build mostly waits on trie nodes read
/// from disk, so its threads keep more reads in flight than they keep cores busy. `None` when
/// it cannot be built; witnesses are then built one account after another.
#[cfg(feature = "rayon")]
fn witness_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
        let cores = std::thread::available_parallelism().map_or(4, |cores| cores.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads((cores / 2).clamp(2, 6))
            .thread_name(|index| format!("witness-{index}"))
            .build()
            .ok()
    });
    POOL.as_ref()
}

/// Runs `f` on the witness pool when there is one, telling it whether it may use the pool.
fn on_witness_pool<T: Send>(f: impl FnOnce(bool) -> T + Send) -> T {
    #[cfg(feature = "rayon")]
    if let Some(pool) = witness_pool() {
        return pool.install(|| f(true));
    }
    f(false)
}

/// Replays `inputs` against the parent state `trie_ctx` pins and reads the bytecodes and
/// headers they name from `store`, on the witness pool when there is one. Gives up, with
/// [`stopped`], once `should_stop` holds: it is asked before the batch of accounts read, each step
/// of an account's storage replay, each bytecode and each update of the state trie.
pub(crate) fn collect_witness_parts(
    store: &Store,
    trie_ctx: &TrieReadContext,
    inputs: WitnessInputs,
    post_state: PostState,
    should_stop: ShouldStop<'_>,
) -> Result<WitnessParts, ChainError> {
    on_witness_pool(|parallel| collect(store, trie_ctx, inputs, parallel, post_state, should_stop))
}

/// The nodes a [`NodeRecorder`] read, shared with whoever opened the trie on it.
type Recorded = Arc<Mutex<Vec<RecordedNode>>>;

/// A batch read of more nodes than twice this many is split, on the pool, into reads of this
/// many.
#[cfg(feature = "rayon")]
const PARALLEL_READ_CHUNK: usize = 128;

/// A trie database that records every node read through it ([`RecordedNode`]), decoding each
/// node once per read. A node read where its parent's hash of it is known, as a trie resolving
/// a child reads it, is recorded under that hash; any other read is hashed.
///
/// The keys a witness reads are resolved first, with [`Trie::prefetch_sorted`]: one batch read
/// per trie level, split across the pool when `parallel`, and every node resolved kept in the
/// trie. It resolves the nodes reading those keys reads, so the reads then walk nodes in memory
/// and read nothing more.
struct NodeRecorder {
    inner: Box<dyn TrieDB>,
    recorded: Recorded,
    parallel: bool,
}

impl NodeRecorder {
    /// Reopens `trie` to read its nodes through a recorder, and the nodes it records.
    fn open(trie: Trie, parallel: bool) -> (Recorded, Trie) {
        let root = trie.hash_no_commit(&NativeCrypto);
        let recorded = Recorded::default();
        let recorder = Self {
            inner: trie.into_db(),
            recorded: recorded.clone(),
            parallel,
        };
        (recorded, Trie::open(Box::new(recorder), root))
    }

    fn record(&self, nodes: Vec<RecordedNode>) -> Result<(), TrieError> {
        if !nodes.is_empty() {
            self.recorded
                .lock()
                .map_err(|_| TrieError::LockError)?
                .extend(nodes);
        }
        Ok(())
    }

    /// The node read as `encoded`, recorded in `recorded` under `hash` when its parent's hash
    /// of it is known, else hashed; none for a node not stored.
    fn decode_read(
        encoded: Option<Vec<u8>>,
        hash: Option<H256>,
        recorded: &mut Vec<RecordedNode>,
    ) -> Result<Option<Node>, TrieError> {
        let Some(encoded) = encoded.filter(|encoded| !encoded.is_empty()) else {
            return Ok(None);
        };
        let node = Node::decode(&encoded).map_err(TrieError::RLPDecode)?;
        let hash = hash.unwrap_or_else(|| keccak(&encoded));
        recorded.push(RecordedNode::with_hash(hash, node.clone(), encoded));
        Ok(Some(node))
    }

    /// Reads, records and decodes the nodes at `keys` in one batch, each under its parent's
    /// hash of it in `hashes` when given.
    fn read_decoded(
        &self,
        keys: &[Nibbles],
        hashes: Option<&[H256]>,
    ) -> Vec<Result<Option<Node>, TrieError>> {
        let mut recorded = Vec::with_capacity(keys.len());
        let nodes: Vec<_> = self
            .inner
            .multi_get(keys)
            .into_iter()
            .enumerate()
            .map(|(index, encoded)| {
                let hash = hashes.and_then(|hashes| hashes.get(index).copied());
                Self::decode_read(encoded?, hash, &mut recorded)
            })
            .collect();
        match self.record(recorded) {
            Ok(()) => nodes,
            Err(_) => nodes
                .into_iter()
                .map(|_| Err(TrieError::LockError))
                .collect(),
        }
    }

    /// [`Self::read_decoded`], split across the pool when `parallel` and the batch is large.
    fn read_decoded_batch(
        &self,
        keys: &[Nibbles],
        hashes: Option<&[H256]>,
    ) -> Vec<Result<Option<Node>, TrieError>> {
        #[cfg(feature = "rayon")]
        if self.parallel && keys.len() >= 2 * PARALLEL_READ_CHUNK {
            let chunks: Vec<Vec<_>> = keys
                .par_chunks(PARALLEL_READ_CHUNK)
                .enumerate()
                .map(|(index, chunk)| {
                    let start = index * PARALLEL_READ_CHUNK;
                    let chunk_hashes =
                        hashes.and_then(|hashes| hashes.get(start..start + chunk.len()));
                    self.read_decoded(chunk, chunk_hashes)
                })
                .collect();
            return chunks.into_iter().flatten().collect();
        }
        #[cfg(not(feature = "rayon"))]
        let _ = self.parallel;
        self.read_decoded(keys, hashes)
    }
}

impl TrieDB for NodeRecorder {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        let encoded = self.inner.get(key)?;
        if let Some(stored) = encoded.as_ref().filter(|stored| !stored.is_empty())
            && let Ok(node) = Node::decode(stored)
        {
            self.record(vec![RecordedNode::new(node, stored.clone())])?;
        }
        Ok(encoded)
    }

    fn multi_get(&self, keys: &[Nibbles]) -> Vec<Result<Option<Vec<u8>>, TrieError>> {
        let encoded = self.inner.multi_get(keys);
        let recorded: Vec<RecordedNode> = encoded
            .iter()
            .filter_map(|stored| {
                let stored = stored.as_ref().ok()?.as_ref()?;
                (!stored.is_empty())
                    .then(|| Node::decode(stored).ok())
                    .flatten()
                    .map(|node| RecordedNode::new(node, stored.clone()))
            })
            .collect();
        match self.record(recorded) {
            Ok(()) => encoded,
            Err(_) => encoded
                .into_iter()
                .map(|_| Err(TrieError::LockError))
                .collect(),
        }
    }

    fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
        let mut recorded = Vec::with_capacity(1);
        let node = Self::decode_read(
            self.inner.get(Nibbles::from_hex(key.to_vec()))?,
            None,
            &mut recorded,
        )?;
        self.record(recorded)?;
        Ok(node)
    }

    fn multi_get_decoded(&self, keys: &[Nibbles]) -> Vec<Result<Option<Node>, TrieError>> {
        self.read_decoded_batch(keys, None)
    }

    fn wants_expected_hashes(&self) -> bool {
        true
    }

    fn get_decoded_expected(
        &self,
        key: &[u8],
        expected_hash: H256,
    ) -> Result<Option<Node>, TrieError> {
        let mut recorded = Vec::with_capacity(1);
        let node = Self::decode_read(
            self.inner.get(Nibbles::from_hex(key.to_vec()))?,
            Some(expected_hash),
            &mut recorded,
        )?;
        self.record(recorded)?;
        Ok(node)
    }

    fn multi_get_decoded_expected(
        &self,
        keys: &[(Nibbles, H256)],
    ) -> Vec<Result<Option<Node>, TrieError>> {
        let (paths, hashes): (Vec<Nibbles>, Vec<H256>) = keys.iter().cloned().unzip();
        self.read_decoded_batch(&paths, Some(&hashes))
    }

    fn put_batch(&self, key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        self.inner.put_batch(key_values)
    }
}

/// An account the witness replays reads or updates of.
struct AccountWork<'a> {
    address: Address,
    /// The slots execution read from the account, when it read the account at all.
    read_slots: Option<&'a [H256]>,
    /// The account's updates in address order, each with its position in that order.
    updates: Vec<(usize, &'a AccountUpdate)>,
}

/// What replaying one account's storage trie left.
struct AccountStorage {
    address: Address,
    /// The storage trie's nodes read, when the replay opened the trie.
    nodes: Option<Vec<RecordedNode>>,
    /// The account's storage root after each of its updates that writes slots, by the
    /// update's position in address order, when the replay hashes them.
    roots: Vec<(usize, H256)>,
}

/// Replays the block against the parent state as `Store::apply_account_updates_from_trie_with_
/// witness_in_ctx` applies it, after reading everything execution read.
///
/// The state trie's reads, of the withdrawal recipients and of every account execution read,
/// touch no storage trie, and the storage tries of distinct accounts share nothing: the state
/// trie's reads and each account's storage replay run side by side when `parallel` (which must
/// only be set on the witness pool). An account's replay reads the slots execution read, then
/// takes the account's updates in address order. The state trie then takes every update in
/// address order, each storage root as the account's replay left it. Every trie thus sees the
/// same operations, in the same order, as when the whole block is replayed one account after
/// another, and records the same nodes.
fn collect(
    store: &Store,
    trie_ctx: &TrieReadContext,
    inputs: WitnessInputs,
    parallel: bool,
    post_state: PostState,
    should_stop: ShouldStop<'_>,
) -> Result<WitnessParts, ChainError> {
    let WitnessInputs {
        header,
        withdrawal_addresses,
        account_updates,
        reads,
    } = inputs;
    let mut stats = CollectStats::default();

    let parent_state = trie_ctx
        .open_state_trie()
        .map_err(|_| ChainError::ParentStateNotFound)?;
    let initial_state_root = parent_state.hash_no_commit(&NativeCrypto);
    let (state_nodes, mut state_trie) = NodeRecorder::open(parent_state, parallel);
    // The storage replays read their accounts here, beside the recorded trie, whose reads of
    // them are made on their own.
    let unlogged_state = trie_ctx
        .open_state_trie()
        .map_err(|_| ChainError::ParentStateNotFound)?;

    // Kept in case the block reads no node at all.
    let root_node = state_trie
        .root_node()
        .map_err(|_| ChainError::WitnessGeneration("Failed to get root state node".to_string()))?;

    // Updates apply in address order: the guest replays the same updates on the nodes
    // recorded here, and the nodes a removal reads depend on what was inserted before it.
    let mut ordered: Vec<&AccountUpdate> = account_updates.iter().collect();
    ordered.sort_by_key(|update| update.address);

    let mut work: BTreeMap<Address, AccountWork> = BTreeMap::new();
    let new_work = |address: Address| AccountWork {
        address,
        read_slots: None,
        updates: Vec::new(),
    };
    for (address, slots) in &reads.state {
        work.entry(*address)
            .or_insert_with(|| new_work(*address))
            .read_slots = Some(slots.as_slice());
    }
    for (position, update) in ordered.iter().enumerate() {
        work.entry(update.address)
            .or_insert_with(|| new_work(update.address))
            .updates
            .push((position, *update));
    }
    let work: Vec<AccountWork> = work.into_values().collect();
    stats.accounts = work.len();
    stats.slots = work
        .iter()
        .map(|account| account.read_slots.map_or(0, <[H256]>::len))
        .sum();

    let read_state = |state_trie: &mut Trie| -> Result<f64, ChainError> {
        let state_started = Instant::now();
        // Withdrawals credit their recipients after the transactions. Their nodes and those
        // of the accounts execution read are resolved in batches first.
        let mut state_paths: Vec<Nibbles> = withdrawal_addresses
            .iter()
            .chain(reads.state.keys())
            .map(|address| Nibbles::from_bytes(&hash_address(address)))
            .collect();
        state_paths.sort_unstable();
        state_paths.dedup();
        go_on(should_stop)?;
        state_trie.prefetch_sorted(&state_paths)?;
        for address in withdrawal_addresses.iter().chain(reads.state.keys()) {
            state_trie.get(&hash_address(address)).map_err(|_e| {
                ChainError::WitnessGeneration("Failed to access account from trie".to_string())
            })?;
        }
        Ok(elapsed_ms(state_started))
    };
    let replay_storage = || {
        let storage_started = Instant::now();
        map_in_order(parallel, &work, |account| {
            let account_started = Instant::now();
            replay_account_storage(
                trie_ctx,
                &unlogged_state,
                account,
                parallel,
                post_state,
                should_stop,
            )
            .map(|replayed| (replayed, elapsed_ms(account_started)))
        })
        .map(|replayed| (replayed, elapsed_ms(storage_started)))
    };
    let (state_read, storage_replay) =
        join(parallel, || read_state(&mut state_trie), replay_storage);
    stats.state_ms = state_read?;
    let (replayed, storage_ms) = storage_replay?;
    stats.storage_ms = storage_ms;

    // Every bytecode execution read, each once.
    let codes_started = Instant::now();
    let code_hashes = crate::unique_code_hashes(&reads.codes);
    let codes = map_in_order(parallel, &code_hashes, |code_hash| {
        go_on(should_stop)?;
        store
            .get_account_code(*code_hash)
            .map_err(|_e| ChainError::WitnessGeneration("Failed to get account code".to_string()))?
            .map(|code| code.code().to_vec())
            .ok_or(ChainError::WitnessGeneration(
                "Failed to get account code".to_string(),
            ))
    })?;
    stats.codes_ms = elapsed_ms(codes_started);

    let mut storage_roots: Vec<Option<H256>> = vec![None; ordered.len()];
    let mut storage_accounts: BTreeSet<Address> =
        ordered.iter().map(|update| update.address).collect();
    let mut nodes = Vec::new();
    for (account, account_ms) in replayed {
        stats.max_account_ms = stats.max_account_ms.max(account_ms);
        for (position, root) in account.roots {
            if let Some(slot) = storage_roots.get_mut(position) {
                *slot = Some(root);
            }
        }
        if let Some(account_nodes) = account.nodes {
            nodes.extend(account_nodes);
            storage_accounts.insert(account.address);
        }
    }

    // Apply the updates to the state trie, recording the nodes they touch.
    let apply_started = Instant::now();
    for (position, update) in ordered.iter().enumerate() {
        go_on(should_stop)?;
        let hashed_address = hash_address(&update.address);
        if update.removed {
            state_trie.remove(&hashed_address)?;
            continue;
        }
        let mut account_state = match state_trie.get(&hashed_address)? {
            Some(encoded_state) => AccountState::decode(&encoded_state)?,
            None => AccountState::default(),
        };
        if update.removed_storage {
            account_state.storage_root = *EMPTY_TRIE_HASH;
        }
        if let Some(info) = &update.info {
            account_state.nonce = info.nonce;
            account_state.balance = info.balance;
            account_state.code_hash = info.code_hash;
        }
        if !update.added_storage.is_empty() && post_state == PostState::Hash {
            account_state.storage_root = storage_roots.get(position).copied().flatten().ok_or(
                ChainError::WitnessGeneration(
                    "Missing the storage root of an updated account".to_string(),
                ),
            )?;
        }
        state_trie.insert(hashed_address, account_state.encode_to_vec())?;
    }
    stats.apply_ms = elapsed_ms(apply_started);
    let root_started = Instant::now();
    let post_state_root =
        (post_state == PostState::Hash).then(|| state_trie.hash_no_commit(&NativeCrypto));
    stats.root_ms = elapsed_ms(root_started);

    nodes.extend(std::mem::take(&mut *state_nodes.lock().map_err(|_| {
        ChainError::WitnessGeneration("Failed to lock state trie witness".to_string())
    })?));
    if nodes.is_empty()
        && let Some(root) = root_node
    {
        nodes.push(RecordedNode::new((*root).clone(), root.encode_to_vec()));
    }
    stats.nodes = nodes.len();

    let headers_started = Instant::now();
    let block_headers_bytes = collect_block_headers(store, &header, &header, &reads.block_hashes)?;
    stats.headers_ms = elapsed_ms(headers_started);

    Ok(WitnessParts {
        initial_state_root,
        post_state_root,
        nodes,
        storage_accounts,
        codes,
        block_headers_bytes,
        first_block_number: header.number,
        stats: BuildStats::Replay(stats),
    })
}

/// Runs `a` and `b`, side by side on the current pool when `parallel`.
fn join<A, B, RA, RB>(parallel: bool, a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA + Send,
    B: FnOnce() -> RB + Send,
    RA: Send,
    RB: Send,
{
    #[cfg(feature = "rayon")]
    if parallel {
        return rayon::join(a, b);
    }
    #[cfg(not(feature = "rayon"))]
    let _ = parallel;
    (a(), b())
}

/// Maps `items` in order, in parallel on the current pool when `parallel`.
fn map_in_order<T, U, F>(parallel: bool, items: &[T], f: F) -> Result<Vec<U>, ChainError>
where
    T: Sync,
    U: Send,
    F: Fn(&T) -> Result<U, ChainError> + Sync + Send,
{
    #[cfg(feature = "rayon")]
    if parallel {
        return items.par_iter().map(f).collect();
    }
    #[cfg(not(feature = "rayon"))]
    let _ = parallel;
    items.iter().map(f).collect()
}

/// Replays one account's storage trie: the account read from the parent state `state`, the
/// slots execution read from it, then its updates in order, as the state trie would hand each
/// update the account's storage root.
fn replay_account_storage(
    trie_ctx: &TrieReadContext,
    state: &Trie,
    work: &AccountWork,
    parallel: bool,
    post_state: PostState,
    should_stop: ShouldStop<'_>,
) -> Result<AccountStorage, ChainError> {
    go_on(should_stop)?;
    let hashed_address = hash_address(&work.address);
    let parent_account = state
        .get(&hashed_address)
        .map_err(|_e| {
            ChainError::WitnessGeneration("Failed to access account from trie".to_string())
        })?
        .map(|encoded| AccountState::decode(&encoded))
        .transpose()
        .map_err(|_e| {
            ChainError::WitnessGeneration("Failed to decode account state".to_string())
        })?;
    let account_hash = H256::from_slice(&hashed_address);

    let mut storage: Option<(Recorded, Trie)> = None;
    if let (Some(slots), Some(account)) = (work.read_slots, &parent_account)
        && !slots.is_empty()
    {
        let trie = trie_ctx
            .open_storage_trie(account_hash, account.storage_root)
            .map_err(|_e| {
                ChainError::WitnessGeneration("Failed to open storage trie".to_string())
            })?;
        let (recorded, mut trie) = NodeRecorder::open(trie, parallel);
        // Execution logs a slot each time it reads it; the trie reads it once.
        let mut hashed_slots: Vec<H256> = slots.iter().map(keccak).collect();
        hashed_slots.sort_unstable();
        hashed_slots.dedup();
        let paths: Vec<Nibbles> = hashed_slots
            .iter()
            .map(|hashed_slot| Nibbles::from_bytes(hashed_slot.as_bytes()))
            .collect();
        trie.prefetch_sorted(&paths).map_err(|_e| {
            ChainError::WitnessGeneration("Failed to access storage key".to_string())
        })?;
        for hashed_slot in &hashed_slots {
            trie.get(hashed_slot.as_bytes()).map_err(|_e| {
                ChainError::WitnessGeneration("Failed to access storage key".to_string())
            })?;
        }
        storage = Some((recorded, trie));
    }

    // The storage root the state trie holds for the account as each update reaches it: the
    // parent's, then whatever the previous update left. A trie is opened at it only before
    // any update has written to the account.
    let mut storage_root = parent_account.map_or(*EMPTY_TRIE_HASH, |account| account.storage_root);
    let mut roots = Vec::new();
    for (position, update) in &work.updates {
        if update.removed || update.removed_storage {
            // Writes after a wipe start from an empty trie; the nodes read before it stay
            // recorded.
            if let Some((_, trie)) = &mut storage {
                *trie = Trie::new_temp();
            }
            storage_root = *EMPTY_TRIE_HASH;
            if update.removed {
                continue;
            }
        }
        if update.added_storage.is_empty() {
            continue;
        }
        if storage.is_none() {
            let trie = trie_ctx.open_storage_trie(account_hash, storage_root)?;
            storage = Some(NodeRecorder::open(trie, parallel));
        }
        let Some((_, trie)) = storage.as_mut() else {
            return Err(ChainError::WitnessGeneration(
                "Failed to open storage trie".to_string(),
            ));
        };
        for (key, value) in update.added_storage_by_slot() {
            // Each may read nodes of its own.
            go_on(should_stop)?;
            let hashed_key = hash_key(key);
            if value.is_zero() {
                trie.remove(&hashed_key)?;
            } else {
                trie.insert(hashed_key, value.encode_to_vec())?;
            }
        }
        if post_state == PostState::Hash {
            let (root, _) = trie.collect_changes_since_last_hash(&NativeCrypto);
            storage_root = root;
            roots.push((*position, root));
        }
    }

    let nodes = match storage {
        Some((recorded, _trie)) => Some(std::mem::take(&mut *recorded.lock().map_err(|_| {
            ChainError::WitnessGeneration("Failed to lock storage trie witness".to_string())
        })?)),
        None => None,
    };
    Ok(AccountStorage {
        address: work.address,
        nodes,
        roots,
    })
}

/// The headers a witness of the blocks from `first_block` to `last_block` needs: from the
/// oldest one `BLOCKHASH` reached, or `first_block`'s parent if none is older, up to
/// `last_block`'s parent, newest first. Fails when the hash `BLOCKHASH` read for that block is
/// not the one of `last_block`'s ancestor at its number, without walking past that number.
pub(crate) fn collect_block_headers(
    store: &Store,
    first_block: &BlockHeader,
    last_block: &BlockHeader,
    blockhash_reads: &HashMap<u64, H256>,
) -> Result<Vec<Vec<u8>>, ChainError> {
    let first_parent_number = first_block.number.saturating_sub(1);
    let (first_needed_number, first_needed_block_hash) = blockhash_reads
        .iter()
        .min_by_key(|(number, _)| **number)
        .filter(|(number, _)| **number < first_parent_number)
        .map(|(number, hash)| (*number, *hash))
        .unwrap_or((first_parent_number, first_block.parent_hash));

    let mut block_headers_bytes = Vec::new();
    let mut current_header = last_block.clone();
    // Walked by hash, not by number, so a header off the canonical chain is followed too.
    while current_header.hash() != first_needed_block_hash {
        if current_header.number <= first_needed_number || current_header.number == 0 {
            return Err(ChainError::WitnessGeneration(format!(
                "The hash read for block {first_needed_number} is not an ancestor of block {}",
                last_block.number
            )));
        }
        let parent_hash = current_header.parent_hash;
        let current_number = current_header.number - 1;
        current_header = store
            .get_block_header_by_hash(parent_hash)?
            .ok_or_else(|| {
                ChainError::WitnessGeneration(format!(
                    "Failed to get block {current_number} header"
                ))
            })?;
        block_headers_bytes.push(current_header.encode_to_vec());
    }
    Ok(block_headers_bytes)
}

/// The recorded nodes by hash.
type NodesByHash<'a> = FxHashMap<H256, &'a RecordedNode>;

impl WitnessParts {
    /// The state root the block's updates lead to, when the build hashed it.
    pub(crate) fn post_state_root(&self) -> Option<H256> {
        self.post_state_root
    }

    /// How the build went, for the log.
    pub(crate) fn stats(&self) -> BuildStats {
        self.stats
    }

    /// The witness as an [`ExecutionWitness`]: the parent state trie and each storage trie the
    /// nodes reach, with every node embedded in its parent.
    pub(crate) fn into_execution_witness(
        self,
        chain_config: ChainConfig,
    ) -> Result<ExecutionWitness, ChainError> {
        let nodes: BTreeMap<H256, Node> = self
            .nodes
            .into_iter()
            .map(|recorded| (recorded.hash, recorded.node))
            .collect();
        let state_trie_root = if let NodeRef::Node(state_trie_root, _) =
            Trie::get_embedded_root(&nodes, self.initial_state_root)?
        {
            Some((*state_trie_root).clone())
        } else {
            None
        };

        let state_trie = match &state_trie_root {
            Some(root) => Trie::new_temp_with_root(root.clone().into()),
            None => Trie::new_temp(),
        };
        let mut storage_trie_roots = BTreeMap::new();
        // Accounts sharing a storage root share its embedded trie, which is built once.
        let mut embedded: FxHashMap<H256, Node> = FxHashMap::default();
        for address in &self.storage_accounts {
            let hashed_address = hash_address(address);
            let Some(encoded_account) = state_trie.get(&hashed_address)? else {
                continue; // empty account, doesn't have a storage trie
            };
            let storage_root_hash = AccountState::decode(&encoded_account)?.storage_root;
            if storage_root_hash == *EMPTY_TRIE_HASH {
                continue; // empty storage trie
            }
            if !nodes.contains_key(&storage_root_hash) {
                continue; // storage trie isn't relevant to this execution
            }
            let node = match embedded.entry(storage_root_hash) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let NodeRef::Node(node, _) =
                        Trie::get_embedded_root(&nodes, storage_root_hash)?
                    else {
                        return Err(ChainError::Custom(
                            "execution witness does not contain non-empty storage trie".to_string(),
                        ));
                    };
                    entry.insert((*node).clone()).clone()
                }
            };
            storage_trie_roots.insert(H256::from_slice(&hashed_address), node);
        }

        Ok(ExecutionWitness {
            codes: self.codes,
            block_headers_bytes: self.block_headers_bytes,
            first_block_number: self.first_block_number,
            chain_config,
            state_trie_root,
            storage_trie_roots,
        })
    }

    /// The witness as `debug_executionWitness` answers with: the JSON of the
    /// `RpcExecutionWitness` that [`Self::into_execution_witness`] converts to.
    #[cfg(test)]
    pub(crate) fn into_rpc_json(self) -> Result<Vec<u8>, ChainError> {
        self.rpc_json_with_stats().map(|(json, _)| json)
    }

    /// The witness as `debug_executionWitness` answers with, the JSON of the
    /// `RpcExecutionWitness` that [`Self::into_execution_witness`] converts to, built on the
    /// witness pool when there is one, with how long each phase took.
    ///
    /// That conversion embeds, from the recorded nodes, the parent state trie and the storage
    /// trie of each account in `storage_accounts` the nodes reach (`Trie::get_embedded_root`),
    /// then encodes every embedded node (`Node::encode_subtrie`). This visits the same nodes
    /// where they are, taking each one's stored bytes, without building the embedded tries.
    ///
    /// The parts are borrowed, so whoever holds them can free their nodes once the JSON is
    /// out.
    pub(crate) fn rpc_json_with_stats(&self) -> Result<(Vec<u8>, JsonStats), ChainError> {
        on_witness_pool(|parallel| self.write_rpc_json(parallel))
    }

    fn write_rpc_json(&self, parallel: bool) -> Result<(Vec<u8>, JsonStats), ChainError> {
        let WitnessParts {
            initial_state_root,
            nodes: recorded,
            storage_accounts,
            codes,
            block_headers_bytes,
            ..
        } = self;
        let initial_state_root = *initial_state_root;
        let mut stats = JsonStats::default();
        let started = Instant::now();
        let nodes: NodesByHash = recorded
            .iter()
            .map(|recorded| (recorded.hash, recorded))
            .collect();
        let mut encoded: Vec<Cow<[u8]>> = Vec::with_capacity(recorded.len());
        // Accounts sharing a storage root, and tries sharing a subtrie, reach the same nodes:
        // each is walked once.
        let mut walked = FxHashSet::default();
        // An empty parent state embeds no trie, so it carries no nodes.
        if initial_state_root != *EMPTY_TRIE_HASH {
            let state_root = nodes.get(&initial_state_root).copied().ok_or_else(|| {
                TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFound(
                    initial_state_root,
                )))
            })?;
            encode_logged_subtrie(state_root, &nodes, &mut walked, &mut encoded)?;
            for address in storage_accounts {
                let Some(encoded_account) =
                    get_logged_value(&nodes, &state_root.node, &hash_address(address))?
                else {
                    continue; // empty account, doesn't have a storage trie
                };
                let storage_root = AccountState::decode(&encoded_account)?.storage_root;
                if storage_root == *EMPTY_TRIE_HASH {
                    continue; // empty storage trie
                }
                let Some(storage_root_node) = nodes.get(&storage_root) else {
                    continue; // storage trie isn't relevant to this execution
                };
                encode_logged_subtrie(storage_root_node, &nodes, &mut walked, &mut encoded)?;
            }
        }
        stats.walk_ms = elapsed_ms(started);
        stats.walked = encoded.len();

        let sort_started = Instant::now();
        let mut codes: Vec<&[u8]> = codes.iter().map(Vec::as_slice).collect();
        let mut headers = block_headers_bytes.clone();
        sort_unique(&mut encoded, parallel);
        sort_unique(&mut codes, parallel);
        sort_witness_headers(&mut headers);
        stats.sort_ms = elapsed_ms(sort_started);

        let write_started = Instant::now();
        let json = write_json(&encoded, &codes, &headers, parallel);
        stats.write_ms = elapsed_ms(write_started);
        Ok((json, stats))
    }
}

/// Sorts `items` and drops repeats, as `sort_witness_lists` orders state nodes and codes, in
/// parallel on the current pool when `parallel`.
fn sort_unique<T: Ord + Send>(items: &mut Vec<T>, parallel: bool) {
    #[cfg(feature = "rayon")]
    if parallel {
        items.par_sort_unstable();
        items.dedup();
        return;
    }
    #[cfg(not(feature = "rayon"))]
    let _ = parallel;
    items.sort_unstable();
    items.dedup();
}

/// [`write_witness_json`] of these lists and no keys, written in parallel on the current pool
/// when `parallel`.
fn write_json(
    state: &[Cow<[u8]>],
    codes: &[&[u8]],
    headers: &[Vec<u8>],
    parallel: bool,
) -> Vec<u8> {
    #[cfg(feature = "rayon")]
    if parallel {
        return write_witness_json_parallel(state, codes, headers);
    }
    #[cfg(not(feature = "rayon"))]
    let _ = parallel;
    let keys: &[Vec<u8>] = &[];
    write_witness_json(state, keys, codes, headers)
}

/// Items written by one task of [`write_witness_json_parallel`].
#[cfg(feature = "rayon")]
const PARALLEL_WRITE_CHUNK: usize = 512;

/// The bytes `item` takes in a list: its quoted `0x`-prefixed hex.
#[cfg(feature = "rayon")]
fn item_len(item: &[u8]) -> usize {
    2 * item.len() + 4
}

/// The bytes `items` take as a JSON list: the brackets, each item, and a comma between each
/// two.
#[cfg(feature = "rayon")]
fn list_len<T: AsRef<[u8]>>(items: &[T]) -> usize {
    2 + items.len().saturating_sub(1)
        + items
            .iter()
            .map(|item| item_len(item.as_ref()))
            .sum::<usize>()
}

/// [`write_witness_json`] of these lists and no keys: the same bytes, written into a buffer
/// sized up front, each run of items into its own part of it, in parallel on the current pool.
#[cfg(feature = "rayon")]
fn write_witness_json_parallel<S, C, H>(state: &[S], codes: &[C], headers: &[H]) -> Vec<u8>
where
    S: AsRef<[u8]> + Sync,
    C: AsRef<[u8]> + Sync,
    H: AsRef<[u8]> + Sync,
{
    const STATE: &[u8] = b"{\"state\":";
    const CODES: &[u8] = b",\"keys\":[],\"codes\":";
    const HEADERS: &[u8] = b",\"headers\":";
    const END: &[u8] = b"}";
    let len = STATE.len()
        + list_len(state)
        + CODES.len()
        + list_len(codes)
        + HEADERS.len()
        + list_len(headers)
        + END.len();
    let mut out = vec![0u8; len];
    let rest = out.as_mut_slice();
    let rest = put(rest, STATE);
    let rest = write_list_parallel(rest, state);
    let rest = put(rest, CODES);
    let rest = write_list_parallel(rest, codes);
    let rest = put(rest, HEADERS);
    let rest = write_list_parallel(rest, headers);
    put(rest, END);
    out
}

/// Writes `bytes` at the start of `out`, returning what follows.
#[cfg(feature = "rayon")]
fn put<'a>(out: &'a mut [u8], bytes: &[u8]) -> &'a mut [u8] {
    let (head, rest) = out.split_at_mut(bytes.len());
    head.copy_from_slice(bytes);
    rest
}

/// Writes `items` as a JSON list of quoted `0x`-prefixed hex at the start of `out`, returning
/// what follows: runs of [`PARALLEL_WRITE_CHUNK`] items in parallel, each into the part of
/// `out` its items take.
#[cfg(feature = "rayon")]
fn write_list_parallel<'a, T: AsRef<[u8]> + Sync>(out: &'a mut [u8], items: &[T]) -> &'a mut [u8] {
    let (list, rest) = out.split_at_mut(list_len(items));
    let (open, body) = list.split_at_mut(1);
    open[0] = b'[';
    let Some((close, body)) = body.split_last_mut() else {
        return rest;
    };
    *close = b']';
    // Every run but the first starts with the comma after the previous run's last item.
    let mut runs = Vec::with_capacity(items.len().div_ceil(PARALLEL_WRITE_CHUNK));
    let mut body = body;
    for (index, run) in items.chunks(PARALLEL_WRITE_CHUNK).enumerate() {
        let leading_comma = index > 0;
        let run_len = usize::from(leading_comma)
            + run.len().saturating_sub(1)
            + run
                .iter()
                .map(|item| item_len(item.as_ref()))
                .sum::<usize>();
        let (run_out, remaining) = std::mem::take(&mut body).split_at_mut(run_len);
        body = remaining;
        runs.push((run, run_out, leading_comma));
    }
    runs.into_par_iter()
        .for_each(|(run, mut run_out, leading_comma)| {
            for (index, item) in run.iter().enumerate() {
                if leading_comma || index > 0 {
                    run_out = put(run_out, b",");
                }
                let item = item.as_ref();
                let (quoted, remaining) = run_out.split_at_mut(item_len(item));
                let (open, quoted) = quoted.split_at_mut(1);
                open[0] = b'"';
                if let Some((close, hex)) = quoted.split_last_mut() {
                    *close = b'"';
                    serde_utils::write_hex_prefixed(hex, item);
                }
                run_out = remaining;
            }
        });
    rest
}

/// Pushes, after every node beneath it the recorded `nodes` hold, the stored bytes of `node`,
/// as `Node::encode_subtrie` encodes the subtrie `Trie::get_embedded_root` embeds from them: a
/// branch's child is embedded through a valid hash, an extension's through any hash, and a
/// child already embedded is kept as it is. A node in `walked` was pushed, with everything
/// beneath it, by an earlier walk, so it is skipped; every node walked is added to it.
fn encode_logged_subtrie<'a>(
    node: &'a RecordedNode,
    nodes: &NodesByHash<'a>,
    walked: &mut FxHashSet<H256>,
    encoded: &mut Vec<Cow<'a, [u8]>>,
) -> Result<(), ChainError> {
    if !walked.insert(node.hash) {
        return Ok(());
    }
    match &node.node {
        Node::Branch(branch) => {
            for choice in &branch.choices {
                match choice {
                    NodeRef::Hash(hash) if hash.is_valid() => {
                        encode_logged_child(*hash, nodes, walked, encoded)?
                    }
                    NodeRef::Hash(_) => {}
                    NodeRef::Node(child, _) => encode_embedded(child, encoded)?,
                }
            }
        }
        Node::Extension(extension) => match &extension.child {
            NodeRef::Hash(hash) => encode_logged_child(*hash, nodes, walked, encoded)?,
            NodeRef::Node(child, _) => encode_embedded(child, encoded)?,
        },
        Node::Leaf(_) => {}
    }
    encoded.push(Cow::Borrowed(&node.encoded));
    Ok(())
}

/// Encodes the subtrie of the recorded node `hash` names, if the nodes hold it.
fn encode_logged_child<'a>(
    hash: NodeHash,
    nodes: &NodesByHash<'a>,
    walked: &mut FxHashSet<H256>,
    encoded: &mut Vec<Cow<'a, [u8]>>,
) -> Result<(), ChainError> {
    if let Some(child) = nodes.get(&hash.finalize(&NativeCrypto)) {
        encode_logged_subtrie(child, nodes, walked, encoded)?;
    }
    Ok(())
}

/// Encodes a subtrie embedded in a node, as `Node::encode_subtrie` does.
fn encode_embedded(node: &Node, encoded: &mut Vec<Cow<'_, [u8]>>) -> Result<(), ChainError> {
    let mut subtrie = Vec::new();
    node.encode_subtrie(&mut subtrie)?;
    encoded.extend(subtrie.into_iter().map(Cow::Owned));
    Ok(())
}

/// The value at `key` in the trie the recorded `nodes` embed from `root`, read as `Trie::get`
/// reads that embedded trie: an inline child is decoded in place, and a child referenced by a
/// hash the nodes do not hold is missing.
fn get_logged_value(
    nodes: &NodesByHash,
    root: &Node,
    key: &[u8],
) -> Result<Option<Vec<u8>>, ChainError> {
    let path = Nibbles::from_bytes(key);
    let path = path.as_ref();
    let mut position = 0;
    let mut node = Cow::Borrowed(root);
    loop {
        let remaining = path.get(position..).unwrap_or_default();
        let child = match node.as_ref() {
            Node::Branch(branch) => {
                let Some(choice) = remaining.first().copied().filter(|nibble| *nibble < 16) else {
                    return Ok((!branch.value.is_empty()).then(|| branch.value.clone()));
                };
                let child = &branch.choices[usize::from(choice)];
                if !child.is_valid() {
                    return Ok(None);
                }
                position += 1;
                logged_child(nodes, child)?
            }
            Node::Extension(extension) => {
                let prefix = extension.prefix.as_ref();
                if !remaining.starts_with(prefix) {
                    return Ok(None);
                }
                position += prefix.len();
                logged_child(nodes, &extension.child)?
            }
            Node::Leaf(leaf) => {
                return Ok((leaf.partial.as_ref() == remaining).then(|| leaf.value.clone()));
            }
        };
        node = child;
    }
}

/// The child `child` refers to in the trie the recorded `nodes` embed.
fn logged_child<'a>(nodes: &NodesByHash<'a>, child: &NodeRef) -> Result<Cow<'a, Node>, ChainError> {
    match child {
        NodeRef::Node(node, _) => Ok(Cow::Owned(Node::clone(node))),
        NodeRef::Hash(hash @ NodeHash::Inline(_)) => Ok(Cow::Owned(Node::decode(hash.as_ref())?)),
        NodeRef::Hash(hash) => {
            let hash = hash.finalize(&NativeCrypto);
            nodes
                .get(&hash)
                .map(|recorded| Cow::Borrowed(&recorded.node))
                .ok_or_else(|| {
                    ChainError::WitnessGeneration(format!(
                        "Execution witness misses trie node {hash:#x}"
                    ))
                })
        }
    }
}

/// The parent state a queued witness is built against, pinned until its nodes are read.
pub(crate) enum WitnessParent {
    /// The parent state's trie nodes, which the block's reads and updates are replayed against.
    Trie(Box<TrieReadContext>),
    /// EthrexDB's parent state, which keeps no trie nodes: the witness is replayed on tries
    /// backed by its proofs.
    Proofs(ProofReader),
}

/// A block whose witness the background thread builds.
pub(crate) struct WitnessJob {
    pub(crate) publisher: WitnessPublisher,
    pub(crate) block_number: u64,
    pub(crate) parent: WitnessParent,
    pub(crate) inputs: WitnessInputs,
    pub(crate) queued_at: Instant,
}

/// Jobs waiting beyond this many drop the oldest: a prover asks for recent blocks, and every
/// waiting job pins its parent state.
const WITNESS_QUEUE_DEPTH: usize = 4;

/// Builds the witnesses of imported blocks on a thread of its own, one at a time, publishing
/// each to the store's in-memory witnesses before writing it to the database.
pub(crate) struct WitnessWorker {
    shared: Arc<WorkerShared>,
    /// Taken and joined by the first [`Self::shutdown`].
    thread: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct WorkerShared {
    jobs: Mutex<VecDeque<WitnessJob>>,
    /// Whether the worker is shut down. Set with `jobs` locked, so that the thread cannot miss it
    /// between looking for a job and waiting for one, and read by a build that is running.
    closed: AtomicBool,
    wake: Condvar,
}

impl WorkerShared {
    fn jobs(&self) -> MutexGuard<'_, VecDeque<WitnessJob>> {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

impl std::fmt::Debug for WitnessWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WitnessWorker").finish_non_exhaustive()
    }
}

impl WitnessWorker {
    pub(crate) fn spawn(store: Store) -> std::io::Result<Self> {
        // Built now, by the thread starting the node, so the pool's threads never inherit a
        // CPU affinity narrowed for block execution.
        #[cfg(feature = "rayon")]
        let _ = witness_pool();
        Self::spawn_with(move |job, stopped| build_and_publish(&store, job, stopped))
    }

    /// A worker that calls `build` with each job, and with whether to give up on it.
    fn spawn_with(
        build: impl Fn(WitnessJob, &(dyn Fn() -> bool + Sync)) + Send + 'static,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(WorkerShared::default());
        let thread = std::thread::Builder::new()
            .name("witness-builder".to_string())
            .spawn({
                let shared = shared.clone();
                move || run_worker(&shared, &build)
            })?;
        Ok(Self {
            shared,
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Queues `job`, dropping the oldest waiting jobs beyond [`WITNESS_QUEUE_DEPTH`]. A dropped
    /// job releases its parent state, and requests waiting for its witness build it themselves.
    /// Once the worker is shut down, nothing builds `job`, so it is dropped at once.
    pub(crate) fn submit(&self, job: WitnessJob) {
        let dropped: Vec<WitnessJob> = {
            let mut jobs = self.shared.jobs();
            if self.shared.is_closed() {
                drop(jobs);
                return;
            }
            jobs.push_back(job);
            let excess = jobs.len().saturating_sub(WITNESS_QUEUE_DEPTH);
            jobs.drain(..excess).collect()
        };
        self.shared.wake.notify_one();
        for job in dropped {
            warn!(
                block = job.block_number,
                "Dropped a queued execution witness build behind newer blocks"
            );
        }
    }

    /// Jobs waiting to be built.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.shared.jobs().len()
    }
}

impl WitnessWorker {
    /// Stops the worker: the jobs waiting are dropped, releasing their parent states and
    /// waking the requests waiting for their witnesses with nothing, a build already running
    /// gives up, and the worker's thread is joined. Jobs submitted afterwards are dropped.
    ///
    /// Returns whether the thread ended within `timeout`. If not, it may still use the store.
    /// Calling it again waits again for a thread that did not.
    pub(crate) fn shutdown(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let dropped = {
            let mut jobs = self.shared.jobs();
            self.shared.closed.store(true, Ordering::Release);
            std::mem::take(&mut *jobs)
        };
        self.shared.wake.notify_all();
        drop(dropped);
        let mut thread = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while thread.as_ref().is_some_and(|thread| !thread.is_finished()) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        if let Some(thread) = thread.take() {
            let _ = thread.join();
        }
        true
    }
}

/// How long dropping a worker that was not shut down waits for its thread.
const WITNESS_WORKER_DROP_TIMEOUT: Duration = Duration::from_secs(5);

impl Drop for WitnessWorker {
    fn drop(&mut self) {
        // Whoever shut it down has waited as long as they wanted.
        if !self.shared.is_closed() && !self.shutdown(WITNESS_WORKER_DROP_TIMEOUT) {
            warn!("An execution witness build is still running");
        }
    }
}

fn run_worker(shared: &WorkerShared, build: &impl Fn(WitnessJob, &(dyn Fn() -> bool + Sync))) {
    loop {
        let job = {
            let mut jobs = shared.jobs();
            loop {
                if shared.is_closed() {
                    return;
                }
                if let Some(job) = jobs.pop_front() {
                    break job;
                }
                jobs = shared
                    .wake
                    .wait(jobs)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let block_number = job.block_number;
        // A panicking build drops its job, waking its waiters, and the thread goes on.
        let build = AssertUnwindSafe(|| build(job, &|| shared.is_closed()));
        if std::panic::catch_unwind(build).is_err() {
            warn!(block = block_number, "Execution witness build panicked");
        }
    }
}

/// Builds the witness of `job`, unless `stopped` says to give up on it, which leaves nothing of it
/// in memory or in the database.
fn build_and_publish(store: &Store, job: WitnessJob, stopped: &(dyn Fn() -> bool + Sync)) {
    let WitnessJob {
        publisher,
        block_number,
        parent,
        inputs,
        queued_at,
    } = job;
    let block_hash = publisher.block_hash();
    let started = Instant::now();
    // The block's import checked the state its updates lead to.
    let parts = match &parent {
        WitnessParent::Trie(trie_ctx) => {
            collect_witness_parts(store, trie_ctx, inputs, PostState::Skip, stopped)
        }
        WitnessParent::Proofs(reader) => collect_proof_witness_parts(
            store,
            reader,
            std::slice::from_ref(&inputs),
            PostState::Skip,
            stopped,
        ),
    };
    let parts = match parts {
        Ok(parts) => parts,
        Err(_) if stopped() => return,
        Err(error) => {
            warn!(block = block_number, %error, "Failed to build execution witness");
            return;
        }
    };
    // Every node is read: release the parent state before serializing and writing.
    drop(parent);
    let collected = Instant::now();
    let collect_stats = parts.stats();
    let (json, json_stats) = match parts.rpc_json_with_stats() {
        Ok((json, json_stats)) => (Bytes::from(json), json_stats),
        Err(error) => {
            warn!(block = block_number, %error, "Failed to serialize execution witness");
            return;
        }
    };
    let serialized = Instant::now();
    if stopped() {
        return;
    }
    publisher.publish(json.clone());
    let published = Instant::now();
    // The nodes are freed once the witness is out.
    drop(parts);
    if let Err(error) = store.persist_witness_json(block_hash, block_number, &json) {
        warn!(block = block_number, %error, "Failed to store execution witness");
    }
    let persisted = Instant::now();
    let ms = |from: Instant, to: Instant| to.saturating_duration_since(from).as_secs_f64() * 1e3;
    info!(
        block = block_number,
        size_mb = format!("{:.2}", json.len() as f64 / (1024.0 * 1024.0)),
        queued_ms = format!("{:.1}", ms(queued_at, started)),
        collect_ms = format!("{:.1}", ms(started, collected)),
        json_ms = format!("{:.1}", ms(collected, serialized)),
        ready_ms = format!("{:.1}", ms(queued_at, published)),
        persist_ms = format!("{:.1}", ms(published, persisted)),
        phases = %collect_stats,
        json_phases = %json_stats,
        "Execution witness built"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::U256;
    use ethrex_common::constants::EMPTY_KECCAK_HASH;
    use ethrex_common::types::block_execution_witness::{GuestProgramState, RpcExecutionWitness};
    use ethrex_common::types::{AccountInfo, BlockHash, Genesis, GenesisAccount};
    use ethrex_common::utils::keccak;
    use ethrex_storage::{EngineType, WitnessSlot};
    use ethrex_trie::TrieLogger;

    fn address(n: u64) -> Address {
        Address::from_low_u64_be(n)
    }

    fn slot(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    fn code(n: u64) -> Vec<u8> {
        vec![0x60, n.to_le_bytes()[0], 0x00]
    }

    /// An account holding `slots` slots, slot `i` set to `i + 1`, and contract `code(n)` when
    /// it holds any.
    fn account(n: u64, slots: u64) -> GenesisAccount {
        GenesisAccount {
            code: if slots > 0 {
                code(n).into()
            } else {
                Bytes::new()
            },
            storage: (0..slots)
                .map(|i| (U256::from(i), U256::from(i + 1)))
                .collect(),
            balance: U256::from(1_000_000),
            nonce: 1,
        }
    }

    /// The parent state: contracts every way a block can replay storage, one of them with
    /// enough slots for a block's reads of it to be split into several batch reads, two with
    /// the same storage, among enough plain accounts for the state trie to branch a few levels
    /// deep and for the reads of the accounts to be split too.
    async fn parent_state() -> (Store, BlockHeader) {
        parent_state_on("", EngineType::InMemory).await
    }

    async fn parent_state_on(path: &str, engine: EngineType) -> (Store, BlockHeader) {
        let mut alloc = BTreeMap::new();
        for (n, slots) in [
            (1, 300),
            (2, 50),
            (3, 0),
            (5, 20),
            (6, 30),
            (7, 40),
            (9, 10),
            (10, 5),
            (11, 0),
            (13, 2000),
        ] {
            alloc.insert(address(n), account(n, slots));
        }
        let (deleted, read, beside) = shared_slots();
        for n in [14, 15] {
            alloc.insert(
                address(n),
                GenesisAccount {
                    storage: [deleted, read, beside]
                        .into_iter()
                        .map(|key| (U256::from(key), U256::from(key + 1)))
                        .collect(),
                    ..account(n, 0)
                },
            );
        }
        for n in 100..1600 {
            alloc.insert(address(n), account(n, 0));
        }
        let genesis = Genesis {
            alloc,
            ..Default::default()
        };
        let parent = genesis.get_block().header;
        let mut store = Store::new(path, engine).expect("store");
        store
            .add_initial_state(genesis)
            .await
            .expect("initialize genesis");
        (store, parent)
    }

    /// The slots of the storage trie accounts 14 and 15 share, `(deleted, read, beside)`,
    /// which root it at a branch of two children: the leaf of `deleted`, and a branch holding
    /// `read` and, under nibble 0, `beside`. Deleting `deleted` from one account collapses the
    /// root into that branch, which that account's trie lacks, so the branch is proved there
    /// along nibble 0, down to `beside`, although the other account's proof of `read` already
    /// holds the branch.
    fn shared_slots() -> (u64, u64, u64) {
        let nibbles = |key: &u64| {
            let hashed = hash_key(&slot(*key));
            (hashed[0] >> 4, hashed[0] & 0x0f)
        };
        let beside = (0u64..)
            .find(|key| nibbles(key).1 == 0)
            .expect("a slot hashing to a zero second nibble");
        let branch = nibbles(&beside).0;
        let read = (0u64..)
            .find(|key| nibbles(key).0 == branch && nibbles(key).1 != 0)
            .expect("a slot under the same first nibble");
        let deleted = (0u64..)
            .find(|key| nibbles(key).0 != branch)
            .expect("a slot under another first nibble");
        (deleted, read, beside)
    }

    fn child_of(parent: &BlockHeader) -> BlockHeader {
        BlockHeader {
            number: parent.number + 1,
            parent_hash: parent.hash(),
            ..Default::default()
        }
    }

    fn update(n: u64, slots: &[(u64, u64)]) -> AccountUpdate {
        let mut update = AccountUpdate::new(address(n));
        update.info = Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::from(n),
            nonce: 2,
        });
        for (key, value) in slots {
            update.added_storage.insert(slot(*key), U256::from(*value));
        }
        update
    }

    #[derive(Clone, Copy, Debug)]
    enum Case {
        /// Nothing read, nothing updated.
        Empty,
        /// Only withdrawals.
        Withdrawals,
        /// Reads and updates every way one account's storage can be replayed.
        Block,
        /// [`Case::Block`] plus accounts updated twice, which an import never hands over
        /// but the replay must take as the serial replay does.
        RepeatedUpdates,
        /// [`Case::Block`] plus reads of more accounts, and of more slots of one account,
        /// than one batch read takes on the pool, with some of those slots written.
        Wide,
        /// A slot deleted from one of two accounts whose storage tries are the same trie,
        /// while a slot of the other is read (see [`shared_slots`]).
        SharedStorage,
        /// Every slot but one deleted from one of those accounts, so its trie collapses twice,
        /// while the other account's trie loses one slot, and accounts removed from the state
        /// trie.
        #[cfg(feature = "ethrexdb")]
        Deletions,
    }

    fn inputs(header: &BlockHeader, case: Case) -> WitnessInputs {
        let mut reads = WitnessReads::default();
        let mut updates = Vec::new();
        let mut withdrawal_addresses = Vec::new();
        if !matches!(case, Case::Empty) {
            // An existing account and one that does not exist.
            withdrawal_addresses = vec![address(3), address(12)];
        }
        if matches!(case, Case::Block | Case::RepeatedUpdates | Case::Wide) {
            let mut read = |n: u64, slots: Vec<u64>| {
                reads
                    .state
                    .insert(address(n), slots.into_iter().map(slot).collect());
            };
            // Slots read, one twice and one missing, then written.
            read(1, (0..40).chain([5, 1000]).collect());
            // An account read without its storage, and plain accounts.
            read(2, vec![]);
            read(3, vec![]);
            for n in (100..400).step_by(7) {
                read(n, vec![]);
            }
            // A slot of an account that does not exist.
            read(4, vec![1]);
            // Accounts read, then destroyed or wiped and written again.
            read(5, vec![0, 1]);
            read(6, vec![2]);
            read(9, vec![0]);
            reads.codes = vec![keccak(code(1)), keccak(code(2)), keccak(code(1))];

            updates.push(update(1, &[(3, 0), (7, 99), (2000, 5)]));
            updates.push(update(3, &[]));
            updates.push(AccountUpdate::removed(address(5)));
            let mut wiped = update(6, &[(1, 7)]);
            wiped.removed_storage = true;
            updates.push(wiped);
            // Written without being read.
            updates.push(update(7, &[(0, 0), (100, 1)]));
            // Created.
            updates.push(update(8, &[(1, 1), (2, 2)]));
            // Destroyed without being read.
            updates.push(AccountUpdate::removed(address(11)));
            updates.push(update(101, &[]));
        }
        if matches!(case, Case::Wide) {
            for n in (400..1600).step_by(2) {
                reads.state.insert(address(n), vec![]);
            }
            // Read twice over, some slots missing, then some written and deleted.
            let slots: Vec<H256> = (0..1500).chain(1000..2600).map(slot).collect();
            reads.state.insert(address(13), slots);
            updates.push(update(
                13,
                &[(0, 0), (1, 9), (1999, 0), (2500, 1), (3000, 3)],
            ));
            updates.push(update(401, &[]));
            updates.push(AccountUpdate::removed(address(403)));
        }
        if matches!(case, Case::SharedStorage) {
            let (deleted, read, _) = shared_slots();
            reads.state.insert(address(14), vec![slot(read)]);
            updates.push(update(15, &[(deleted, 0)]));
        }
        #[cfg(feature = "ethrexdb")]
        if matches!(case, Case::Deletions) {
            let (deleted, read, beside) = shared_slots();
            reads.state.insert(address(14), vec![slot(beside)]);
            updates.push(update(14, &[(read, 0)]));
            updates.push(update(15, &[(deleted, 0), (beside, 0)]));
            for n in [3, 11, 100, 101, 1599] {
                updates.push(AccountUpdate::removed(address(n)));
            }
        }
        if matches!(case, Case::RepeatedUpdates) {
            updates.push(update(9, &[(0, 0), (50, 50)]));
            let mut wiped = update(9, &[(3, 3)]);
            wiped.removed_storage = true;
            updates.push(wiped);
            updates.push(AccountUpdate::removed(address(10)));
            updates.push(update(10, &[(1, 1)]));
        }
        // Execution hands its updates over in no particular order.
        updates.reverse();
        WitnessInputs {
            header: header.clone(),
            withdrawal_addresses,
            account_updates: updates,
            reads,
        }
    }

    /// The parts as the replay built them one account after another: every account read
    /// first, then `Store::apply_account_updates_from_trie_with_witness_in_ctx` over every
    /// update.
    #[derive(Clone)]
    struct SerialParts {
        initial_state_root: H256,
        post_state_root: H256,
        nodes: Vec<Node>,
        storage_accounts: BTreeSet<Address>,
        codes: Vec<Vec<u8>>,
        block_headers_bytes: Vec<Vec<u8>>,
        first_block_number: u64,
    }

    fn serial_parts(
        store: &Store,
        trie_ctx: &TrieReadContext,
        inputs: WitnessInputs,
    ) -> SerialParts {
        let WitnessInputs {
            header,
            withdrawal_addresses,
            account_updates,
            reads,
        } = inputs;
        let trie = trie_ctx.open_state_trie().expect("parent state trie");
        let initial_state_root = trie.hash_no_commit(&NativeCrypto);
        let (trie_witness, trie) = TrieLogger::open_trie(trie);
        let mut storage_accounts: BTreeSet<Address> = account_updates
            .iter()
            .map(|update| update.address)
            .collect();
        let root_node = trie.root_node().expect("root node");
        for address in &withdrawal_addresses {
            trie.get(&hash_address(address))
                .expect("withdrawal account");
        }
        let mut used_storage_tries = HashMap::new();
        for (account, keys) in &reads.state {
            let encoded_account = trie.get(&hash_address(account)).expect("account");
            if keys.is_empty() {
                continue;
            }
            let Some(encoded_account) = encoded_account else {
                continue;
            };
            let account_state = AccountState::decode(&encoded_account).expect("account state");
            let storage_trie = trie_ctx
                .open_storage_trie(keccak(account), account_state.storage_root)
                .expect("storage trie");
            let (storage_trie_witness, storage_trie) = TrieLogger::open_trie(storage_trie);
            for key in keys {
                storage_trie.get(&hash_key(key)).expect("slot");
            }
            used_storage_tries.insert(*account, (storage_trie_witness, storage_trie));
        }
        let codes = crate::unique_code_hashes(&reads.codes)
            .into_iter()
            .map(|code_hash| {
                store
                    .get_account_code(code_hash)
                    .expect("code read")
                    .expect("code stored")
                    .code()
                    .to_vec()
            })
            .collect();
        let (storage_tries_after_update, account_updates_list) = store
            .apply_account_updates_from_trie_with_witness_in_ctx(
                trie,
                &account_updates,
                used_storage_tries,
                Some(trie_ctx),
            )
            .expect("updates apply");
        let mut nodes = Vec::new();
        for (address, (witness, _storage_trie)) in storage_tries_after_update {
            nodes.extend(std::mem::take(&mut *witness.lock().expect("witness lock")).into_values());
            storage_accounts.insert(address);
        }
        nodes
            .extend(std::mem::take(&mut *trie_witness.lock().expect("witness lock")).into_values());
        if nodes.is_empty()
            && let Some(root) = root_node
        {
            nodes.push((*root).clone());
        }
        let block_headers_bytes =
            collect_block_headers(store, &header, &header, &reads.block_hashes).expect("headers");
        SerialParts {
            initial_state_root,
            post_state_root: account_updates_list.state_trie_hash,
            nodes,
            storage_accounts,
            codes,
            block_headers_bytes,
            first_block_number: header.number,
        }
    }

    /// The conversion `generate_witness_for_blocks` makes: every node embedded in its parent
    /// from the state root and from each storage root the nodes reach.
    fn embedded_witness(parts: SerialParts) -> ExecutionWitness {
        let nodes: BTreeMap<H256, Node> = parts
            .nodes
            .into_iter()
            .map(|node| {
                (
                    node.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
                    node,
                )
            })
            .collect();
        let state_trie_root = match Trie::get_embedded_root(&nodes, parts.initial_state_root)
            .expect("state root embeds")
        {
            NodeRef::Node(root, _) => Some((*root).clone()),
            NodeRef::Hash(_) => None,
        };
        let state_trie = match &state_trie_root {
            Some(root) => Trie::new_temp_with_root(root.clone().into()),
            None => Trie::new_temp(),
        };
        let mut storage_trie_roots = BTreeMap::new();
        for address in &parts.storage_accounts {
            let hashed_address = hash_address(address);
            let Some(encoded_account) = state_trie.get(&hashed_address).expect("account lookup")
            else {
                continue;
            };
            let storage_root = AccountState::decode(&encoded_account)
                .expect("account state")
                .storage_root;
            if storage_root == *EMPTY_TRIE_HASH || !nodes.contains_key(&storage_root) {
                continue;
            }
            let NodeRef::Node(node, _) =
                Trie::get_embedded_root(&nodes, storage_root).expect("storage root embeds")
            else {
                panic!("a storage root the nodes hold embeds as a node");
            };
            storage_trie_roots.insert(H256::from_slice(&hashed_address), (*node).clone());
        }
        ExecutionWitness {
            codes: parts.codes,
            block_headers_bytes: parts.block_headers_bytes,
            first_block_number: parts.first_block_number,
            chain_config: ChainConfig::default(),
            state_trie_root,
            storage_trie_roots,
        }
    }

    fn rpc_json(witness: ExecutionWitness) -> Vec<u8> {
        serde_json::to_vec(&RpcExecutionWitness::try_from(witness).expect("rpc witness"))
            .expect("serialize")
    }

    fn sorted_encodings<'a>(nodes: impl Iterator<Item = &'a Node>) -> Vec<Vec<u8>> {
        let mut encoded: Vec<Vec<u8>> = nodes.map(Node::encode_to_vec).collect();
        encoded.sort();
        encoded.dedup();
        encoded
    }

    const CASES: [Case; 5] = [
        Case::Empty,
        Case::Withdrawals,
        Case::Block,
        Case::RepeatedUpdates,
        Case::Wide,
    ];

    #[tokio::test]
    async fn parallel_replay_and_direct_json_match_the_serial_replay_and_its_conversion() {
        let (store, parent) = parent_state().await;
        let header = child_of(&parent);
        let trie_ctx = store
            .open_trie_read_context(parent.state_root)
            .expect("parent state");
        for case in CASES {
            let serial = serial_parts(&store, &trie_ctx, inputs(&header, case));
            let expected_json = rpc_json(embedded_witness(serial.clone()));
            for post_state in [PostState::Hash, PostState::Skip] {
                let case_inputs = || inputs(&header, case);
                let parallel =
                    collect_witness_parts(&store, &trie_ctx, case_inputs(), post_state, &|| false)
                        .expect("parallel replay");
                let one_by_one =
                    collect(&store, &trie_ctx, case_inputs(), false, post_state, &|| {
                        false
                    })
                    .expect("serial replay");
                let label = format!("{case:?} {post_state:?}");
                for parts in [parallel, one_by_one] {
                    assert_eq!(
                        parts.initial_state_root, serial.initial_state_root,
                        "{label}"
                    );
                    assert_eq!(
                        parts.post_state_root,
                        (post_state == PostState::Hash).then_some(serial.post_state_root),
                        "{label}"
                    );
                    assert_eq!(parts.storage_accounts, serial.storage_accounts, "{label}");
                    assert_eq!(parts.codes, serial.codes, "{label}");
                    assert_eq!(
                        parts.block_headers_bytes, serial.block_headers_bytes,
                        "{label}"
                    );
                    assert_eq!(
                        sorted_encodings(parts.nodes.iter().map(|recorded| &recorded.node)),
                        sorted_encodings(serial.nodes.iter()),
                        "{label}: the same nodes are recorded"
                    );
                    for recorded in &parts.nodes {
                        assert_eq!(
                            recorded.encoded,
                            recorded.node.encode_to_vec(),
                            "{label}: a node is stored as it encodes"
                        );
                        assert_eq!(recorded.hash, keccak(&recorded.encoded), "{label}");
                    }
                    for parallel_json in [false, true] {
                        let json = on_witness_pool(|on_pool| {
                            parts.write_rpc_json(parallel_json && on_pool)
                        })
                        .expect("direct json")
                        .0;
                        assert_eq!(
                            json, expected_json,
                            "{label}: the direct JSON is the converted witness's, byte for byte"
                        );
                    }
                    assert_eq!(
                        rpc_json(
                            parts
                                .into_execution_witness(ChainConfig::default())
                                .expect("embedded witness")
                        ),
                        expected_json,
                        "{label}"
                    );
                }
            }
        }
    }

    /// The JSON written in parallel is the one written serially, byte for byte, whatever the
    /// lists hold: empty lists and items, single items, and more items than one task writes.
    #[cfg(feature = "rayon")]
    #[test]
    fn json_written_in_parallel_matches_the_serial_writer() {
        let item = |n: usize| -> Vec<u8> { (0..n).map(|i| (i * 7 + n) as u8).collect() };
        let many: Vec<Vec<u8>> = (0..3 * PARALLEL_WRITE_CHUNK + 5)
            .map(|n| item(n % 600))
            .collect();
        let lists: [Vec<Vec<u8>>; 6] = [
            vec![],
            vec![vec![]],
            vec![item(1)],
            vec![item(40_000), vec![], item(3)],
            many[..PARALLEL_WRITE_CHUNK].to_vec(),
            many.clone(),
        ];
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .build()
            .expect("pool");
        let keys: &[Vec<u8>] = &[];
        for state in &lists {
            for codes in &lists {
                for headers in [&lists[0], &lists[2], &lists[5]] {
                    let parallel =
                        pool.install(|| write_witness_json_parallel(state, codes, headers));
                    assert_eq!(parallel, write_witness_json(state, keys, codes, headers));
                }
            }
        }
    }

    /// Accounts whose storage tries are the same trie SHALL have its nodes walked once when the
    /// witness is written as JSON, and once embedded: the walk takes in no node twice, and the
    /// JSON is still the converted witness's.
    #[tokio::test]
    async fn a_storage_trie_accounts_share_is_walked_once() {
        let (store, parent) = parent_state().await;
        let header = child_of(&parent);
        let trie_ctx = store
            .open_trie_read_context(parent.state_root)
            .expect("parent state");
        let parts = collect_witness_parts(
            &store,
            &trie_ctx,
            inputs(&header, Case::SharedStorage),
            PostState::Skip,
            &|| false,
        )
        .expect("replay");
        assert!(
            parts.storage_accounts.contains(&address(14))
                && parts.storage_accounts.contains(&address(15)),
            "both accounts' storage tries are embedded"
        );
        let (json, stats) = parts.rpc_json_with_stats().expect("json");
        let rpc: RpcExecutionWitness = serde_json::from_slice(&json).expect("parse");
        assert_eq!(stats.walked, rpc.state.len(), "no node is walked twice");
        let witness = parts
            .into_execution_witness(ChainConfig::default())
            .expect("embedded");
        let (first, second) = (
            H256::from_slice(&hash_address(&address(14))),
            H256::from_slice(&hash_address(&address(15))),
        );
        assert_eq!(
            witness.storage_trie_roots.get(&first),
            witness.storage_trie_roots.get(&second),
            "the accounts share one embedded trie"
        );
        assert!(witness.storage_trie_roots.contains_key(&first));
        assert_eq!(rpc_json(witness), json);
    }

    /// The witness the replay records, with the state the updates lead to left unhashed as
    /// a block's import leaves it, lets a guest apply the block's updates and reach the state
    /// root the replay hashes when asked to.
    #[tokio::test]
    async fn the_parallel_replays_witness_lets_a_guest_apply_the_updates() {
        let (store, parent) = parent_state().await;
        let header = child_of(&parent);
        let trie_ctx = store
            .open_trie_read_context(parent.state_root)
            .expect("parent state");
        for case in [Case::Block, Case::Wide] {
            let replay = |post_state| {
                let inputs = inputs(&header, case);
                collect_witness_parts(&store, &trie_ctx, inputs, post_state, &|| false)
                    .expect("parallel replay")
            };
            let post_state_root = replay(PostState::Hash).post_state_root().expect("hashed");
            let parts = replay(PostState::Skip);
            assert_eq!(parts.post_state_root(), None);
            let rpc: RpcExecutionWitness =
                serde_json::from_slice(&parts.into_rpc_json().expect("json")).expect("parse");
            let witness = rpc
                .into_execution_witness(
                    store.get_chain_config(),
                    header.number,
                    std::slice::from_ref(&parent),
                    &NativeCrypto,
                )
                .expect("witness");
            let mut guest = GuestProgramState::from_witness(witness, &NativeCrypto).expect("guest");
            guest
                .apply_account_updates(&inputs(&header, case).account_updates, &NativeCrypto)
                .expect("the witness holds every node the updates need");
            assert_eq!(
                guest.state_trie_root(&NativeCrypto).expect("guest root"),
                post_state_root,
                "{case:?}"
            );
        }
    }

    /// A block whose one update is `update`, on `header`'s parent.
    fn one_update(header: &BlockHeader, update: &AccountUpdate) -> WitnessInputs {
        WitnessInputs {
            header: header.clone(),
            withdrawal_addresses: Vec::new(),
            account_updates: vec![update.clone()],
            reads: WitnessReads::default(),
        }
    }

    /// Clearing one child of a two-child branch collapses the branch onto the other child when
    /// cleared before a slot is written under a third child, and does not when cleared after.
    /// A block doing both SHALL have one witness whatever order its map iterates the two
    /// writes in: the same bytes from the store's replay, from the replay on and off the pool,
    /// and on EthrexDB from proofs; and the guest SHALL apply the block's update on it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_witness_is_the_same_whatever_order_slot_writes_iterate_in() {
        let (store, parent) = parent_state().await;
        let trie_ctx = store
            .open_trie_read_context(parent.state_root)
            .expect("parent state");
        // Account 15's storage trie roots at a branch of `deleted`'s leaf and of a branch
        // holding `read`.
        let (deleted, read, _) = shared_slots();
        let first_nibble = |key: u64| hash_key(&slot(key))[0] >> 4;
        let written = (0u64..)
            .find(|key| ![first_nibble(deleted), first_nibble(read)].contains(&first_nibble(*key)))
            .expect("a slot under a third child of the root");
        // Maps of the same two writes, built until each order was iterated.
        let mut by_order: [Option<AccountUpdate>; 2] = [None, None];
        for _ in 0..64 {
            let update = update(15, &[(deleted, 0), (written, 1)]);
            let clears_first = update
                .added_storage
                .values()
                .next()
                .is_some_and(U256::is_zero);
            by_order[usize::from(clears_first)].get_or_insert(update);
        }
        let [Some(writes_first), Some(clears_first)] = by_order else {
            panic!("maps iterated the two writes both ways");
        };
        let orders = [
            ("written first", &writes_first),
            ("cleared first", &clears_first),
        ];

        let mut header = child_of(&parent);
        header.state_root =
            serial_parts(&store, &trie_ctx, one_update(&header, &writes_first)).post_state_root;
        let expected = rpc_json(embedded_witness(serial_parts(
            &store,
            &trie_ctx,
            one_update(&header, &writes_first),
        )));
        for (order, update) in orders {
            let serial = serial_parts(&store, &trie_ctx, one_update(&header, update));
            assert_eq!(serial.post_state_root, header.state_root, "{order}");
            assert_eq!(
                rpc_json(embedded_witness(serial)),
                expected,
                "{order}: the store's replay"
            );
            let parallel = collect_witness_parts(
                &store,
                &trie_ctx,
                one_update(&header, update),
                PostState::Hash,
                &|| false,
            )
            .expect("parallel replay");
            let one_by_one = collect(
                &store,
                &trie_ctx,
                one_update(&header, update),
                false,
                PostState::Hash,
                &|| false,
            )
            .expect("serial replay");
            for parts in [parallel, one_by_one] {
                assert_eq!(parts.post_state_root(), Some(header.state_root), "{order}");
                assert_eq!(
                    parts.into_rpc_json().expect("json"),
                    expected,
                    "{order}: the replay"
                );
            }
        }

        let rpc: RpcExecutionWitness = serde_json::from_slice(&expected).expect("parse");
        let witness = rpc
            .into_execution_witness(
                store.get_chain_config(),
                header.number,
                std::slice::from_ref(&parent),
                &NativeCrypto,
            )
            .expect("witness");
        for (order, update) in orders {
            let mut guest =
                GuestProgramState::from_witness(witness.clone(), &NativeCrypto).expect("guest");
            guest
                .apply_account_updates(std::slice::from_ref(update), &NativeCrypto)
                .expect("the witness holds every node the update needs");
            assert_eq!(
                guest.state_trie_root(&NativeCrypto).expect("guest root"),
                header.state_root,
                "{order}"
            );
        }

        #[cfg(feature = "ethrexdb")]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().to_str().expect("utf-8");
            let (proved_store, proved_parent) =
                parent_state_on(path, EngineType::EthrexDbHybrid).await;
            assert!(proved_store.is_inline_merkle_v2());
            assert_eq!(proved_parent.hash(), parent.hash());
            let reader = proved_store
                .open_inline_merkle_v2_proof_reader(parent.state_root)
                .expect("open reader")
                .expect("parent state");
            for (order, update) in orders {
                let blocks = [one_update(&header, update)];
                let parallel = collect_proof_witness_parts(
                    &proved_store,
                    &reader,
                    &blocks,
                    PostState::Hash,
                    &|| false,
                )
                .expect("parallel build");
                assert_eq!(
                    parallel.rpc_json_with_stats().expect("json").0,
                    expected,
                    "{order}: from proofs"
                );
                let serial = proofs::collect(
                    &proved_store,
                    &reader,
                    &blocks,
                    false,
                    PostState::Hash,
                    &|| false,
                )
                .expect("serial build");
                assert_eq!(
                    serial.into_rpc_json().expect("json"),
                    expected,
                    "{order}: from proofs, serially"
                );
            }
        }
    }

    /// Headers `1..=count` on top of `parent`, each stored, oldest first.
    async fn stored_chain(store: &Store, parent: &BlockHeader, count: u64) -> Vec<BlockHeader> {
        let mut headers = Vec::new();
        let mut parent = parent.clone();
        for _ in 0..count {
            let header = child_of(&parent);
            headers.push(header.clone());
            parent = header;
        }
        store
            .add_block_headers(headers.clone())
            .await
            .expect("headers stored");
        headers
    }

    /// The headers a witness carries SHALL run from the block `BLOCKHASH` reached, or the
    /// first block's parent, to the last block's parent, for one block and for a range; a
    /// hash read for a block that is not an ancestor SHALL fail the collection at that
    /// block's height, never walking to genesis or past it.
    #[tokio::test]
    async fn block_headers_stop_at_the_oldest_block_read_and_reject_a_non_ancestor() {
        let (store, genesis) = parent_state().await;
        let chain = stored_chain(&store, &genesis, 3).await;
        let block = child_of(&chain[2]);
        let encoded = |index: usize| chain[index].encode_to_vec();

        let reads = HashMap::from([(1, chain[0].hash()), (3, chain[2].hash())]);
        let headers = collect_block_headers(&store, &block, &block, &reads).expect("headers");
        assert_eq!(headers, vec![encoded(2), encoded(1), encoded(0)]);
        let headers =
            collect_block_headers(&store, &block, &block, &HashMap::new()).expect("headers");
        assert_eq!(headers, vec![encoded(2)]);

        let range = |reads: &HashMap<u64, H256>| {
            collect_block_headers(&store, &chain[1], &block, reads).expect("headers")
        };
        assert_eq!(
            range(&HashMap::new()),
            vec![encoded(2), encoded(1), encoded(0)]
        );
        assert_eq!(
            range(&HashMap::from([(0, genesis.hash())])),
            vec![encoded(2), encoded(1), encoded(0), genesis.encode_to_vec()]
        );

        for number in [0, 1] {
            let reads = HashMap::from([(number, H256::repeat_byte(0x99))]);
            match collect_block_headers(&store, &block, &block, &reads) {
                Err(ChainError::WitnessGeneration(message)) => assert!(
                    message.contains(&format!("block {number} is not an ancestor")),
                    "{message}"
                ),
                other => panic!("expected a non-ancestor, got {other:?}"),
            }
        }
    }

    /// The parent state of `parent`'s child, pinned as the import pins it for the witness
    /// thread: its trie nodes, or on EthrexDB a reader proving it.
    fn pinned_parent(store: &Store, parent: &BlockHeader) -> WitnessParent {
        if store.is_inline_merkle_v2() {
            return WitnessParent::Proofs(
                store
                    .open_inline_merkle_v2_proof_reader(parent.state_root)
                    .expect("open reader")
                    .expect("parent state"),
            );
        }
        WitnessParent::Trie(Box::new(
            store
                .open_trie_read_context(parent.state_root)
                .expect("parent state"),
        ))
    }

    /// Shutting the worker down SHALL drop the jobs waiting, releasing their parent states
    /// and waking their requests with nothing, drop jobs submitted afterwards, join its
    /// thread, and do nothing more when called again or on drop.
    #[tokio::test]
    async fn shutdown_drops_the_jobs_joins_the_thread_and_runs_once() {
        let (store, parent) = parent_state().await;
        assert_shutdown_drops_the_jobs_joins_the_thread_and_runs_once(store, parent).await;
    }

    /// The same on EthrexDB, whose jobs pin readers of their parent states; the store then
    /// shuts down cleanly.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn on_ethrexdb_shutdown_drops_the_jobs_joins_the_thread_and_runs_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_str().expect("utf-8");
        let (store, parent) = parent_state_on(path, EngineType::EthrexDbHybrid).await;
        assert_shutdown_drops_the_jobs_joins_the_thread_and_runs_once(store.clone(), parent).await;
        store.shutdown().await.expect("store shuts down");
    }

    async fn assert_shutdown_drops_the_jobs_joins_the_thread_and_runs_once(
        store: Store,
        parent: BlockHeader,
    ) {
        let header = child_of(&parent);
        let cache = store.witness_cache();
        let worker = WitnessWorker::without_thread();
        let job = |n: u64| {
            let hash = H256::from_low_u64_be(n);
            let publisher = cache.begin(hash).expect("nothing kept or in flight");
            let WitnessSlot::Pending(waiter) = cache.slot(hash) else {
                panic!("a request waits for the job");
            };
            let job = WitnessJob {
                publisher,
                block_number: n,
                parent: pinned_parent(&store, &parent),
                inputs: inputs(&header, Case::Empty),
                queued_at: Instant::now(),
            };
            (job, tokio::spawn(waiter.wait()))
        };

        let (first, first_waiter) = job(1);
        let (second, second_waiter) = job(2);
        worker.submit(first);
        worker.submit(second);
        assert_eq!(worker.queued(), 2);
        assert!(worker.shutdown(Duration::ZERO));
        assert_eq!(worker.queued(), 0);
        // A job's waiter wakes with nothing once the job, and the parent state it pins, is
        // dropped.
        assert_eq!(first_waiter.await.expect("waiter"), None);
        assert_eq!(second_waiter.await.expect("waiter"), None);

        let (late, late_waiter) = job(3);
        worker.submit(late);
        assert_eq!(worker.queued(), 0, "nothing is queued once shut down");
        assert_eq!(late_waiter.await.expect("waiter"), None);
        assert!(worker.shutdown(Duration::ZERO));
        drop(worker);

        let worker = WitnessWorker::spawn(store.clone()).expect("worker");
        assert!(worker.shutdown(Duration::from_secs(20)));
        assert!(
            worker.thread.lock().expect("thread lock").is_none(),
            "the thread is joined"
        );
        assert!(worker.shutdown(Duration::ZERO));
    }

    /// Shutting the worker down SHALL not wait for a build longer than it is told to, and SHALL
    /// say whether the build may still be running. Dropping the worker then SHALL not wait again.
    #[tokio::test]
    async fn shutdown_does_not_wait_for_a_build_that_does_not_end() {
        let (store, parent) = parent_state().await;
        let header = child_of(&parent);
        let job = |n: u64| WitnessJob {
            publisher: store
                .witness_cache()
                .begin(H256::from_low_u64_be(n))
                .expect("nothing in flight"),
            block_number: n,
            parent: pinned_parent(&store, &parent),
            inputs: inputs(&header, Case::Empty),
            queued_at: Instant::now(),
        };
        let blocked_build = || {
            let (building, is_building) = std::sync::mpsc::channel();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let worker = WitnessWorker::spawn_with(move |_job, _stopped| {
                building.send(()).expect("the test waits");
                let _ = released.recv();
            });
            (worker.expect("worker"), is_building, release)
        };

        let (worker, is_building, release) = blocked_build();
        worker.submit(job(1));
        is_building.recv().expect("a build");
        let started = Instant::now();
        assert!(!worker.shutdown(Duration::from_millis(50)));
        assert!(started.elapsed() >= Duration::from_millis(50));
        drop(release);
        assert!(worker.shutdown(Duration::from_secs(20)), "it ended since");

        let (worker, is_building, release) = blocked_build();
        worker.submit(job(2));
        is_building.recv().expect("a build");
        assert!(!worker.shutdown(Duration::from_millis(50)));
        let started = Instant::now();
        drop(worker);
        assert!(started.elapsed() < WITNESS_WORKER_DROP_TIMEOUT / 2);
        drop(release);

        // A build that looks whether to go on ends at once.
        let (building, is_building) = std::sync::mpsc::channel();
        let worker = WitnessWorker::spawn_with(move |_job, stopped| {
            building.send(()).expect("the test waits");
            while !stopped() {
                std::thread::sleep(Duration::from_millis(1));
            }
        })
        .expect("worker");
        worker.submit(job(3));
        is_building.recv().expect("a build");
        assert!(worker.shutdown(Duration::from_secs(20)));
    }

    /// A build that is stopped SHALL leave no witness, and one that is not SHALL.
    async fn assert_a_stopped_build_leaves_no_witness(store: Store, parent: BlockHeader) {
        let header = child_of(&parent);
        for (n, stopped) in [(1, true), (2, false)] {
            let hash = H256::from_low_u64_be(n);
            let cache = store.witness_cache();
            let job = WitnessJob {
                publisher: cache.begin(hash).expect("nothing in flight"),
                block_number: n,
                parent: pinned_parent(&store, &parent),
                inputs: inputs(&header, Case::Empty),
                queued_at: Instant::now(),
            };
            build_and_publish(&store, job, &|| stopped);
            assert_eq!(cache.get(&hash).is_none(), stopped);
            assert!(!cache.is_in_flight(&hash));
            let persisted = store.read_persisted_witness_json(n, hash).expect("read");
            assert_eq!(persisted.is_none(), stopped);
        }
    }

    #[tokio::test]
    async fn a_stopped_build_leaves_no_witness() {
        let (store, parent) = parent_state().await;
        assert_a_stopped_build_leaves_no_witness(store, parent).await;
    }

    /// The same on EthrexDB, whose witnesses are proofs.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn on_ethrexdb_a_stopped_build_leaves_no_witness() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_str().expect("utf-8");
        let (store, parent) = parent_state_on(path, EngineType::EthrexDbHybrid).await;
        assert_a_stopped_build_leaves_no_witness(store, parent).await;
    }

    /// The proofs or the trie nodes of a large block take long, so a build SHALL stop between
    /// them, and not only once it has them all.
    fn assert_a_build_stops_before_its_end(store: &Store, parent: &BlockHeader) {
        let (cache, hash) = (store.witness_cache(), H256::from_low_u64_be(1));
        let job = WitnessJob {
            publisher: cache.begin(hash).expect("nothing in flight"),
            block_number: 1,
            parent: pinned_parent(store, parent),
            inputs: inputs(&child_of(parent), Case::Empty),
            queued_at: Instant::now(),
        };
        // Says no the first time only, so a build that asks just once goes on.
        let asked = AtomicBool::new(false);
        build_and_publish(store, job, &|| asked.swap(true, Ordering::SeqCst));
        assert!(cache.get(&hash).is_none());
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn on_ethrexdb_a_build_stops_between_its_proofs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_str().expect("utf-8");
        let (store, parent) = parent_state_on(path, EngineType::EthrexDbHybrid).await;
        assert_a_build_stops_before_its_end(&store, &parent);
    }

    /// A build that replays trie nodes SHALL ask whether to stop between any two of its steps:
    /// the batch of accounts, each account's storage, each slot written, each bytecode, each
    /// update of the state trie. Told to stop at any of them, it SHALL give up without a witness
    /// and go through no other step.
    fn assert_a_replay_of_trie_nodes_stops_at_any_step(store: &Store, parent: &BlockHeader) {
        let header = child_of(parent);
        let trie_ctx = store
            .open_trie_read_context(parent.state_root)
            .expect("parent state");
        let build = |case: Case, parallel: bool, stop_at: usize| {
            let asked = std::sync::atomic::AtomicUsize::new(0);
            let stop = || asked.fetch_add(1, Ordering::Relaxed) >= stop_at;
            let (inputs, post_state) = (inputs(&header, case), PostState::Skip);
            let built = if parallel {
                collect_witness_parts(store, &trie_ctx, inputs, post_state, &stop)
            } else {
                collect(store, &trie_ctx, inputs, false, post_state, &stop)
            };
            let stopped_early = match built {
                Ok(_) => false,
                Err(error) if error.to_string() == stopped().to_string() => true,
                Err(error) => panic!("expected a stopped build, got {error}"),
            };
            (stopped_early, asked.load(Ordering::Relaxed))
        };

        for case in [Case::Block, Case::Wide] {
            let (stopped_early, steps) = build(case, false, usize::MAX);
            assert!(!stopped_early);
            let WitnessInputs {
                account_updates,
                reads,
                ..
            } = inputs(&header, case);
            let accounts: BTreeSet<Address> = (reads.state.keys().copied())
                .chain(account_updates.iter().map(|update| update.address))
                .collect();
            let written: usize = (account_updates.iter())
                .filter(|update| !update.removed)
                .map(|update| update.added_storage.len())
                .sum();
            let codes = crate::unique_code_hashes(&reads.codes).len();
            assert!(accounts.len() > 5 && written > 5 && codes > 0, "{case:?}");
            assert_eq!(
                steps,
                1 + accounts.len() + written + codes + account_updates.len(),
                "{case:?}"
            );
            assert_eq!(build(case, true, usize::MAX), (false, steps), "{case:?}");
            // Every step of the small one, and some of the other.
            let stride = if matches!(case, Case::Block) { 1 } else { 97 };
            for stop_at in (0..steps).step_by(stride) {
                let (stopped_early, asked) = build(case, false, stop_at);
                assert!(stopped_early, "{case:?}: step {stop_at} of {steps}");
                // The reads of the accounts and the storage replays are asked each on their own.
                let most = stop_at + if stop_at == 0 { 2 } else { 1 };
                assert_eq!(asked, most, "{case:?}: step {stop_at} of {steps}");
                assert!(build(case, true, stop_at).0, "{case:?}: step {stop_at}");
            }
        }
        assert_a_build_stops_before_its_end(store, parent);
    }

    #[tokio::test]
    async fn a_replay_of_trie_nodes_stops_at_any_step() {
        let (store, parent) = parent_state().await;
        assert_a_replay_of_trie_nodes_stops_at_any_step(&store, &parent);
    }

    /// The same on RocksDB, which is only built here along with EthrexDB.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn on_rocksdb_a_replay_of_trie_nodes_stops_at_any_step() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_str().expect("utf-8");
        let (store, parent) = parent_state_on(path, EngineType::RocksDB).await;
        assert!(!store.is_inline_merkle_v2());
        assert_a_replay_of_trie_nodes_stops_at_any_step(&store, &parent);
    }

    impl WitnessWorker {
        /// A worker whose thread never runs, so the jobs it takes stay queued.
        fn without_thread() -> Self {
            Self {
                shared: Arc::new(WorkerShared::default()),
                thread: Mutex::new(None),
            }
        }
    }

    #[tokio::test]
    async fn a_full_queue_drops_its_oldest_jobs_and_wakes_their_waiters_with_nothing() {
        let (store, parent) = parent_state().await;
        assert_a_full_queue_drops_its_oldest_jobs(store, parent).await;
    }

    /// The same on EthrexDB, where each queued job pins a reader of its parent state.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn on_ethrexdb_a_full_queue_drops_its_oldest_jobs_and_wakes_their_waiters_with_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_str().expect("utf-8");
        let (store, parent) = parent_state_on(path, EngineType::EthrexDbHybrid).await;
        assert_a_full_queue_drops_its_oldest_jobs(store, parent).await;
    }

    async fn assert_a_full_queue_drops_its_oldest_jobs(store: Store, parent: BlockHeader) {
        let header = child_of(&parent);
        let worker = WitnessWorker::without_thread();
        let cache = store.witness_cache();
        let hashes: Vec<BlockHash> = (0..6).map(H256::from_low_u64_be).collect();
        let mut waiters = Vec::new();
        for (number, hash) in (0u64..).zip(&hashes) {
            let publisher = cache.begin(*hash).expect("nothing kept or in flight");
            let WitnessSlot::Pending(waiter) = cache.slot(*hash) else {
                panic!("a request waits for the queued build");
            };
            waiters.push(tokio::spawn(waiter.wait()));
            worker.submit(WitnessJob {
                publisher,
                block_number: number,
                parent: pinned_parent(&store, &parent),
                inputs: inputs(&header, Case::Empty),
                queued_at: Instant::now(),
            });
        }
        let dropped = hashes.len() - WITNESS_QUEUE_DEPTH;
        assert_eq!(worker.queued(), WITNESS_QUEUE_DEPTH);
        for (index, hash) in hashes.iter().enumerate() {
            assert_eq!(cache.is_in_flight(hash), index >= dropped, "block {index}");
        }
        let mut waiters = waiters.into_iter();
        for waiter in waiters.by_ref().take(dropped) {
            assert_eq!(waiter.await.expect("waiter"), None);
        }
        // Stopping the worker drops what it has queued.
        drop(worker);
        for waiter in waiters {
            assert_eq!(waiter.await.expect("waiter"), None);
        }
        assert!(hashes.iter().all(|hash| !cache.is_in_flight(hash)));
    }

    /// The JSON `debug_executionWitness` answers with for `witness`.
    #[cfg(feature = "ethrexdb")]
    fn to_json_bytes(witness: ExecutionWitness) -> Vec<u8> {
        RpcExecutionWitness::try_from(witness)
            .expect("rpc witness")
            .to_json_bytes()
    }

    /// On EthrexDB, the witness built on tries backed by proofs SHALL be, as JSON written
    /// straight from its nodes and through the embedded tries, the bytes of the witness a store
    /// holding the same state as trie nodes replays, for every case and with or without the
    /// pool. Hashing the state the updates lead to, it SHALL reach the root that replay
    /// reaches, and fail when the block's header names another.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread")]
    async fn proof_witnesses_match_the_trie_replay_on_ethrexdb() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_str().expect("utf-8");
        let (store, parent) = parent_state_on(path, EngineType::EthrexDbHybrid).await;
        assert!(store.is_inline_merkle_v2());
        let (trie_store, trie_parent) = parent_state().await;
        assert_eq!(parent.state_root, trie_parent.state_root);
        let trie_ctx = trie_store
            .open_trie_read_context(parent.state_root)
            .expect("parent state");
        let chain_config = store.get_chain_config();
        let reader = store
            .open_inline_merkle_v2_proof_reader(parent.state_root)
            .expect("open reader")
            .expect("parent state");
        for case in CASES
            .into_iter()
            .chain([Case::SharedStorage, Case::Deletions])
        {
            // Built once, its header then naming the state root the trie replay reaches.
            let mut inputs = inputs(&child_of(&parent), case);
            let replayed = collect(
                &trie_store,
                &trie_ctx,
                inputs.clone(),
                false,
                PostState::Hash,
                &|| false,
            )
            .expect("trie replay");
            let post_state_root = replayed.post_state_root().expect("hashed");
            inputs.header.state_root = post_state_root;
            let expected = replayed.into_rpc_json().expect("json");
            let blocks = std::slice::from_ref(&inputs);
            for post_state in [PostState::Hash, PostState::Skip] {
                let label = format!("{case:?} {post_state:?}");
                let parallel =
                    collect_proof_witness_parts(&store, &reader, blocks, post_state, &|| false)
                        .expect("parallel build");
                let serial = proofs::collect(&store, &reader, blocks, false, post_state, &|| false)
                    .expect("serial build");
                let hashed = (post_state == PostState::Hash).then_some(post_state_root);
                assert_eq!(parallel.post_state_root(), hashed, "{label}");
                assert_eq!(serial.post_state_root(), hashed, "{label}");
                let (json, _) = parallel.rpc_json_with_stats().expect("json");
                assert_eq!(json, expected, "{label}: trie replay");
                assert_eq!(
                    serial.into_rpc_json().expect("json"),
                    expected,
                    "{label}: serial"
                );
                assert_eq!(
                    to_json_bytes(
                        parallel
                            .into_execution_witness(chain_config)
                            .expect("embedded")
                    ),
                    expected,
                    "{label}: embedded tries"
                );
            }
            inputs.header.state_root = H256::repeat_byte(0x42);
            let result = collect_proof_witness_parts(
                &store,
                &reader,
                std::slice::from_ref(&inputs),
                PostState::Hash,
                &|| false,
            );
            assert!(
                matches!(
                    result,
                    Err(ChainError::InvalidBlock(
                        crate::error::InvalidBlockError::StateRootMismatch
                    ))
                ),
                "{case:?}: a header naming another state root fails the build"
            );
        }
    }

    /// Blocks of real transactions, imported with witnesses precomputed.
    #[cfg(feature = "rayon")]
    mod real_blocks {
        use super::*;
        use crate::payload::{BuildPayloadArgs, create_payload};
        use crate::vm::StoreVmDatabase;
        use crate::{Blockchain, BlockchainOptions, PrewarmedEntry};
        use ethrex_common::evm::calculate_create_address;
        use ethrex_common::types::{
            DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER, Fork, Transaction,
            TxKind, TxType, Withdrawal,
        };
        use ethrex_common::{H160, U256};
        use ethrex_rlp::encode::PayloadRLPEncode;
        use ethrex_storage::FlatStateCacheBudget;
        use ethrex_vm::backends::CachingDatabase;
        use std::path::Path;
        use std::time::Duration;

        /// Stores `CALLDATALOAD(32)` at slot `CALLDATALOAD(0)`.
        const WRITER: Address = H160([0xc0; 20]);
        /// With calldata, sets slot 0 to 1. Without, reads slot 1 when slot 0 is zero, else
        /// slot 2: a transaction run on the parent state takes the other branch than one run
        /// after the setter.
        const BRANCHER: Address = H160([0xc1; 20]);
        /// Calls `READER`.
        const CALLER: Address = H160([0xc2; 20]);
        /// Stores `SLOAD(3) + 1` at slot 4.
        const READER: Address = H160([0xc3; 20]);
        /// Stores the hash of block 1 at slot 0.
        const HASHER: Address = H160([0xc4; 20]);
        /// An account that does not exist before the first block pays it.
        const FRESH: Address = H160([0xf0; 20]);
        /// A withdrawal recipient that does not exist before.
        const FRESH_RECIPIENT: Address = H160([0xf1; 20]);
        /// Runs `WRITER_CODE` on the same storage as `SHARED_B`, so both have one storage trie.
        const SHARED_A: Address = H160([0xc5; 20]);
        /// Runs `WRITER_CODE` on the same storage as `SHARED_A`.
        const SHARED_B: Address = H160([0xc6; 20]);
        /// Runs `WRITER_CODE` on the two slots of [`split_slots`] whose hashed keys share their
        /// first nibble alone: its storage trie is an extension of that nibble, leading to the
        /// branch of the two slots, which the extension refers to by hash.
        const SPLIT: Address = H160([0xc7; 20]);
        /// Init code that destroys the contract it creates: `CALLER SELFDESTRUCT`. Deployed by
        /// `sender(3)`'s first transaction, at an address the parent state already funds, it
        /// removes that account from the state trie.
        #[cfg(feature = "ethrexdb")]
        const SELF_DESTRUCT_CODE: [u8; 2] = [0x33, 0xff];

        const WRITER_CODE: [u8; 8] = [0x60, 0x20, 0x35, 0x60, 0x00, 0x35, 0x55, 0x00];
        const BRANCHER_CODE: [u8; 28] = [
            0x36, 0x60, 0x15, 0x57, // CALLDATASIZE PUSH1 set JUMPI
            0x60, 0x00, 0x54, 0x60, 0x0f, 0x57, // PUSH1 0 SLOAD PUSH1 flag_set JUMPI
            0x60, 0x01, 0x54, 0x50, 0x00, // PUSH1 1 SLOAD POP STOP
            0x5b, 0x60, 0x02, 0x54, 0x50, 0x00, // flag_set: PUSH1 2 SLOAD POP STOP
            0x5b, 0x60, 0x01, 0x60, 0x00, 0x55, 0x00, // set: SSTORE(0, 1) STOP
        ];
        const READER_CODE: [u8; 10] = [0x60, 0x03, 0x54, 0x60, 0x01, 0x01, 0x60, 0x04, 0x55, 0x00];
        const HASHER_CODE: [u8; 7] = [0x60, 0x01, 0x40, 0x60, 0x00, 0x55, 0x00];
        /// Stores 42 at slot 0, then deploys `PUSH1 0 SLOAD POP STOP`.
        const DEPLOY_CODE: [u8; 22] = [
            0x60, 0x2a, 0x60, 0x00, 0x55, // SSTORE(0, 42)
            0x60, 0x05, 0x60, 0x11, 0x60, 0x00, 0x39, // CODECOPY(0, 17, 5)
            0x60, 0x05, 0x60, 0x00, 0xf3, // RETURN(0, 5)
            0x60, 0x00, 0x54, 0x50, 0x00,
        ];

        /// The slots `SPLIT` holds, `(first, second)`, and a slot whose hashed key starts with
        /// another nibble than theirs.
        fn split_slots() -> (u64, u64, u64) {
            let nibbles = |key: u64| {
                let hashed = hash_key(&H256::from_low_u64_be(key));
                (hashed[0] >> 4, hashed[0] & 0x0f)
            };
            let first = 1;
            let (shared, after) = nibbles(first);
            let second = (2u64..)
                .find(|key| nibbles(*key).0 == shared && nibbles(*key).1 != after)
                .expect("a slot sharing only the first nibble");
            let diverging = (2u64..)
                .find(|key| nibbles(*key).0 != shared)
                .expect("a slot under another first nibble");
            (first, second, diverging)
        }

        fn caller_code() -> Vec<u8> {
            let mut code = vec![
                0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x73,
            ];
            code.extend_from_slice(READER.as_bytes());
            code.extend_from_slice(&[0x5a, 0xf1, 0x50, 0x00]); // GAS CALL POP STOP
            code
        }

        fn key(index: u64) -> secp256k1::SecretKey {
            let mut bytes = [0u8; 32];
            bytes[24..].copy_from_slice(&(index + 1).to_be_bytes());
            secp256k1::SecretKey::from_slice(&bytes).expect("small scalars are valid keys")
        }

        fn sender(index: u64) -> Address {
            let public = key(index).public_key(secp256k1::SECP256K1);
            Address::from(keccak(&public.serialize_uncompressed()[1..]))
        }

        /// An EIP-1559 transaction from sender `from`, signed as wallets sign it.
        fn transaction(
            chain_id: u64,
            from: u64,
            nonce: u64,
            to: TxKind,
            value: u64,
            data: Vec<u8>,
        ) -> Transaction {
            tipped_transaction(chain_id, from, nonce, to, value, data, 0)
        }

        /// [`transaction`], paying `tip` per gas to the block's builder, which takes the
        /// highest tips first.
        fn tipped_transaction(
            chain_id: u64,
            from: u64,
            nonce: u64,
            to: TxKind,
            value: u64,
            data: Vec<u8>,
            tip: u64,
        ) -> Transaction {
            let mut tx = EIP1559Transaction {
                chain_id,
                nonce,
                max_priority_fee_per_gas: U256::from(tip),
                max_fee_per_gas: U256::from(100_000_000_000u64),
                gas_limit: 300_000,
                to,
                value: U256::from(value),
                data: Bytes::from(data),
                ..Default::default()
            };
            let mut payload = vec![TxType::EIP1559 as u8];
            payload.extend(tx.encode_payload_to_vec());
            let message = secp256k1::Message::from_digest(keccak(payload).0);
            let (recovery_id, signature) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&message, &key(from))
                .serialize_compact();
            tx.signature_r = U256::from_big_endian(&signature[..32]);
            tx.signature_s = U256::from_big_endian(&signature[32..]);
            tx.signature_y_parity = U256::from(i32::from(recovery_id));
            Transaction::EIP1559Transaction(tx)
        }

        fn write(slot: u64, value: u64) -> Vec<u8> {
            let mut data = H256::from_low_u64_be(slot).as_bytes().to_vec();
            data.extend_from_slice(H256::from_low_u64_be(value).as_bytes());
            data
        }

        fn contract(code: &[u8], storage: &[(u64, u64)]) -> GenesisAccount {
            GenesisAccount {
                code: Bytes::copy_from_slice(code),
                storage: storage
                    .iter()
                    .map(|(slot, value)| (U256::from(*slot), U256::from(*value)))
                    .collect(),
                balance: U256::zero(),
                nonce: 1,
            }
        }

        async fn genesis_store(path: &str, engine: EngineType) -> Store {
            let genesis_path = Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/genesis/execution-api.json"
            ));
            let mut genesis = Genesis::try_from(genesis_path).expect("genesis");
            genesis
                .alloc
                .insert(WRITER, contract(&WRITER_CODE, &[(1, 7), (2, 8), (3, 9)]));
            genesis
                .alloc
                .insert(BRANCHER, contract(&BRANCHER_CODE, &[(1, 0x11), (2, 0x22)]));
            genesis.alloc.insert(CALLER, contract(&caller_code(), &[]));
            genesis
                .alloc
                .insert(READER, contract(&READER_CODE, &[(3, 41)]));
            genesis.alloc.insert(HASHER, contract(&HASHER_CODE, &[]));
            for shared in [SHARED_A, SHARED_B] {
                genesis
                    .alloc
                    .insert(shared, contract(&WRITER_CODE, &[(1, 7), (2, 8)]));
            }
            let (first, second, _) = split_slots();
            genesis
                .alloc
                .insert(SPLIT, contract(&WRITER_CODE, &[(first, 1), (second, 2)]));
            genesis.alloc.insert(
                calculate_create_address(sender(3), 0),
                GenesisAccount {
                    code: Bytes::new(),
                    storage: Default::default(),
                    balance: U256::from(1_000),
                    nonce: 0,
                },
            );
            for index in 0..8 {
                genesis.alloc.insert(
                    sender(index),
                    GenesisAccount {
                        code: Bytes::new(),
                        storage: Default::default(),
                        balance: U256::from(10u64).pow(U256::from(21u64)),
                        nonce: 0,
                    },
                );
            }
            let mut store = Store::new(path, engine).expect("store");
            store.add_initial_state(genesis).await.expect("genesis");
            store
        }

        /// The witness the reference re-execution builds for `block`, as JSON.
        async fn reference_json(
            blockchain: &Blockchain,
            block: &Block,
        ) -> (Vec<u8>, ExecutionWitness) {
            let witness = blockchain
                .generate_witness_for_blocks(std::slice::from_ref(block))
                .await
                .expect("reference witness");
            (rpc_json(witness.clone()), witness)
        }

        /// Three blocks of transactions, each reading what the one before wrote: transfers
        /// to existing and new accounts, a deployment, slots written, rewritten and deleted, a
        /// call into another contract, `BLOCKHASH` beyond the parent, and withdrawals to an
        /// existing contract and a new account. A transaction branches on a slot the one
        /// before it set, so the warmer, running it on the parent state, reads a slot its
        /// execution does not; and the first block executes on a cache warmed beforehand with
        /// that slot, as the mempool prewarmer leaves one. Each block is imported with
        /// witnesses precomputed over the flat state cache, and the witness kept in memory,
        /// the one written to the database and the one built on demand are all the bytes of
        /// the reference re-execution's, which the guest validates.
        #[tokio::test(flavor = "multi_thread")]
        async fn precomputed_witnesses_of_real_blocks_match_the_reference() {
            let builder_store = genesis_store("", EngineType::InMemory).await;
            let store = genesis_store("", EngineType::InMemory).await;
            real_blocks_match_the_reference(builder_store, store).await;
        }

        /// The same blocks on EthrexDB, where each witness is built on tries backed by proofs
        /// of the parent's state while its block is imported, and on demand: the warmer, the
        /// warmed cache and the flat state cache hide none of the reads the witness is built
        /// from there either, and every witness is the bytes of the one the builder, which
        /// holds the same chain as trie nodes, replays.
        #[cfg(feature = "ethrexdb")]
        #[tokio::test(flavor = "multi_thread")]
        async fn precomputed_witnesses_of_real_blocks_match_the_reference_on_ethrexdb() {
            let dir = tempfile::tempdir().expect("tempdir");
            let builder_store = genesis_store("", EngineType::InMemory).await;
            let store = genesis_store(
                dir.path().to_str().expect("utf-8"),
                EngineType::EthrexDbHybrid,
            )
            .await;
            real_blocks_match_the_reference(builder_store, store).await;
        }

        async fn real_blocks_match_the_reference(builder_store: Store, store: Store) {
            let builder = Blockchain::default_with_store(builder_store.clone());
            let importer = Blockchain::new(
                store.clone(),
                BlockchainOptions {
                    precompute_witnesses: true,
                    ..Default::default()
                },
            )
            .with_flat_state_cache(FlatStateCacheBudget {
                slot_bytes: 1 << 20,
                account_bytes: 1 << 20,
            });
            importer.set_synced();
            let chain_id = store.get_chain_config().chain_id;
            let genesis = store
                .get_block_header(0)
                .expect("genesis read")
                .expect("genesis stored");
            assert!(
                importer
                    .flat_state_cache()
                    .init_tip_if_empty(genesis.hash(), Fork::Prague)
            );
            let deployed = calculate_create_address(sender(6), 0);
            let call = |to: Address| TxKind::Call(to);
            let blocks: [(Vec<Transaction>, Vec<Withdrawal>); 3] = [
                (
                    vec![
                        // Tipped, so the builder puts the setter before the branching one.
                        tipped_transaction(
                            chain_id,
                            0,
                            0,
                            call(BRANCHER),
                            0,
                            vec![1],
                            1_000_000_000,
                        ),
                        transaction(chain_id, 1, 0, call(BRANCHER), 0, vec![]),
                        transaction(chain_id, 2, 0, call(WRITER), 0, write(4, 5)),
                        transaction(chain_id, 3, 0, call(WRITER), 0, write(1, 70)),
                        transaction(chain_id, 4, 0, call(WRITER), 0, write(2, 0)),
                        transaction(chain_id, 5, 0, call(CALLER), 0, vec![]),
                        transaction(chain_id, 6, 0, TxKind::Create, 0, DEPLOY_CODE.to_vec()),
                        transaction(chain_id, 7, 0, call(FRESH), 1, vec![]),
                        transaction(chain_id, 7, 1, call(sender(0)), 2, vec![]),
                    ],
                    vec![
                        Withdrawal {
                            index: 0,
                            validator_index: 1,
                            address: WRITER,
                            amount: 3,
                        },
                        Withdrawal {
                            index: 1,
                            validator_index: 2,
                            address: FRESH_RECIPIENT,
                            amount: 4,
                        },
                    ],
                ),
                (
                    vec![
                        transaction(chain_id, 0, 1, call(deployed), 0, vec![]),
                        transaction(chain_id, 1, 1, call(WRITER), 0, write(4, 0)),
                        transaction(chain_id, 2, 1, call(BRANCHER), 0, vec![]),
                        transaction(chain_id, 3, 1, call(FRESH), 1, vec![]),
                        transaction(chain_id, 4, 1, call(CALLER), 0, vec![]),
                    ],
                    vec![Withdrawal {
                        index: 2,
                        validator_index: 1,
                        address: FRESH_RECIPIENT,
                        amount: 5,
                    }],
                ),
                (
                    vec![
                        transaction(chain_id, 0, 2, call(HASHER), 0, vec![]),
                        transaction(chain_id, 1, 2, call(WRITER), 0, write(9, 9)),
                    ],
                    vec![],
                ),
            ];

            // The setter and the branching transaction of the first block.
            let setter = blocks[0].0[0].hash(&NativeCrypto);
            let branching = blocks[0].0[1].hash(&NativeCrypto);
            let mut parent = genesis.clone();
            let mut imported = Vec::new();
            for (number, (transactions, withdrawals)) in (1u64..).zip(blocks) {
                let count = transactions.len();
                let args = BuildPayloadArgs {
                    parent: parent.hash(),
                    timestamp: parent.timestamp + 12,
                    fee_recipient: H160::zero(),
                    random: H256::zero(),
                    withdrawals: Some(withdrawals),
                    beacon_root: Some(H256::zero()),
                    slot_number: None,
                    version: 1,
                    elasticity_multiplier: ELASTICITY_MULTIPLIER,
                    gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
                };
                let template =
                    create_payload(&args, &builder_store, Bytes::new()).expect("template");
                let block = builder
                    .build_payload_with_transactions(template, transactions)
                    .expect("block builds")
                    .payload;
                assert_eq!(block.body.transactions.len(), count, "block {number}");
                if number == 1 {
                    let position = |hash: H256| {
                        block
                            .body
                            .transactions
                            .iter()
                            .position(|tx| tx.hash(&NativeCrypto) == hash)
                    };
                    assert!(
                        position(setter) < position(branching),
                        "the setter runs before the branching transaction"
                    );
                }
                builder.add_block(block.clone()).expect("builder imports");
                let hash = block.hash();

                if number == 1 {
                    // As the mempool prewarmer leaves it: a cache on the parent state that
                    // read what running the block's transactions there reads, the slot the
                    // branching transaction's execution skips included.
                    let view = Arc::new(
                        store
                            .extendable_state_view(parent.state_root)
                            .expect("parent state read")
                            .expect("parent state"),
                    );
                    let vm_db = StoreVmDatabase::from_state_view(
                        store.clone(),
                        parent.clone(),
                        Arc::clone(&view),
                    );
                    let inner: Arc<dyn ethrex_vm::backends::LevmDatabase> =
                        Arc::new(Box::new(vm_db) as ethrex_vm::DynVmDatabase);
                    let cache = Arc::new(CachingDatabase::new(inner, false));
                    for (address, slot) in [(BRANCHER, 0), (BRANCHER, 1), (WRITER, 1), (READER, 3)]
                    {
                        ethrex_vm::backends::LevmDatabase::get_storage_value(
                            cache.as_ref(),
                            address,
                            H256::from_low_u64_be(slot),
                        )
                        .expect("warm read");
                    }
                    *importer.prewarmed.0.lock().expect("prewarmed lock") = Some(PrewarmedEntry {
                        parent_hash: parent.hash(),
                        parent_state_root: parent.state_root,
                        fork: Fork::Prague,
                        deadline_unix: u64::MAX,
                        state_view: Some(view),
                        cache,
                        flat_view: None,
                        commit_generation: store.trie_commit_generation(),
                        prewarmed_txs: Arc::new(ethrex_vm::backends::levm::PrewarmedTxMap::new()),
                        prewarmed_trie_nodes: None,
                        consumed: crate::PrewarmConsumedGuard(Arc::new(
                            std::sync::atomic::AtomicBool::new(false),
                        )),
                    });
                    crate::PREWARM_STATE_VIEW_REUSE_HITS.with(|hits| hits.set(0));
                }

                importer
                    .add_block_pipeline(block.clone(), None)
                    .expect("import");
                store
                    .forkchoice_update(vec![], number, hash, None, None)
                    .await
                    .expect("forkchoice");
                if number == 1 {
                    assert!(
                        importer
                            .prewarmed
                            .0
                            .lock()
                            .expect("prewarmed lock")
                            .is_none(),
                        "the first block takes the warmed cache"
                    );
                    assert_eq!(
                        crate::PREWARM_STATE_VIEW_REUSE_HITS.with(|hits| hits.get()),
                        1,
                        "the first block executes on the warmed cache"
                    );
                }
                // The next block executes over the flat state cache, which holds this one's
                // state.
                importer.flat_state_cache().settle();
                assert_eq!(
                    importer.flat_state_cache().tip(),
                    Some(hash),
                    "block {number}"
                );
                assert!(importer.flat_state_cache().usage().1 > 0, "block {number}");

                let precomputed = match store.witness_cache().slot(hash) {
                    WitnessSlot::Ready(json) => json,
                    WitnessSlot::Pending(waiter) => {
                        waiter.wait().await.expect("built on the witness thread")
                    }
                    WitnessSlot::Build(_) => {
                        panic!("the import hands the witness to the witness thread")
                    }
                };
                let on_demand = importer
                    .build_block_witness_json(hash)
                    .expect("built on demand");
                let (reference, reference_witness) = reference_json(&importer, &block).await;
                assert_eq!(precomputed, reference, "block {number}: precomputed");
                assert_eq!(on_demand, reference, "block {number}: on demand");
                assert_eq!(
                    reference_json(&builder, &block).await.0,
                    reference,
                    "block {number}: the builder's trie replay"
                );
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    if let Some(json) = store
                        .read_persisted_witness_json(number, hash)
                        .expect("witness read")
                    {
                        assert_eq!(json, reference, "block {number}: persisted");
                        break;
                    }
                    assert!(Instant::now() < deadline, "block {number}: written");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                ethrex_guest_program::l1::validate_blocks_statelessly(
                    std::slice::from_ref(&block),
                    reference_witness,
                    Arc::new(NativeCrypto),
                )
                .expect("the witness validates the block");
                parent = block.header.clone();
                imported.push(block);
            }
            assert_batch_witness_validates(&importer, &builder, &imported).await;

            // The deployment, the calls and the `BLOCKHASH` read all ran.
            let state = |address: Address, slot: u64| {
                store
                    .get_storage_at(3, address, H256::from_low_u64_be(slot))
                    .expect("storage read")
                    .unwrap_or_default()
            };
            assert_eq!(state(deployed, 0), U256::from(42));
            assert_eq!(state(READER, 4), U256::from(42));
            assert_eq!(state(WRITER, 1), U256::from(70));
            assert_eq!(state(WRITER, 2), U256::zero());
            assert_eq!(state(WRITER, 4), U256::zero());
            assert_eq!(state(WRITER, 9), U256::from(9));
            assert_eq!(state(BRANCHER, 0), U256::one());
            let block_1 = store.get_block_header(1).expect("read").expect("stored");
            assert_eq!(H256(state(HASHER, 0).to_big_endian()), block_1.hash());
        }

        /// The witness of `blocks` taken together validates them, and is the bytes of the one
        /// `trie_replay`, which holds the same chain as trie nodes, builds.
        async fn assert_batch_witness_validates(
            blockchain: &Blockchain,
            trie_replay: &Blockchain,
            blocks: &[Block],
        ) {
            let witness = blockchain
                .generate_witness_for_blocks(blocks)
                .await
                .expect("batch witness");
            let trie_witness = trie_replay
                .generate_witness_for_blocks(blocks)
                .await
                .expect("batch witness of the trie replay");
            assert_eq!(
                rpc_json(witness.clone()),
                rpc_json(trie_witness),
                "batch: trie replay"
            );
            ethrex_guest_program::l1::validate_blocks_statelessly(
                blocks,
                witness,
                Arc::new(NativeCrypto),
            )
            .expect("the batch witness validates the blocks");
        }

        /// On EthrexDB, blocks that delete slots from a storage trie two accounts share, remove
        /// an account of the parent state by creating and destroying a contract at its address
        /// in one transaction, and carry no transactions at all: each block's witness kept in
        /// memory, built on demand and built by the reference re-execution are the bytes of
        /// the one the builder, which holds the same chain as trie nodes, replays, as is the
        /// witness of all of them together, and each validates its blocks.
        #[cfg(feature = "ethrexdb")]
        #[tokio::test(flavor = "multi_thread")]
        async fn deletions_and_empty_blocks_match_the_trie_replay_on_ethrexdb() {
            let dir = tempfile::tempdir().expect("tempdir");
            let builder_store = genesis_store("", EngineType::InMemory).await;
            let store = genesis_store(
                dir.path().to_str().expect("utf-8"),
                EngineType::EthrexDbHybrid,
            )
            .await;
            let builder = Blockchain::default_with_store(builder_store.clone());
            let importer = Blockchain::new(
                store.clone(),
                BlockchainOptions {
                    precompute_witnesses: true,
                    ..Default::default()
                },
            );
            importer.set_synced();
            let chain_id = store.get_chain_config().chain_id;
            let call = |to: Address| TxKind::Call(to);
            let destroyed = calculate_create_address(sender(3), 0);
            let blocks: [(Vec<Transaction>, Vec<Withdrawal>); 3] = [
                (
                    vec![
                        transaction(chain_id, 0, 0, call(SHARED_A), 0, write(2, 0)),
                        transaction(chain_id, 1, 0, call(SHARED_B), 0, write(1, 9)),
                        transaction(
                            chain_id,
                            3,
                            0,
                            TxKind::Create,
                            0,
                            SELF_DESTRUCT_CODE.to_vec(),
                        ),
                    ],
                    vec![],
                ),
                (vec![], vec![]),
                (
                    vec![transaction(chain_id, 0, 1, call(SHARED_B), 0, write(2, 0))],
                    vec![Withdrawal {
                        index: 0,
                        validator_index: 1,
                        address: SHARED_A,
                        amount: 3,
                    }],
                ),
            ];

            assert!(
                store
                    .get_account_info(0, destroyed)
                    .await
                    .expect("account read")
                    .is_some(),
                "the parent state holds the account the contract is created at"
            );
            let mut parent = store
                .get_block_header(0)
                .expect("genesis read")
                .expect("genesis stored");
            let mut imported = Vec::new();
            for (number, (transactions, withdrawals)) in (1u64..).zip(blocks) {
                let count = transactions.len();
                let args = BuildPayloadArgs {
                    parent: parent.hash(),
                    timestamp: parent.timestamp + 12,
                    fee_recipient: H160::zero(),
                    random: H256::zero(),
                    withdrawals: Some(withdrawals),
                    beacon_root: Some(H256::zero()),
                    slot_number: None,
                    version: 1,
                    elasticity_multiplier: ELASTICITY_MULTIPLIER,
                    gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
                };
                let template =
                    create_payload(&args, &builder_store, Bytes::new()).expect("template");
                let block = builder
                    .build_payload_with_transactions(template, transactions)
                    .expect("block builds")
                    .payload;
                assert_eq!(block.body.transactions.len(), count, "block {number}");
                builder.add_block(block.clone()).expect("builder imports");
                let hash = block.hash();
                importer
                    .add_block_pipeline(block.clone(), None)
                    .expect("import");
                store
                    .forkchoice_update(vec![], number, hash, None, None)
                    .await
                    .expect("forkchoice");

                let precomputed = match store.witness_cache().slot(hash) {
                    WitnessSlot::Ready(json) => json,
                    WitnessSlot::Pending(waiter) => {
                        waiter.wait().await.expect("built on the witness thread")
                    }
                    WitnessSlot::Build(_) => {
                        panic!("the import hands the witness to the witness thread")
                    }
                };
                let on_demand = importer
                    .build_block_witness_json(hash)
                    .expect("built on demand");
                let (reference, reference_witness) = reference_json(&importer, &block).await;
                let (trie_replay, _) = reference_json(&builder, &block).await;
                assert_eq!(reference, trie_replay, "block {number}: reference");
                assert_eq!(precomputed, trie_replay, "block {number}: precomputed");
                assert_eq!(on_demand, trie_replay, "block {number}: on demand");
                ethrex_guest_program::l1::validate_blocks_statelessly(
                    std::slice::from_ref(&block),
                    reference_witness,
                    Arc::new(NativeCrypto),
                )
                .expect("the witness validates the block");
                parent = block.header.clone();
                imported.push(block);
            }
            assert_batch_witness_validates(&importer, &builder, &imported).await;

            // The shared trie lost a slot in each account, and the destroyed contract took the
            // account at its address with it.
            let slot_at = |address: Address, slot: u64| {
                store
                    .get_storage_at(3, address, H256::from_low_u64_be(slot))
                    .expect("storage read")
                    .unwrap_or_default()
            };
            assert_eq!(slot_at(SHARED_A, 1), U256::from(7));
            assert_eq!(slot_at(SHARED_A, 2), U256::zero());
            assert_eq!(slot_at(SHARED_B, 1), U256::from(9));
            assert_eq!(slot_at(SHARED_B, 2), U256::zero());
            assert!(
                store
                    .get_account_info(3, destroyed)
                    .await
                    .expect("account read")
                    .is_none(),
                "the destroyed contract's account is removed"
            );
        }

        /// Builds a block of each list of transactions on the builder and imports it into
        /// `importer`, making it canonical there, oldest first.
        #[cfg(feature = "ethrexdb")]
        async fn build_and_import(
            builder: &Blockchain,
            importer: &Blockchain,
            blocks: Vec<Vec<Transaction>>,
        ) -> Vec<Block> {
            let store = &importer.storage;
            let mut parent = store
                .get_block_header(0)
                .expect("genesis read")
                .expect("genesis stored");
            let mut imported = Vec::new();
            for (number, transactions) in (1u64..).zip(blocks) {
                let count = transactions.len();
                let args = BuildPayloadArgs {
                    parent: parent.hash(),
                    timestamp: parent.timestamp + 12,
                    fee_recipient: H160::zero(),
                    random: H256::zero(),
                    withdrawals: Some(Vec::new()),
                    beacon_root: Some(H256::zero()),
                    slot_number: None,
                    version: 1,
                    elasticity_multiplier: ELASTICITY_MULTIPLIER,
                    gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
                };
                let template =
                    create_payload(&args, &builder.storage, Bytes::new()).expect("template");
                let block = builder
                    .build_payload_with_transactions(template, transactions)
                    .expect("block builds")
                    .payload;
                assert_eq!(block.body.transactions.len(), count, "block {number}");
                builder.add_block(block.clone()).expect("builder imports");
                importer
                    .add_block_pipeline(block.clone(), None)
                    .expect("import");
                store
                    .forkchoice_update(vec![], number, block.hash(), None, None)
                    .await
                    .expect("forkchoice");
                parent = block.header.clone();
                imported.push(block);
            }
            imported
        }

        /// A builder holding its chain as trie nodes, an importer on EthrexDB, and two blocks
        /// imported into both: the first writes a slot of `SPLIT` whose hashed key leaves the
        /// extension at the root of its storage trie, splitting it into a branch that keeps
        /// the extension's child by hash; the second clears that slot, collapsing the branch
        /// back onto that child, which the second block must read, and which no proof of a
        /// slot the blocks touch carries.
        #[cfg(feature = "ethrexdb")]
        async fn insert_then_clear_blocks(
            dir: &tempfile::TempDir,
        ) -> (Blockchain, Blockchain, Vec<Block>) {
            let builder =
                Blockchain::default_with_store(genesis_store("", EngineType::InMemory).await);
            let importer = Blockchain::default_with_store(
                genesis_store(
                    dir.path().to_str().expect("utf-8"),
                    EngineType::EthrexDbHybrid,
                )
                .await,
            );
            assert!(importer.storage.is_inline_merkle_v2());
            let genesis = builder
                .storage
                .get_block_header(0)
                .expect("genesis read")
                .expect("genesis stored");
            let root = builder
                .storage
                .storage_trie(genesis.hash(), SPLIT)
                .expect("storage trie read")
                .expect("storage trie")
                .root_node()
                .expect("root read")
                .expect("a root");
            assert!(
                matches!(
                    &*root,
                    Node::Extension(extension)
                        if extension.prefix.len() == 1
                            && matches!(extension.child, NodeRef::Hash(NodeHash::Hashed(_)))
                ),
                "the storage trie is an extension leading to a branch by hash: {root:?}"
            );
            let chain_id = importer.storage.get_chain_config().chain_id;
            let (_, _, diverging) = split_slots();
            let blocks = build_and_import(
                &builder,
                &importer,
                vec![
                    vec![transaction(
                        chain_id,
                        0,
                        0,
                        TxKind::Call(SPLIT),
                        0,
                        write(diverging, 1),
                    )],
                    vec![transaction(
                        chain_id,
                        0,
                        1,
                        TxKind::Call(SPLIT),
                        0,
                        write(diverging, 0),
                    )],
                ],
            )
            .await;
            (builder, importer, blocks)
        }

        /// On EthrexDB, the witness of a slot written by one block and cleared by the next,
        /// taken together, SHALL hold the child the clearing collapses the storage trie onto,
        /// read where the first block's write moved it, and be the bytes of the builder's trie
        /// replay; the guest SHALL run both blocks on it, and each block on its own witness.
        #[cfg(feature = "ethrexdb")]
        #[tokio::test(flavor = "multi_thread")]
        async fn a_range_that_inserts_then_clears_a_slot_validates_on_ethrexdb() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (builder, importer, blocks) = insert_then_clear_blocks(&dir).await;
            assert_batch_witness_validates(&importer, &builder, &blocks).await;
            for block in &blocks {
                let number = block.header.number;
                let (json, witness) = reference_json(&importer, block).await;
                assert_eq!(
                    json,
                    reference_json(&builder, block).await.0,
                    "block {number}"
                );
                ethrex_guest_program::l1::validate_blocks_statelessly(
                    std::slice::from_ref(block),
                    witness,
                    Arc::new(NativeCrypto),
                )
                .expect("the witness validates the block");
            }
            let slot_at = |number: u64, slot: u64| {
                importer
                    .storage
                    .get_storage_at(number, SPLIT, H256::from_low_u64_be(slot))
                    .expect("storage read")
                    .unwrap_or_default()
            };
            let (_, _, diverging) = split_slots();
            assert_eq!(slot_at(1, diverging), U256::one());
            assert_eq!(slot_at(2, diverging), U256::zero());
        }

        /// On EthrexDB, a witness built on demand SHALL read every node of the parent state
        /// through the reader pinned before the block ran, and check the state its updates lead
        /// to on the tries it replays them on: a checkpoint that takes the parent's state out
        /// of the database once the block has run neither fails the build nor changes the
        /// witness, which still validates the block.
        #[cfg(feature = "ethrexdb")]
        #[tokio::test(flavor = "multi_thread")]
        async fn a_witness_outlives_a_checkpoint_past_its_parent_on_ethrexdb() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (builder, importer, blocks) = insert_then_clear_blocks(&dir).await;
            let (parent, block) = (&blocks[0], &blocks[1]);
            let replay = importer
                .replay_blocks_for_proofs(std::slice::from_ref(block), None, &|| false)
                .expect("the block runs on its parent's state");
            importer
                .storage
                .checkpoint_inline_merkle_v2_through(block.hash())
                .expect("checkpoint");
            assert!(
                !importer
                    .storage
                    .has_block_state(&parent.header)
                    .expect("state read"),
                "the checkpoint took the parent's state out of the database"
            );
            let witness = importer
                .collect_replayed_proofs(&replay, &|| false)
                .expect("built through the pinned reader")
                .into_execution_witness(importer.storage.get_chain_config())
                .expect("embedded");
            drop(replay);
            assert_eq!(
                rpc_json(witness.clone()),
                reference_json(&builder, block).await.0
            );
            ethrex_guest_program::l1::validate_blocks_statelessly(
                std::slice::from_ref(block),
                witness,
                Arc::new(NativeCrypto),
            )
            .expect("the witness validates the block");
        }

        /// A witness build of a range SHALL ask whether to stop before each block runs, and on
        /// EthrexDB also before each batch of proofs, each step of each account's replay of its
        /// storage trie and each block's replay of the state trie; asked to stop at any of
        /// those, it
        /// SHALL fail without a witness and ask nothing more, on a store of trie nodes and on
        /// EthrexDB alike, but for the storage replays already running beside the one told to
        /// stop. Never asked to, it builds the witness `generate_witness_for_blocks` builds.
        #[cfg(feature = "ethrexdb")]
        #[tokio::test(flavor = "multi_thread")]
        async fn a_range_witness_build_stops_when_asked() {
            use std::sync::atomic::{AtomicUsize, Ordering};

            let dir = tempfile::tempdir().expect("tempdir");
            let (builder, importer, blocks) = insert_then_clear_blocks(&dir).await;
            for blockchain in [&builder, &importer] {
                let on_ethrexdb = blockchain.storage.is_inline_merkle_v2();
                let label = if on_ethrexdb {
                    "EthrexDB"
                } else {
                    "trie nodes"
                };
                let asked = AtomicUsize::new(0);
                let never = || {
                    asked.fetch_add(1, Ordering::Relaxed);
                    false
                };
                let built = blockchain
                    .generate_witness_for_blocks_until(&blocks, &never)
                    .await
                    .expect("never stopped");
                assert_eq!(
                    rpc_json(built),
                    rpc_json(
                        blockchain
                            .generate_witness_for_blocks(&blocks)
                            .await
                            .expect("witness")
                    ),
                    "{label}"
                );
                // The blocks touch fewer accounts and slots than one batch proves; each account
                // whose storage the blocks read or update replays it, asking before each step:
                // the slots a block read from it, and each of a block's updates of it.
                let (checks, storage_replays) = if on_ethrexdb {
                    let replay = blockchain
                        .replay_blocks_for_proofs(&blocks, None, &|| false)
                        .expect("replay");
                    let accounts = blockchain
                        .collect_replayed_proofs(&replay, &|| false)
                        .expect("witness parts")
                        .storage_accounts
                        .len();
                    assert!(accounts > 0, "the blocks update accounts");
                    let steps: usize = replay
                        .inputs
                        .iter()
                        .map(|inputs| {
                            inputs
                                .reads
                                .state
                                .values()
                                .filter(|slots| !slots.is_empty())
                                .count()
                                + inputs.account_updates.len()
                        })
                        .sum();
                    assert!(steps >= accounts, "each replayed account takes a step");
                    let first = blocks.len() + 1;
                    (2 * blocks.len() + 1 + steps, first..first + steps)
                } else {
                    (blocks.len(), 0..0)
                };
                assert_eq!(asked.load(Ordering::Relaxed), checks, "{label}");
                for stop_at in 0..checks {
                    let asked = AtomicUsize::new(0);
                    let stop = || asked.fetch_add(1, Ordering::Relaxed) >= stop_at;
                    match blockchain
                        .generate_witness_for_blocks_until(&blocks, &stop)
                        .await
                    {
                        Err(ChainError::WitnessGeneration(message)) => {
                            assert!(message.contains("stopped"), "{label}: {message}")
                        }
                        Err(other) => panic!("{label}: expected a stopped build, got {other}"),
                        Ok(_) => panic!("{label}: expected a stopped build, got a witness"),
                    }
                    let asked = asked.load(Ordering::Relaxed);
                    if storage_replays.contains(&stop_at) {
                        // The storage replays run side by side, each asking once per step.
                        assert!(
                            (stop_at + 1..=storage_replays.end).contains(&asked),
                            "{label}: only storage replays ask once the build stops at check \
                             {stop_at}, asked {asked}"
                        );
                    } else {
                        assert_eq!(
                            asked,
                            stop_at + 1,
                            "{label}: nothing is asked once the build stops at check {stop_at}"
                        );
                    }
                }
            }
        }
    }
}
