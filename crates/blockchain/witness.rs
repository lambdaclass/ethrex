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

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
#[cfg(feature = "rayon")]
use std::sync::LazyLock;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use bytes::Bytes;
use ethrex_common::constants::EMPTY_TRIE_HASH;
use ethrex_common::types::block_execution_witness::{
    ExecutionWitness, sort_witness_lists, write_witness_json,
};
use ethrex_common::types::{AccountState, AccountUpdate, Block, BlockHeader, ChainConfig};
use ethrex_common::{Address, H256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{Store, TrieReadContext, WitnessPublisher, hash_address, hash_key};
use ethrex_trie::{
    FxHashMap, InconsistentTreeError, Nibbles, Node, NodeHash, NodeRef, Trie, TrieError,
    TrieLogger, TrieWitness,
};
use ethrex_vm::backends::levm::db::WitnessReads;
#[cfg(feature = "rayon")]
use rayon::prelude::*;
use tracing::{info, warn};

use crate::error::ChainError;

/// What a block's witness is built from, besides the parent state it is replayed against.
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
    /// The state root the block's updates lead to.
    post_state_root: H256,
    /// Every trie node read, state and storage, each at least once, with the hash its trie
    /// logged it under.
    nodes: Vec<(NodeHash, Node)>,
    /// Accounts whose storage trie roots the witness carries, when the nodes reach them.
    storage_accounts: BTreeSet<Address>,
    codes: Vec<Vec<u8>>,
    block_headers_bytes: Vec<Vec<u8>>,
    first_block_number: u64,
}

/// The pool witnesses are built on, apart from the global one, which block execution relies
/// on: a third of the cores, between two and four threads. `None` when it cannot be built;
/// witnesses are then built one account after another.
#[cfg(feature = "rayon")]
fn witness_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: LazyLock<Option<rayon::ThreadPool>> = LazyLock::new(|| {
        let cores = std::thread::available_parallelism().map_or(4, |cores| cores.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads((cores / 3).clamp(2, 4))
            .thread_name(|index| format!("witness-{index}"))
            .build()
            .ok()
    });
    POOL.as_ref()
}

/// Replays `inputs` against the parent state `trie_ctx` pins and reads the bytecodes and
/// headers they name from `store`, on the witness pool when there is one.
pub(crate) fn collect_witness_parts(
    store: &Store,
    trie_ctx: &TrieReadContext,
    inputs: WitnessInputs,
) -> Result<WitnessParts, ChainError> {
    #[cfg(feature = "rayon")]
    if let Some(pool) = witness_pool() {
        return pool.install(|| collect(store, trie_ctx, inputs, true));
    }
    collect(store, trie_ctx, inputs, false)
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
    nodes: Option<Vec<(NodeHash, Node)>>,
    /// The account's storage root after each of its updates that writes slots, by the
    /// update's position in address order.
    roots: Vec<(usize, H256)>,
}

/// Replays the block against the parent state as `Store::apply_account_updates_from_trie_with_
/// witness_in_ctx` applies it, after reading everything execution read.
///
/// The storage tries of distinct accounts share nothing, so each account's is replayed on its
/// own, in parallel when `parallel` (which must only be set on the witness pool): the slots
/// execution read, then the account's updates in address order. The state trie then takes
/// every update in address order, each storage root as the account's replay left it. Every
/// trie thus sees the same operations, in the same order, as when the whole block is replayed
/// one account after another, and records the same nodes.
fn collect(
    store: &Store,
    trie_ctx: &TrieReadContext,
    inputs: WitnessInputs,
    parallel: bool,
) -> Result<WitnessParts, ChainError> {
    let WitnessInputs {
        header,
        withdrawal_addresses,
        account_updates,
        reads,
    } = inputs;

    let parent_state = trie_ctx
        .open_state_trie()
        .map_err(|_| ChainError::ParentStateNotFound)?;
    let initial_state_root = parent_state.hash_no_commit(&NativeCrypto);
    let (state_witness, mut state_trie) = TrieLogger::open_trie(parent_state);
    // Updated accounts execution never read are read here, beside the logged trie: the nodes
    // the witness needs for them are the ones their updates touch.
    let unlogged_state = trie_ctx
        .open_state_trie()
        .map_err(|_| ChainError::ParentStateNotFound)?;

    // Kept in case the block reads no node at all.
    let root_node = state_trie
        .root_node()
        .map_err(|_| ChainError::WitnessGeneration("Failed to get root state node".to_string()))?;

    // Withdrawals credit their recipients after the transactions.
    for address in &withdrawal_addresses {
        state_trie
            .get(&hash_address(address))
            .map_err(|_e| ChainError::Custom("Failed to access account from trie".to_string()))?;
    }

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

    let replayed = map_in_order(parallel, &work, |account| {
        replay_account_storage(trie_ctx, &state_trie, &unlogged_state, account)
    })?;

    // Every bytecode execution read, each once.
    let code_hashes = crate::unique_code_hashes(&reads.codes);
    let codes = map_in_order(parallel, &code_hashes, |code_hash| {
        store
            .get_account_code(*code_hash)
            .map_err(|_e| ChainError::WitnessGeneration("Failed to get account code".to_string()))?
            .map(|code| code.code().to_vec())
            .ok_or(ChainError::WitnessGeneration(
                "Failed to get account code".to_string(),
            ))
    })?;

    let mut storage_roots: Vec<Option<H256>> = vec![None; ordered.len()];
    let mut storage_accounts: BTreeSet<Address> =
        ordered.iter().map(|update| update.address).collect();
    let mut nodes = Vec::new();
    for account in replayed {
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

    // Apply the updates to the state trie, logging the nodes they touch.
    for (position, update) in ordered.iter().enumerate() {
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
        if !update.added_storage.is_empty() {
            account_state.storage_root = storage_roots.get(position).copied().flatten().ok_or(
                ChainError::WitnessGeneration(
                    "Missing the storage root of an updated account".to_string(),
                ),
            )?;
        }
        state_trie.insert(hashed_address, account_state.encode_to_vec())?;
    }
    let post_state_root = state_trie.hash_no_commit(&NativeCrypto);

    nodes.extend(std::mem::take(&mut *state_witness.lock().map_err(
        |_| ChainError::WitnessGeneration("Failed to lock state trie witness".to_string()),
    )?));
    if nodes.is_empty()
        && let Some(root) = root_node
    {
        nodes.push((root.compute_hash(&NativeCrypto), (*root).clone()));
    }

    let block_headers_bytes = collect_block_headers(store, &header, &reads.block_hashes)?;

    Ok(WitnessParts {
        initial_state_root,
        post_state_root,
        nodes,
        storage_accounts,
        codes,
        block_headers_bytes,
        first_block_number: header.number,
    })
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

/// Replays one account's storage trie: the account read from the parent state, the slots
/// execution read from it, then its updates in order, as the state trie would hand each
/// update the account's storage root.
fn replay_account_storage(
    trie_ctx: &TrieReadContext,
    state_trie: &Trie,
    unlogged_state: &Trie,
    work: &AccountWork,
) -> Result<AccountStorage, ChainError> {
    let hashed_address = hash_address(&work.address);
    // An account execution read is read through the logged trie, as the witness records
    // it; one it only updated is read beside it.
    let read_from = if work.read_slots.is_some() {
        state_trie
    } else {
        unlogged_state
    };
    let parent_account = read_from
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

    let mut storage: Option<(TrieWitness, Trie)> = None;
    if let (Some(slots), Some(account)) = (work.read_slots, &parent_account)
        && !slots.is_empty()
    {
        let trie = trie_ctx
            .open_storage_trie(account_hash, account.storage_root)
            .map_err(|_e| {
                ChainError::WitnessGeneration("Failed to open storage trie".to_string())
            })?;
        let (witness, trie) = TrieLogger::open_trie(trie);
        for slot in slots {
            trie.get(&hash_key(slot)).map_err(|_e| {
                ChainError::WitnessGeneration("Failed to access storage key".to_string())
            })?;
        }
        storage = Some((witness, trie));
    }

    // The storage root the state trie holds for the account as each update reaches it: the
    // parent's, then whatever the previous update left.
    let mut storage_root = parent_account.map_or(*EMPTY_TRIE_HASH, |account| account.storage_root);
    let mut roots = Vec::new();
    for (position, update) in &work.updates {
        if update.removed || update.removed_storage {
            // Writes after a wipe start from an empty trie; the nodes read before it stay
            // logged.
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
            storage = Some(TrieLogger::open_trie(trie));
        }
        let Some((_, trie)) = storage.as_mut() else {
            return Err(ChainError::WitnessGeneration(
                "Failed to open storage trie".to_string(),
            ));
        };
        for (key, value) in &update.added_storage {
            let hashed_key = hash_key(key);
            if value.is_zero() {
                trie.remove(&hashed_key)?;
            } else {
                trie.insert(hashed_key, value.encode_to_vec())?;
            }
        }
        let (root, _) = trie.collect_changes_since_last_hash(&NativeCrypto);
        storage_root = root;
        roots.push((*position, root));
    }

    let nodes = match storage {
        Some((witness, _trie)) => Some(
            std::mem::take(&mut *witness.lock().map_err(|_| {
                ChainError::WitnessGeneration("Failed to lock storage trie witness".to_string())
            })?)
            .into_iter()
            .collect(),
        ),
        None => None,
    };
    Ok(AccountStorage {
        address: work.address,
        nodes,
        roots,
    })
}

/// The headers from the oldest one `BLOCKHASH` reached, or the parent if none is older, up to
/// the parent of `header`, newest first.
fn collect_block_headers(
    store: &Store,
    header: &BlockHeader,
    blockhash_reads: &HashMap<u64, H256>,
) -> Result<Vec<Vec<u8>>, ChainError> {
    let first_needed_block_hash = blockhash_reads
        .keys()
        .min()
        .and_then(|number| {
            (*number < header.number.saturating_sub(1))
                .then(|| blockhash_reads.get(number))?
                .copied()
        })
        .unwrap_or(header.parent_hash);

    let mut block_headers_bytes = Vec::new();
    let mut current_header = header.clone();
    // Walked by hash, not by number, so a header off the canonical chain is followed too.
    while current_header.hash() != first_needed_block_hash {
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

impl WitnessParts {
    /// The state root the block's updates lead to.
    pub(crate) fn post_state_root(&self) -> H256 {
        self.post_state_root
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
            .map(|(hash, node)| (hash.finalize(&NativeCrypto), node))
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
            let NodeRef::Node(node, _) = Trie::get_embedded_root(&nodes, storage_root_hash)? else {
                return Err(ChainError::Custom(
                    "execution witness does not contain non-empty storage trie".to_string(),
                ));
            };
            storage_trie_roots.insert(H256::from_slice(&hashed_address), (*node).clone());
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
    ///
    /// That conversion embeds, from the logged nodes, the parent state trie and the storage
    /// trie of each account in `storage_accounts` the nodes reach (`Trie::get_embedded_root`),
    /// then encodes every embedded node (`Node::encode_subtrie`). This visits the same nodes
    /// where they are, encoding each as it goes, without building the embedded tries.
    pub(crate) fn into_rpc_json(self) -> Result<Vec<u8>, ChainError> {
        let nodes: FxHashMap<H256, &Node> = self
            .nodes
            .iter()
            .map(|(hash, node)| (hash.finalize(&NativeCrypto), node))
            .collect();
        let mut encoded = Vec::with_capacity(self.nodes.len());
        // An empty parent state embeds no trie, so it carries no nodes.
        if self.initial_state_root != *EMPTY_TRIE_HASH {
            let state_root = nodes
                .get(&self.initial_state_root)
                .copied()
                .ok_or_else(|| {
                    TrieError::InconsistentTree(Box::new(InconsistentTreeError::RootNotFound(
                        self.initial_state_root,
                    )))
                })?;
            encode_logged_subtrie(state_root, &nodes, &mut encoded)?;
            for address in &self.storage_accounts {
                let Some(encoded_account) =
                    get_logged_value(&nodes, state_root, &hash_address(address))?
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
                encode_logged_subtrie(storage_root_node, &nodes, &mut encoded)?;
            }
        }
        let mut codes = self.codes;
        let mut headers = self.block_headers_bytes;
        sort_witness_lists(&mut encoded, &mut codes, &mut headers);
        let keys: &[Vec<u8>] = &[];
        Ok(write_witness_json(&encoded, keys, &codes, &headers))
    }
}

/// Encodes `node`, after every node beneath it the logged `nodes` hold, as
/// `Node::encode_subtrie` encodes the subtrie `Trie::get_embedded_root` embeds from them: a
/// branch's child is embedded through a valid hash, an extension's through any hash, and a
/// child already embedded is kept as it is.
fn encode_logged_subtrie(
    node: &Node,
    nodes: &FxHashMap<H256, &Node>,
    encoded: &mut Vec<Vec<u8>>,
) -> Result<(), ChainError> {
    match node {
        Node::Branch(branch) => {
            for choice in &branch.choices {
                match choice {
                    NodeRef::Hash(hash) if hash.is_valid() => {
                        encode_logged_child(*hash, nodes, encoded)?
                    }
                    NodeRef::Hash(_) => {}
                    NodeRef::Node(child, _) => child.encode_subtrie(encoded)?,
                }
            }
        }
        Node::Extension(extension) => match &extension.child {
            NodeRef::Hash(hash) => encode_logged_child(*hash, nodes, encoded)?,
            NodeRef::Node(child, _) => child.encode_subtrie(encoded)?,
        },
        Node::Leaf(_) => {}
    }
    encoded.push(node.encode_to_vec());
    Ok(())
}

/// Encodes the subtrie of the logged node `hash` names, if the nodes hold it.
fn encode_logged_child(
    hash: NodeHash,
    nodes: &FxHashMap<H256, &Node>,
    encoded: &mut Vec<Vec<u8>>,
) -> Result<(), ChainError> {
    if let Some(child) = nodes.get(&hash.finalize(&NativeCrypto)) {
        encode_logged_subtrie(child, nodes, encoded)?;
    }
    Ok(())
}

/// The value at `key` in the trie the logged `nodes` embed from `root`, read as `Trie::get`
/// reads that embedded trie: an inline child is decoded in place, and a child referenced by a
/// hash the nodes do not hold is missing.
fn get_logged_value(
    nodes: &FxHashMap<H256, &Node>,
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

/// The child `child` refers to in the trie the logged `nodes` embed.
fn logged_child<'a>(
    nodes: &FxHashMap<H256, &'a Node>,
    child: &NodeRef,
) -> Result<Cow<'a, Node>, ChainError> {
    match child {
        NodeRef::Node(node, _) => Ok(Cow::Owned(Node::clone(node))),
        NodeRef::Hash(hash @ NodeHash::Inline(_)) => Ok(Cow::Owned(Node::decode(hash.as_ref())?)),
        NodeRef::Hash(hash) => {
            let hash = hash.finalize(&NativeCrypto);
            nodes
                .get(&hash)
                .map(|node| Cow::Borrowed(*node))
                .ok_or_else(|| {
                    ChainError::WitnessGeneration(format!(
                        "Execution witness misses trie node {hash:#x}"
                    ))
                })
        }
    }
}

/// A block whose witness the background thread builds.
pub(crate) struct WitnessJob {
    pub(crate) publisher: WitnessPublisher,
    pub(crate) block_number: u64,
    /// Pins the parent state until the nodes are read.
    pub(crate) trie_ctx: TrieReadContext,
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
    thread: Option<JoinHandle<()>>,
}

struct WorkerShared {
    queue: Mutex<WorkerQueue>,
    wake: Condvar,
}

#[derive(Default)]
struct WorkerQueue {
    jobs: VecDeque<WitnessJob>,
    closed: bool,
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
        let shared = Arc::new(WorkerShared {
            queue: Mutex::new(WorkerQueue::default()),
            wake: Condvar::new(),
        });
        let thread = std::thread::Builder::new()
            .name("witness-builder".to_string())
            .spawn({
                let shared = shared.clone();
                move || run_worker(&shared, &store)
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Queues `job`, dropping the oldest waiting jobs beyond [`WITNESS_QUEUE_DEPTH`]. A dropped
    /// job releases its parent state, and requests waiting for its witness build it themselves.
    pub(crate) fn submit(&self, job: WitnessJob) {
        let dropped: Vec<WitnessJob> = {
            let mut queue = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.jobs.push_back(job);
            let excess = queue.jobs.len().saturating_sub(WITNESS_QUEUE_DEPTH);
            queue.jobs.drain(..excess).collect()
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
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .jobs
            .len()
    }
}

impl Drop for WitnessWorker {
    fn drop(&mut self) {
        let dropped = {
            let mut queue = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.closed = true;
            std::mem::take(&mut queue.jobs)
        };
        self.shared.wake.notify_all();
        drop(dropped);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_worker(shared: &WorkerShared, store: &Store) {
    loop {
        let job = {
            let mut queue = shared
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if queue.closed {
                    return;
                }
                if let Some(job) = queue.jobs.pop_front() {
                    break job;
                }
                queue = shared
                    .wake
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let block_number = job.block_number;
        // A panicking build drops its job, waking its waiters, and the thread goes on.
        if std::panic::catch_unwind(AssertUnwindSafe(|| build_and_publish(store, job))).is_err() {
            warn!(block = block_number, "Execution witness build panicked");
        }
    }
}

fn build_and_publish(store: &Store, job: WitnessJob) {
    let WitnessJob {
        publisher,
        block_number,
        trie_ctx,
        inputs,
        queued_at,
    } = job;
    let block_hash = publisher.block_hash();
    let started = Instant::now();
    let parts = match collect_witness_parts(store, &trie_ctx, inputs) {
        Ok(parts) => parts,
        Err(error) => {
            warn!(block = block_number, %error, "Failed to build execution witness");
            return;
        }
    };
    // Every node is read: release the parent state before serializing and writing.
    drop(trie_ctx);
    let collected = Instant::now();
    let json = match parts.into_rpc_json() {
        Ok(json) => Bytes::from(json),
        Err(error) => {
            warn!(block = block_number, %error, "Failed to serialize execution witness");
            return;
        }
    };
    let serialized = Instant::now();
    publisher.publish(json.clone());
    let published = Instant::now();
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

    /// The parent state: contracts every way a block can replay storage, among enough plain
    /// accounts for the state trie to branch a few levels deep.
    async fn parent_state() -> (Store, BlockHeader) {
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
        ] {
            alloc.insert(address(n), account(n, slots));
        }
        for n in 100..400 {
            alloc.insert(address(n), account(n, 0));
        }
        let genesis = Genesis {
            alloc,
            ..Default::default()
        };
        let parent = genesis.get_block().header;
        let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store
            .add_initial_state(genesis)
            .await
            .expect("initialize genesis");
        (store, parent)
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
    }

    fn inputs(header: &BlockHeader, case: Case) -> WitnessInputs {
        let mut reads = WitnessReads::default();
        let mut updates = Vec::new();
        let mut withdrawal_addresses = Vec::new();
        if !matches!(case, Case::Empty) {
            // An existing account and one that does not exist.
            withdrawal_addresses = vec![address(3), address(12)];
        }
        if matches!(case, Case::Block | Case::RepeatedUpdates) {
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
            collect_block_headers(store, &header, &reads.block_hashes).expect("headers");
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

    #[tokio::test]
    async fn parallel_replay_and_direct_json_match_the_serial_replay_and_its_conversion() {
        let (store, parent) = parent_state().await;
        let header = child_of(&parent);
        let trie_ctx = store
            .open_trie_read_context(parent.state_root)
            .expect("parent state");
        for case in [
            Case::Empty,
            Case::Withdrawals,
            Case::Block,
            Case::RepeatedUpdates,
        ] {
            let serial = serial_parts(&store, &trie_ctx, inputs(&header, case));
            let expected_json = rpc_json(embedded_witness(serial.clone()));
            let parallel = collect_witness_parts(&store, &trie_ctx, inputs(&header, case))
                .expect("parallel replay");
            let one_by_one =
                collect(&store, &trie_ctx, inputs(&header, case), false).expect("serial replay");
            for parts in [parallel, one_by_one] {
                assert_eq!(
                    parts.initial_state_root, serial.initial_state_root,
                    "{case:?}"
                );
                assert_eq!(parts.post_state_root, serial.post_state_root, "{case:?}");
                assert_eq!(parts.storage_accounts, serial.storage_accounts, "{case:?}");
                assert_eq!(parts.codes, serial.codes, "{case:?}");
                assert_eq!(
                    parts.block_headers_bytes, serial.block_headers_bytes,
                    "{case:?}"
                );
                assert_eq!(
                    sorted_encodings(parts.nodes.iter().map(|(_, node)| node)),
                    sorted_encodings(serial.nodes.iter()),
                    "{case:?}: the same nodes are recorded"
                );
                for (hash, node) in &parts.nodes {
                    assert_eq!(*hash, node.compute_hash(&NativeCrypto), "{case:?}");
                }
                assert_eq!(
                    parts.clone().into_rpc_json().expect("direct json"),
                    expected_json,
                    "{case:?}: the direct JSON is the converted witness's, byte for byte"
                );
                assert_eq!(
                    rpc_json(
                        parts
                            .into_execution_witness(ChainConfig::default())
                            .expect("embedded witness")
                    ),
                    expected_json,
                    "{case:?}"
                );
            }
        }
    }

    /// The witness the replay records lets a guest apply the block's updates.
    #[tokio::test]
    async fn the_parallel_replays_witness_lets_a_guest_apply_the_updates() {
        let (store, parent) = parent_state().await;
        let header = child_of(&parent);
        let trie_ctx = store
            .open_trie_read_context(parent.state_root)
            .expect("parent state");
        let parts = collect_witness_parts(&store, &trie_ctx, inputs(&header, Case::Block))
            .expect("parallel replay");
        let post_state_root = parts.post_state_root();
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
            .apply_account_updates(&inputs(&header, Case::Block).account_updates, &NativeCrypto)
            .expect("the witness holds every node the updates need");
        assert_eq!(
            guest.state_trie_root(&NativeCrypto).expect("guest root"),
            post_state_root
        );
    }

    impl WitnessWorker {
        /// A worker whose thread never runs, so the jobs it takes stay queued.
        fn without_thread() -> Self {
            Self {
                shared: Arc::new(WorkerShared {
                    queue: Mutex::new(WorkerQueue::default()),
                    wake: Condvar::new(),
                }),
                thread: None,
            }
        }
    }

    #[tokio::test]
    async fn a_full_queue_drops_its_oldest_jobs_and_wakes_their_waiters_with_nothing() {
        let (store, parent) = parent_state().await;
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
                trie_ctx: store
                    .open_trie_read_context(parent.state_root)
                    .expect("parent state"),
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
}
