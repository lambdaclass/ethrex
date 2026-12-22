//! Execution witnesses on EthrexDB, which keeps no trie nodes to replay a block against.
//!
//! The parent state of the first block is proved, in parallel through one
//! [`InlineMerkleV2ProofReader`], for every account the blocks read or changed and for the slots
//! they read or wrote in each. The proofs are only where nodes are read from. The witness holds
//! the nodes that replaying the blocks reads, block after block, on tries of the parent state
//! backed by those proofs, as a store holding trie nodes replays them: the reads execution
//! logged, then the updates in address order. A node the proofs lack, such as the child a
//! deletion collapses a branch into, or a child an earlier block's insertion moved off every
//! proved path, is proved when the replay reaches it.
//!
//! The proofs of different accounts repeat the nodes near the root, so their bytes are
//! interned before anything is decoded: each distinct node is decoded and hashed once, however
//! many proofs carry it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ethrex_common::constants::EMPTY_TRIE_HASH;
use ethrex_common::types::{AccountState, AccountUpdate};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::api::{InlineMerkleV2Proof, InlineMerkleV2ProofReader};
use ethrex_storage::{Store, hash_address, hash_key};
use ethrex_trie::{Nibbles, Node, NodeHash, NodeRef, Trie, TrieDB, TrieError};
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    BuildStats, PostState, RecordedNode, ShouldStop, WitnessInputs, WitnessParts,
    collect_block_headers, elapsed_ms, join, map_in_order, on_witness_pool, stopped,
};
use crate::error::ChainError;

/// A reader of the parent state, shared by the tries replayed on it.
pub(crate) type ProofReader = Arc<dyn InlineMerkleV2ProofReader>;

/// How long each phase of a witness build from proofs took, and how much it proved and read,
/// for the log.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ProofStats {
    /// Proving the accounts and their slots, in parallel.
    pub(crate) prove_ms: f64,
    /// Decoding and hashing the distinct nodes the proofs hold, in parallel.
    pub(crate) decode_ms: f64,
    /// Replaying the blocks on the proved tries.
    pub(crate) replay_ms: f64,
    /// Reading the bytecodes, beside the proofs.
    pub(crate) codes_ms: f64,
    /// Reading the headers, beside the proofs.
    pub(crate) headers_ms: f64,
    /// Accounts proved.
    pub(crate) accounts: usize,
    /// Slots proved, each once per account.
    pub(crate) slots: usize,
    /// Nodes the proofs hold, repeats included.
    pub(crate) proof_nodes: usize,
    /// Distinct nodes the proofs hold.
    pub(crate) nodes: usize,
    /// Nodes the proofs lacked, proved when the replay reached them.
    pub(crate) fetched: usize,
    /// Nodes the replay read, which the witness holds.
    pub(crate) read: usize,
}

impl std::fmt::Display for ProofStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "prove_ms={:.1} decode_ms={:.1} replay_ms={:.1} codes_ms={:.1} headers_ms={:.1} \
             accounts={} slots={} proof_nodes={} nodes={} fetched={} read={}",
            self.prove_ms,
            self.decode_ms,
            self.replay_ms,
            self.codes_ms,
            self.headers_ms,
            self.accounts,
            self.slots,
            self.proof_nodes,
            self.nodes,
            self.fetched,
            self.read
        )
    }
}

/// Proves, against the state `reader` pins (the parent state of the first block of `inputs`),
/// what the blocks of `inputs` read and changed, replays them on it, and reads the bytecodes
/// and headers they name from `store`, on the witness pool when there is one. With
/// [`PostState::Hash`], the state each block's updates lead to is hashed on the replayed tries
/// and checked against the block's header: a mismatch fails the build. `should_stop` is asked
/// before each batch of proofs, each step of each account's replay of its storage trie (the
/// slots a block read from it, or one of a block's updates of it), every [`REPLAY_SLOTS`]
/// slots within a step, and before each block's replay of the state trie; once it holds, the
/// build stops.
pub(crate) fn collect_proof_witness_parts(
    store: &Store,
    reader: &ProofReader,
    inputs: &[WitnessInputs],
    post_state: PostState,
    should_stop: ShouldStop<'_>,
) -> Result<WitnessParts, ChainError> {
    on_witness_pool(|parallel| collect(store, reader, inputs, parallel, post_state, should_stop))
}

/// What blocks read and changed, as their witness proves it.
#[derive(Default)]
struct Accesses {
    /// Every account read, changed or paid a withdrawal, with the slots read or written, in
    /// that order and possibly repeated.
    touched: BTreeMap<Address, Vec<H256>>,
    /// Block hashes read, by block number.
    block_hashes: HashMap<u64, H256>,
    /// Bytecode hashes read, each once, in the order first read.
    code_hashes: Vec<H256>,
}

impl Accesses {
    fn new(inputs: &[WitnessInputs]) -> Self {
        let mut accesses = Self::default();
        let mut seen_codes = HashSet::new();
        for inputs in inputs {
            for (address, slots) in &inputs.reads.state {
                accesses
                    .touched
                    .entry(*address)
                    .or_default()
                    .extend(slots.iter().copied());
            }
            for address in &inputs.withdrawal_addresses {
                accesses.touched.entry(*address).or_default();
            }
            for update in &inputs.account_updates {
                accesses
                    .touched
                    .entry(update.address)
                    .or_default()
                    .extend(update.added_storage.keys().copied());
            }
            accesses.block_hashes.extend(&inputs.reads.block_hashes);
            for code_hash in &inputs.reads.codes {
                if seen_codes.insert(*code_hash) {
                    accesses.code_hashes.push(*code_hash);
                }
            }
        }
        accesses
    }
}

pub(super) fn collect(
    store: &Store,
    reader: &ProofReader,
    inputs: &[WitnessInputs],
    parallel: bool,
    post_state: PostState,
    should_stop: ShouldStop<'_>,
) -> Result<WitnessParts, ChainError> {
    let (Some(first), Some(last)) = (inputs.first(), inputs.last()) else {
        return Err(ChainError::WitnessGeneration(
            "Empty block batch".to_string(),
        ));
    };
    let accesses = Accesses::new(inputs);
    let initial_state_root = reader.state_root();
    let mut stats = ProofStats::default();
    let (replayed, read) = join(
        parallel,
        || -> Result<_, ChainError> {
            let proved = prove(reader, &accesses, parallel, should_stop, &mut stats)?;
            replay(
                reader,
                proved,
                inputs,
                parallel,
                post_state,
                should_stop,
                &mut stats,
            )
        },
        || -> Result<_, ChainError> {
            let codes_started = Instant::now();
            let codes = map_in_order(parallel, &accesses.code_hashes, |code_hash| {
                let code = store
                    .get_account_code(*code_hash)
                    .map_err(|_| {
                        ChainError::WitnessGeneration("Failed to get account code".to_string())
                    })?
                    .ok_or_else(|| {
                        ChainError::WitnessGeneration("Failed to get account code".to_string())
                    })?;
                Ok(code.code().to_vec())
            })?;
            let codes_ms = elapsed_ms(codes_started);
            let headers_started = Instant::now();
            let headers =
                collect_block_headers(store, &first.header, &last.header, &accesses.block_hashes)?;
            Ok((codes, codes_ms, headers, elapsed_ms(headers_started)))
        },
    );
    let Replayed {
        nodes,
        storage_accounts,
        post_state_root,
    } = replayed?;
    let (codes, codes_ms, block_headers_bytes, headers_ms) = read?;
    stats.codes_ms = codes_ms;
    stats.headers_ms = headers_ms;
    Ok(WitnessParts {
        initial_state_root,
        post_state_root,
        nodes,
        storage_accounts,
        codes,
        block_headers_bytes,
        first_block_number: first.header.number,
        stats: BuildStats::Proofs(stats),
    })
}

/// A touched account, with its hashed address and the hashed keys of the slots it touched,
/// each once.
struct TouchedAccount {
    address: Address,
    hashed_address: H256,
    hashed_slots: Vec<H256>,
}

impl TouchedAccount {
    fn new(address: Address, raw_slots: &[H256]) -> Self {
        let mut seen = HashSet::with_capacity(raw_slots.len());
        let hashed_slots = raw_slots
            .iter()
            .map(|slot| H256::from_slice(&hash_key(slot)))
            .filter(|hashed| seen.insert(*hashed))
            .collect();
        Self {
            address,
            hashed_address: H256::from_slice(&hash_address(&address)),
            hashed_slots,
        }
    }

    /// The parts the account is proved in: one without slots when it touched none, and
    /// otherwise one per [`PROVE_SLOTS`] of its slots.
    fn proof_parts(&self) -> impl Iterator<Item = AccountProofPart<'_>> {
        let no_slots = self.hashed_slots.is_empty().then_some(&[][..]);
        no_slots
            .into_iter()
            .chain(self.hashed_slots.chunks(PROVE_SLOTS))
            .map(|hashed_slots| AccountProofPart {
                address: self.address,
                hashed_address: self.hashed_address,
                hashed_slots,
            })
    }
}

/// One proof [`prove`] asks the reader for: an account, and at most [`PROVE_SLOTS`] of the
/// slots it touched.
struct AccountProofPart<'a> {
    address: Address,
    hashed_address: H256,
    hashed_slots: &'a [H256],
}

/// How many of `parts`, from the first, one batch proves: at most [`PROVE_CHUNK`], each of
/// another account, but always the first. The parts of one account follow each other, so an
/// account proved in several parts takes a batch for each.
fn batch_length(parts: &[AccountProofPart<'_>]) -> usize {
    let mut previous = None;
    let mut length = 0;
    for part in parts.iter().take(PROVE_CHUNK) {
        if previous == Some(part.address) {
            break;
        }
        previous = Some(part.address);
        length += 1;
    }
    length
}

/// The parent state as the proofs of the accounts and slots the blocks touched carry it.
struct Proved {
    nodes: ProvedNodes,
    /// The storage root the parent state holds for each touched account, the empty trie's for
    /// one it does not hold.
    storage_roots: FxHashMap<Address, H256>,
}

/// Proofs run at once, each of another account. Their raw proofs are interned, and dropped,
/// before the next ones run: a block touching many accounts never holds the raw proofs of all
/// of them, whose nodes near the root repeat in every one.
const PROVE_CHUNK: usize = 64;

/// Most slots one proof takes. An account that touched more is proved in parts of at most this
/// many, each in a batch of its own, so a batch holds the raw proofs of at most
/// [`PROVE_CHUNK`] times this many slots however many one account touched, and a build asked
/// to stop stops between those parts.
const PROVE_SLOTS: usize = 256;

/// Proves every touched account and its slots, in batches of at most [`PROVE_CHUNK`] proofs
/// of at most [`PROVE_SLOTS`] slots each, and decodes the distinct nodes the proofs carry.
fn prove(
    reader: &ProofReader,
    accesses: &Accesses,
    parallel: bool,
    should_stop: ShouldStop<'_>,
    stats: &mut ProofStats,
) -> Result<Proved, ChainError> {
    let prove_started = Instant::now();
    let work: Vec<(&Address, &Vec<H256>)> = accesses.touched.iter().collect();
    stats.accounts = work.len();
    let accounts = map_in_order(parallel, &work, |(address, raw_slots)| {
        Ok(TouchedAccount::new(**address, raw_slots))
    })?;
    let parts: Vec<AccountProofPart<'_>> = accounts
        .iter()
        .flat_map(TouchedAccount::proof_parts)
        .collect();
    let mut nodes = ProofNodes::default();
    let mut storage_roots = FxHashMap::default();
    let mut rest = parts.as_slice();
    while !rest.is_empty() {
        if should_stop() {
            return Err(stopped());
        }
        let (batch, after) = rest.split_at(batch_length(rest));
        rest = after;
        let proofs = map_in_order(parallel, batch, |part| {
            let proof = reader.prove_hashed(part.hashed_address, part.hashed_slots)?;
            Ok((part.address, proof))
        })?;
        for (address, proof) in proofs {
            storage_roots.insert(
                address,
                proof
                    .account
                    .as_ref()
                    .map_or(*EMPTY_TRIE_HASH, |account| account.storage_root),
            );
            nodes.intern_proof(proof, stats);
        }
    }
    stats.prove_ms = elapsed_ms(prove_started);

    let decode_started = Instant::now();
    stats.proof_nodes = nodes.taken;
    let nodes = nodes.decode(parallel)?;
    stats.nodes = nodes.by_hash.len();
    stats.decode_ms = elapsed_ms(decode_started);
    Ok(Proved {
        nodes,
        storage_roots,
    })
}

/// Proof nodes interned by their bytes, before they are decoded.
#[derive(Default)]
struct ProofNodes {
    distinct: FxHashSet<Vec<u8>>,
    /// Nodes taken in, repeats included.
    taken: usize,
}

impl ProofNodes {
    fn intern(&mut self, bytes: Vec<u8>) {
        self.taken += 1;
        self.distinct.insert(bytes);
    }

    /// Takes in every node of `proof`, dropping its raw bytes as it goes.
    fn intern_proof(&mut self, proof: InlineMerkleV2Proof, stats: &mut ProofStats) {
        stats.slots += proof.storage_proofs.len();
        for node in proof.account_proof {
            self.intern(node);
        }
        for (_, _, slot_proof) in proof.storage_proofs {
            for node in slot_proof {
                self.intern(node);
            }
        }
    }

    /// Decodes and hashes every distinct node, in parallel on the current pool when
    /// `parallel`.
    fn decode(self, parallel: bool) -> Result<ProvedNodes, ChainError> {
        let encodings: Vec<Vec<u8>> = self.distinct.into_iter().collect();
        let decoded = map_in_order(parallel, &encodings, |encoded| {
            Ok((keccak(encoded), decode_node(encoded)?))
        })?;
        let by_hash = encodings
            .into_iter()
            .zip(decoded)
            .map(|(encoded, (hash, node))| (hash, ProvedNode { node, encoded }))
            .collect();
        Ok(ProvedNodes { by_hash })
    }
}

/// A node of the parent state: the bytes a proof carried it as, and the node they decode to.
struct ProvedNode {
    node: Node,
    encoded: Vec<u8>,
}

/// The distinct nodes the proofs carried, by hash.
struct ProvedNodes {
    by_hash: FxHashMap<H256, ProvedNode>,
}

fn decode_node(bytes: &[u8]) -> Result<Node, ChainError> {
    Node::decode(bytes).map_err(|e| {
        ChainError::WitnessGeneration(format!("Failed to decode EthrexDB v6 MPT proof node: {e}"))
    })
}

/// The trie of the parent state a [`ProvedTrieDb`] reads.
#[derive(Clone, Copy)]
enum TrieOwner {
    State,
    /// The storage trie of the account with this hashed address.
    Storage(H256),
}

/// What replaying one trie read of the parent state, shared with whoever replays it.
#[derive(Default)]
struct TrieReads {
    /// The hash of every node of the parent state the replay has reached the parent of, by
    /// the node's path: the root's, then each hashed child of every node read.
    hashes: FxHashMap<Vec<u8>, H256>,
    /// The nodes read.
    read: FxHashSet<H256>,
    /// The nodes read that the proofs lacked.
    fetched: FxHashMap<H256, ProvedNode>,
}

type SharedReads = Arc<Mutex<TrieReads>>;

/// A trie of the parent state, read from the nodes the proofs carried, and through the reader
/// for a node they lack, recording every node read.
///
/// A trie reads its nodes by path, the nibbles from the root to the node. A node of the parent
/// state that a replay has not changed stays at the path it has there: an insertion or a
/// deletion rebuilds the nodes on its own path, and moves no child it leaves unread. So a
/// node's path names it by the hash its parent in the parent state refers to it by, which is
/// recorded when that parent is read.
struct ProvedTrieDb {
    nodes: Arc<ProvedNodes>,
    reader: ProofReader,
    owner: TrieOwner,
    reads: SharedReads,
}

impl ProvedTrieDb {
    /// The trie of the parent state rooted at `root`, and what reading it reads.
    fn open(
        nodes: &Arc<ProvedNodes>,
        reader: &ProofReader,
        owner: TrieOwner,
        root: H256,
    ) -> (SharedReads, Trie) {
        let mut reads = TrieReads::default();
        if root != *EMPTY_TRIE_HASH {
            reads.hashes.insert(Vec::new(), root);
        }
        let reads = Arc::new(Mutex::new(reads));
        let db = Self {
            nodes: Arc::clone(nodes),
            reader: Arc::clone(reader),
            owner,
            reads: Arc::clone(&reads),
        };
        (reads, Trie::open(Box::new(db), root))
    }

    /// Reads the node at `path`, which must be `expected` when given, recording it, and hands
    /// it to `take`.
    fn read<T>(
        &self,
        path: &[u8],
        expected: Option<H256>,
        take: impl FnOnce(&ProvedNode) -> T,
    ) -> Result<T, TrieError> {
        let mut reads = self.reads.lock().map_err(|_| TrieError::LockError)?;
        let hash = *reads.hashes.get(path).ok_or_else(|| {
            TrieError::Verify(format!(
                "Replay reached no node of the parent state at path {path:?}"
            ))
        })?;
        if let Some(expected) = expected
            && expected != hash
        {
            return Err(TrieError::Verify(format!(
                "Node {expected:#x} at path {path:?} is {hash:#x} in the parent state"
            )));
        }
        let reads = &mut *reads;
        let proved: &ProvedNode = match self.nodes.by_hash.get(&hash) {
            Some(proved) => proved,
            None => match reads.fetched.entry(hash) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(self.fetch(path, hash)?)
                }
            },
        };
        index_children(&mut reads.hashes, path, &proved.node);
        let taken = take(proved);
        reads.read.insert(hash);
        Ok(taken)
    }

    /// The node `hash` at `path`, proved through the reader: the proof of the key whose
    /// nibbles are `path` and then zeros goes through it. Only that node is kept.
    fn fetch(&self, path: &[u8], hash: H256) -> Result<ProvedNode, TrieError> {
        let probe = probe_key(path);
        let proof = match self.owner {
            TrieOwner::State => self
                .reader
                .prove_hashed(probe, &[])
                .map(|proof| proof.account_proof),
            TrieOwner::Storage(account) => {
                self.reader.prove_hashed(account, &[probe]).map(|proof| {
                    proof
                        .storage_proofs
                        .into_iter()
                        .next()
                        .map(|(_, _, slot_proof)| slot_proof)
                        .unwrap_or_default()
                })
            }
        }
        .map_err(|error| {
            TrieError::Verify(format!(
                "Failed to prove node {hash:#x} of the parent state: {error}"
            ))
        })?;
        let encoded = proof
            .into_iter()
            .find(|encoded| keccak(encoded) == hash)
            .ok_or_else(|| {
                TrieError::Verify(format!(
                    "The parent state's proof along path {path:?} lacks node {hash:#x}"
                ))
            })?;
        let node = Node::decode(&encoded).map_err(TrieError::RLPDecode)?;
        Ok(ProvedNode { node, encoded })
    }
}

impl TrieDB for ProvedTrieDb {
    fn get(&self, key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
        self.read(key.as_ref(), None, |proved| Some(proved.encoded.clone()))
    }

    fn get_decoded(&self, key: &[u8]) -> Result<Option<Node>, TrieError> {
        self.read(key, None, |proved| Some(proved.node.clone()))
    }

    fn get_decoded_expected(
        &self,
        key: &[u8],
        expected_hash: H256,
    ) -> Result<Option<Node>, TrieError> {
        self.read(key, Some(expected_hash), |proved| Some(proved.node.clone()))
    }

    fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
        Err(TrieError::Verify(
            "A replay of the parent state writes no node".to_string(),
        ))
    }
}

/// Records, under its path, the hash of each child of `node` at `path` its parent refers to by
/// hash. A child embedded in its parent is decoded in place, never read by path.
fn index_children(hashes: &mut FxHashMap<Vec<u8>, H256>, path: &[u8], node: &Node) {
    let child_path = |nibbles: &[u8]| -> Vec<u8> {
        let mut child = Vec::with_capacity(path.len() + nibbles.len());
        child.extend_from_slice(path);
        child.extend_from_slice(nibbles);
        child
    };
    match node {
        Node::Branch(branch) => {
            for (nibble, child) in (0u8..).zip(branch.choices.iter()) {
                if let NodeRef::Hash(NodeHash::Hashed(hash)) = child {
                    hashes.insert(child_path(&[nibble]), *hash);
                }
            }
        }
        Node::Extension(extension) => {
            if let NodeRef::Hash(NodeHash::Hashed(hash)) = &extension.child {
                hashes.insert(child_path(extension.prefix.as_ref()), *hash);
            }
        }
        Node::Leaf(_) => {}
    }
}

/// The key whose nibbles are `path`, then zeros.
fn probe_key(path: &[u8]) -> H256 {
    let mut out = [0u8; 32];
    for (index, nibble) in path.iter().copied().take(64).enumerate() {
        if index % 2 == 0 {
            out[index / 2] |= (nibble & 0x0f) << 4;
        } else {
            out[index / 2] |= nibble & 0x0f;
        }
    }
    H256::from(out)
}

/// One step of an account's storage replay.
enum StorageStep<'a> {
    /// The slots a block read.
    Read(&'a [H256]),
    /// One of a block's updates of the account, at `position` among the block's updates in
    /// address order.
    Update {
        block: usize,
        position: usize,
        update: &'a AccountUpdate,
    },
}

/// An account whose storage trie the blocks read or write.
struct StorageWork<'a> {
    address: Address,
    hashed_address: H256,
    /// The storage root the parent state holds for the account.
    parent_root: H256,
    /// Block after block, the slots the block read, then its updates of the account.
    steps: Vec<StorageStep<'a>>,
}

/// What replaying one account's storage trie left.
struct StorageReplay {
    /// What reading the parent state's storage trie read, when the replay opened it.
    reads: Option<SharedReads>,
    /// The storage root after each update that writes slots, by block and position, when the
    /// replay hashes them.
    roots: Vec<((usize, usize), H256)>,
}

/// The nodes the blocks' replay read, and what the witness needs besides.
struct Replayed {
    nodes: Vec<RecordedNode>,
    storage_accounts: BTreeSet<Address>,
    post_state_root: Option<H256>,
}

/// Each block's updates in address order, as both the replay of a store holding trie nodes
/// and the guest apply them: the nodes a removal reads depend on what was inserted before it.
fn ordered_updates(inputs: &WitnessInputs) -> Vec<&AccountUpdate> {
    let mut ordered: Vec<&AccountUpdate> = inputs.account_updates.iter().collect();
    ordered.sort_by_key(|update| update.address);
    ordered
}

/// Replays the blocks of `inputs`, in order, on tries of the parent state backed by the
/// proofs, recording every node of the parent state they read.
///
/// Within a block, as `Store::apply_account_updates_from_trie_with_witness_in_ctx` replays it:
/// the state trie reads the withdrawal recipients and every account execution read, each
/// account's storage trie reads the slots execution read from it, then the updates apply in
/// address order. Each next block takes the tries as the previous one left them. The storage
/// tries of distinct accounts share nothing, so each one's replay of every block runs on its
/// own, beside the state trie's when the storage roots need no hashing.
fn replay(
    reader: &ProofReader,
    proved: Proved,
    inputs: &[WitnessInputs],
    parallel: bool,
    post_state: PostState,
    should_stop: ShouldStop<'_>,
    stats: &mut ProofStats,
) -> Result<Replayed, ChainError> {
    let replay_started = Instant::now();
    let Proved {
        nodes,
        storage_roots,
    } = proved;
    let nodes = Arc::new(nodes);
    let ordered: Vec<Vec<&AccountUpdate>> = inputs.iter().map(ordered_updates).collect();

    let mut work: BTreeMap<Address, StorageWork> = BTreeMap::new();
    for (block, (inputs, ordered)) in inputs.iter().zip(&ordered).enumerate() {
        let reads = inputs
            .reads
            .state
            .iter()
            .filter(|(_, slots)| !slots.is_empty())
            .map(|(address, slots)| (*address, StorageStep::Read(slots)));
        let updates = ordered.iter().enumerate().map(|(position, update)| {
            (
                update.address,
                StorageStep::Update {
                    block,
                    position,
                    update,
                },
            )
        });
        // A block's reads come before its updates.
        for (address, step) in reads.collect::<Vec<_>>().into_iter().chain(updates) {
            let account = match work.entry(address) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    let parent_root = *storage_roots.get(&address).ok_or_else(|| {
                        ChainError::WitnessGeneration(format!(
                            "Account {address:#x} was never proved"
                        ))
                    })?;
                    entry.insert(StorageWork {
                        address,
                        hashed_address: H256::from_slice(&hash_address(&address)),
                        parent_root,
                        steps: Vec::new(),
                    })
                }
            };
            account.steps.push(step);
        }
    }
    let work: Vec<StorageWork> = work.into_values().collect();
    let storage_accounts: BTreeSet<Address> = work.iter().map(|work| work.address).collect();

    let storage_replays = || {
        map_in_order(parallel, &work, |work| {
            replay_storage(&nodes, reader, work, post_state, should_stop)
        })
    };
    let state_replay = |storage_roots: &FxHashMap<(usize, usize), H256>| {
        replay_state(
            &nodes,
            reader,
            inputs,
            &ordered,
            storage_roots,
            post_state,
            should_stop,
        )
    };
    let (storages, (state_reads, post_state_root)) = match post_state {
        // The state trie writes the storage roots the storage replays hash.
        PostState::Hash => {
            let storages = storage_replays()?;
            let roots = storages
                .iter()
                .flat_map(|storage| storage.roots.iter().copied())
                .collect();
            let state = state_replay(&roots)?;
            (storages, state)
        }
        PostState::Skip => {
            let roots = FxHashMap::default();
            let (state, storages) = join(parallel, || state_replay(&roots), storage_replays);
            (storages?, state?)
        }
    };

    // Every trie is dropped: the reads are the replay's alone, and so are the nodes.
    let mut read: FxHashSet<H256> = FxHashSet::default();
    let mut fetched: FxHashMap<H256, ProvedNode> = FxHashMap::default();
    for reads in std::iter::once(state_reads).chain(storages.into_iter().filter_map(|s| s.reads)) {
        let mut reads = reads.lock().map_err(|_| {
            ChainError::WitnessGeneration("Failed to lock the reads of a trie".to_string())
        })?;
        read.extend(reads.read.drain());
        fetched.extend(reads.fetched.drain());
    }
    let mut proved = Arc::into_inner(nodes)
        .ok_or_else(|| {
            ChainError::WitnessGeneration("A replayed trie outlived the replay".to_string())
        })?
        .by_hash;
    stats.fetched = fetched.len();
    stats.read = read.len();
    let nodes = read
        .into_iter()
        .map(|hash| {
            let ProvedNode { node, encoded } = proved
                .remove(&hash)
                .or_else(|| fetched.remove(&hash))
                .ok_or_else(|| {
                    ChainError::WitnessGeneration(format!(
                        "Node {hash:#x} was read but never proved"
                    ))
                })?;
            Ok(RecordedNode::with_hash(hash, node, encoded))
        })
        .collect::<Result<Vec<_>, ChainError>>()?;
    stats.replay_ms = elapsed_ms(replay_started);
    Ok(Replayed {
        nodes,
        storage_accounts,
        post_state_root,
    })
}

/// Replays one account's storage trie through every block: the slots each block read, then
/// its updates of the account, as the state trie would hand each update the account's storage
/// root. `should_stop` is asked before each step and every [`REPLAY_SLOTS`] slots within one,
/// which may read nodes through the reader: with the state hashed, as a range's build hashes
/// it, every storage replay runs before the state trie's, so a stopped build replays no more.
fn replay_storage(
    nodes: &Arc<ProvedNodes>,
    reader: &ProofReader,
    work: &StorageWork,
    post_state: PostState,
    should_stop: ShouldStop<'_>,
) -> Result<StorageReplay, ChainError> {
    let mut reads: Option<SharedReads> = None;
    // The account's storage trie as the blocks so far left it, once a step reached it.
    let mut trie: Option<Trie> = None;
    let mut roots = Vec::new();
    for step in &work.steps {
        if should_stop() {
            return Err(stopped());
        }
        match step {
            StorageStep::Read(slots) => {
                let trie = open_storage(&mut trie, &mut reads, nodes, reader, work);
                replay_slots(*slots, should_stop, |slot| {
                    trie.get(&hash_key(slot))?;
                    Ok(())
                })?;
            }
            StorageStep::Update {
                block,
                position,
                update,
            } => {
                if update.removed || update.removed_storage {
                    // Writes after a wipe start from an empty trie; the nodes read before it
                    // stay recorded.
                    trie = Some(Trie::new_temp());
                    if update.removed {
                        continue;
                    }
                }
                if update.added_storage.is_empty() {
                    continue;
                }
                let trie = open_storage(&mut trie, &mut reads, nodes, reader, work);
                replay_slots(
                    update.added_storage_by_slot(),
                    should_stop,
                    |(key, value)| {
                        let hashed_key = hash_key(key);
                        if value.is_zero() {
                            trie.remove(&hashed_key)?;
                        } else {
                            trie.insert(hashed_key, value.encode_to_vec())?;
                        }
                        Ok(())
                    },
                )?;
                if post_state == PostState::Hash {
                    roots.push(((*block, *position), trie.hash_no_commit(&NativeCrypto)));
                }
            }
        }
    }
    drop(trie);
    Ok(StorageReplay { reads, roots })
}

/// Most slots one step of a storage replay reads or writes between asking whether to stop.
const REPLAY_SLOTS: usize = 256;

/// Runs `replay` on each of the `slots` of one step, asking `should_stop` between every
/// [`REPLAY_SLOTS`] of them: one account may touch thousands of slots in one step, each a walk
/// of its trie. The caller asks before the first.
fn replay_slots<S>(
    slots: impl IntoIterator<Item = S>,
    should_stop: ShouldStop<'_>,
    mut replay: impl FnMut(S) -> Result<(), ChainError>,
) -> Result<(), ChainError> {
    for (index, slot) in slots.into_iter().enumerate() {
        if index > 0 && index.is_multiple_of(REPLAY_SLOTS) && should_stop() {
            return Err(stopped());
        }
        replay(slot)?;
    }
    Ok(())
}

/// `trie`, or, before any step reached it, the account's storage trie in the parent state,
/// whose reads `reads` then takes.
fn open_storage<'t>(
    trie: &'t mut Option<Trie>,
    reads: &mut Option<SharedReads>,
    nodes: &Arc<ProvedNodes>,
    reader: &ProofReader,
    work: &StorageWork,
) -> &'t mut Trie {
    trie.get_or_insert_with(|| {
        if work.parent_root == *EMPTY_TRIE_HASH {
            return Trie::new_temp();
        }
        let (parent_reads, trie) = ProvedTrieDb::open(
            nodes,
            reader,
            TrieOwner::Storage(work.hashed_address),
            work.parent_root,
        );
        *reads = Some(parent_reads);
        trie
    })
}

/// Replays the state trie through every block: the accounts each block read, then its updates
/// in address order, each storage root as the account's replay left it. With
/// [`PostState::Hash`], each block's state root is checked against its header.
fn replay_state(
    nodes: &Arc<ProvedNodes>,
    reader: &ProofReader,
    inputs: &[WitnessInputs],
    ordered: &[Vec<&AccountUpdate>],
    storage_roots: &FxHashMap<(usize, usize), H256>,
    post_state: PostState,
    should_stop: ShouldStop<'_>,
) -> Result<(SharedReads, Option<H256>), ChainError> {
    let (reads, mut state_trie) =
        ProvedTrieDb::open(nodes, reader, TrieOwner::State, reader.state_root());
    // The root is read even by a block that reads nothing else.
    state_trie.root_node()?;
    let mut post_state_root = None;
    for (block, (inputs, ordered)) in inputs.iter().zip(ordered).enumerate() {
        if should_stop() {
            return Err(stopped());
        }
        // Withdrawals credit their recipients after the transactions; neither read changes
        // the trie.
        for address in inputs
            .withdrawal_addresses
            .iter()
            .chain(inputs.reads.state.keys())
        {
            state_trie.get(&hash_address(address))?;
        }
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
            if !update.added_storage.is_empty() && post_state == PostState::Hash {
                account_state.storage_root =
                    *storage_roots.get(&(block, position)).ok_or_else(|| {
                        ChainError::WitnessGeneration(
                            "Missing the storage root of an updated account".to_string(),
                        )
                    })?;
            }
            state_trie.insert(hashed_address, account_state.encode_to_vec())?;
        }
        if post_state == PostState::Hash {
            let root = state_trie.hash_no_commit(&NativeCrypto);
            crate::validate_state_root(&inputs.header, root)?;
            post_state_root = Some(root);
        }
    }
    drop(state_trie);
    Ok((reads, post_state_root))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use ethrex_common::U256;
    use ethrex_common::types::{BlockHeader, Genesis};
    use ethrex_storage::EngineType;
    use ethrex_storage::error::StoreError;
    use ethrex_vm::backends::levm::db::WitnessReads;

    use super::*;

    /// A reader of the empty state that records how many slots each proof asks for, and
    /// raises `stop` once it has given one proof when `stop_after_first` is set.
    #[derive(Default)]
    struct CountingReader {
        slots_asked: Mutex<Vec<usize>>,
        stop_after_first: bool,
        stop: AtomicBool,
    }

    impl InlineMerkleV2ProofReader for CountingReader {
        fn state_root(&self) -> H256 {
            *EMPTY_TRIE_HASH
        }

        fn prove_hashed(
            &self,
            _account_hash: H256,
            slot_hashes: &[H256],
        ) -> Result<InlineMerkleV2Proof, StoreError> {
            self.slots_asked
                .lock()
                .map_err(|_| StoreError::LockError)?
                .push(slot_hashes.len());
            if self.stop_after_first {
                self.stop.store(true, Ordering::SeqCst);
            }
            Ok(InlineMerkleV2Proof {
                account: None,
                account_proof: Vec::new(),
                storage_proofs: slot_hashes
                    .iter()
                    .map(|slot| (*slot, U256::zero(), Vec::new()))
                    .collect(),
            })
        }
    }

    /// The slots one account touched SHALL be proved in parts of at most [`PROVE_SLOTS`],
    /// each a batch of its own, and a build asked to stop once the first part is proved SHALL
    /// fail as stopped without asking the reader for any other. Accounts touching fewer slots
    /// each SHALL share a batch, however many slots they touch together.
    #[tokio::test]
    async fn an_account_touching_many_slots_is_proved_in_parts_and_stops_between_them() {
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(Genesis::default()).await.unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let header = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            state_root: *EMPTY_TRIE_HASH,
            ..Default::default()
        };
        let slots =
            |count: usize| -> Vec<H256> { (0..count as u64).map(H256::from_low_u64_be).collect() };
        let inputs_reading = |accounts: &[(u64, usize)]| {
            let mut reads = WitnessReads::default();
            for &(address, count) in accounts {
                reads
                    .state
                    .insert(Address::from_low_u64_be(address), slots(count));
            }
            [WitnessInputs {
                header: header.clone(),
                withdrawal_addresses: Vec::new(),
                account_updates: Vec::new(),
                reads,
            }]
        };
        let inputs = inputs_reading(&[(0xaa, 2 * PROVE_SLOTS + 1)]);

        let reader = Arc::new(CountingReader::default());
        let shared: ProofReader = reader.clone();
        let parts = collect(&store, &shared, &inputs, false, PostState::Hash, &|| false)
            .expect("a build never asked to stop");
        assert_eq!(parts.post_state_root(), Some(*EMPTY_TRIE_HASH));
        assert_eq!(
            *reader.slots_asked.lock().unwrap(),
            vec![PROVE_SLOTS, PROVE_SLOTS, 1]
        );

        let reader = Arc::new(CountingReader {
            stop_after_first: true,
            ..Default::default()
        });
        let shared: ProofReader = reader.clone();
        let stop = || reader.stop.load(Ordering::SeqCst);
        let result = collect(&store, &shared, &inputs, false, PostState::Hash, &stop);
        assert!(
            matches!(&result, Err(ChainError::WitnessGeneration(message)) if message.contains("stopped")),
            "the build stops"
        );
        assert_eq!(
            *reader.slots_asked.lock().unwrap(),
            vec![PROVE_SLOTS],
            "no part is proved once the build stops"
        );

        // Two accounts of almost a part each are proved in one batch, before the stop.
        let inputs = inputs_reading(&[(0xaa, PROVE_SLOTS - 1), (0xbb, PROVE_SLOTS - 1)]);
        let reader = Arc::new(CountingReader {
            stop_after_first: true,
            ..Default::default()
        });
        let shared: ProofReader = reader.clone();
        let stop = || reader.stop.load(Ordering::SeqCst);
        let result = collect(&store, &shared, &inputs, false, PostState::Hash, &stop);
        assert!(
            matches!(&result, Err(ChainError::WitnessGeneration(message)) if message.contains("stopped")),
            "the build stops"
        );
        assert_eq!(
            *reader.slots_asked.lock().unwrap(),
            vec![PROVE_SLOTS - 1, PROVE_SLOTS - 1],
            "the accounts share a batch"
        );
    }

    /// A reader of one account's storage trie that counts the proofs it gives, one per node
    /// replaying the trie reads when nothing was proved before.
    struct StorageReader {
        trie: Mutex<Trie>,
        proofs: AtomicUsize,
    }

    impl InlineMerkleV2ProofReader for StorageReader {
        fn state_root(&self) -> H256 {
            *EMPTY_TRIE_HASH
        }

        fn prove_hashed(
            &self,
            _account_hash: H256,
            slot_hashes: &[H256],
        ) -> Result<InlineMerkleV2Proof, StoreError> {
            self.proofs.fetch_add(1, Ordering::SeqCst);
            let trie = self.trie.lock().map_err(|_| StoreError::LockError)?;
            let storage_proofs = slot_hashes
                .iter()
                .map(|slot| Ok((*slot, U256::zero(), trie.get_proof(slot.as_bytes())?)))
                .collect::<Result<_, StoreError>>()?;
            Ok(InlineMerkleV2Proof {
                account: None,
                account_proof: Vec::new(),
                storage_proofs,
            })
        }
    }

    /// A build asked to stop while one step of an account's storage replay reads or writes many
    /// slots SHALL fail as stopped within [`REPLAY_SLOTS`] slots of that step, having read no
    /// more of the trie than replaying those slots alone reads.
    #[test]
    fn a_storage_replay_stops_within_a_step_of_many_slots() {
        let slots: Vec<H256> = (0..4 * REPLAY_SLOTS as u64)
            .map(H256::from_low_u64_be)
            .collect();
        let mut trie = Trie::new_temp();
        for slot in &slots {
            trie.insert(hash_key(slot), U256::one().encode_to_vec())
                .unwrap();
        }
        let parent_root = trie.hash_no_commit(&NativeCrypto);
        let reader = Arc::new(StorageReader {
            trie: Mutex::new(trie),
            proofs: AtomicUsize::new(0),
        });
        let shared: ProofReader = reader.clone();
        let update_of = |slots: &[H256]| AccountUpdate {
            added_storage: slots.iter().map(|slot| (*slot, U256::from(2))).collect(),
            ..Default::default()
        };
        // Replays one step, asked to stop once the trie is first read when `stopping`, and
        // gives whether it stopped and how many nodes it read.
        let replay = |step: StorageStep<'_>, stopping: bool| {
            let nodes = Arc::new(ProvedNodes {
                by_hash: FxHashMap::default(),
            });
            let work = StorageWork {
                address: Address::zero(),
                hashed_address: H256::zero(),
                parent_root,
                steps: vec![step],
            };
            reader.proofs.store(0, Ordering::SeqCst);
            let should_stop = || stopping && reader.proofs.load(Ordering::SeqCst) > 0;
            let result = replay_storage(&nodes, &shared, &work, PostState::Skip, &should_stop);
            let stopped = match result {
                Ok(_) => false,
                Err(ChainError::WitnessGeneration(message)) if message.contains("stopped") => true,
                Err(other) => panic!("expected a stopped replay, got {other}"),
            };
            (stopped, reader.proofs.load(Ordering::SeqCst))
        };

        let first = &slots[..REPLAY_SLOTS];
        let (stopped, first_reads) = replay(StorageStep::Read(first), false);
        assert!(!stopped);
        let (stopped, all_reads) = replay(StorageStep::Read(&slots), false);
        assert!(!stopped);
        assert!(first_reads < all_reads, "{first_reads} < {all_reads}");
        assert_eq!(
            replay(StorageStep::Read(&slots), true),
            (true, first_reads),
            "reading stops after {REPLAY_SLOTS} slots"
        );

        let write = |update, stopping| {
            let step = StorageStep::Update {
                block: 0,
                position: 0,
                update,
            };
            replay(step, stopping)
        };
        let (first, all) = (update_of(first), update_of(&slots));
        let (stopped, first_reads) = write(&first, false);
        assert!(!stopped);
        let (stopped, all_reads) = write(&all, false);
        assert!(!stopped);
        assert!(first_reads < all_reads, "{first_reads} < {all_reads}");
        assert_eq!(
            write(&all, true),
            (true, first_reads),
            "writing stops after {REPLAY_SLOTS} slots"
        );
    }
}
