use std::{
    cmp::Reverse,
    collections::{BTreeMap, VecDeque, hash_map::Entry},
    sync::RwLock,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

use rustc_hash::FxHashMap;

use crate::error::MempoolError;
use ethrex_common::{
    Address, H160, H256, U256,
    seeded_hash::{SeededHashMap, SeededHashSet},
    types::{
        BYTES_PER_CELL, Blob, BlobTuple, BlobsBundle, BlockHeader, CELLS_PER_EXT_BLOB, ChainConfig,
        Commitment, FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER, FRAME_TX_MAX_PENDING_PER_SIGNER,
        Fork, MempoolTransaction, P2PTransaction, Proof, Transaction, TxType,
        kzg_commitment_to_versioned_hash,
    },
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::error::StoreError;
pub use ethrex_vm::PayerKind;
use ethrex_vm::{intrinsic_gas_dimensions, intrinsic_gas_floor};
use tracing::{debug, info, warn};

// ────────────────────────────────────────────────────────────────────
// EIP-8070 / PeerDAS sampling constants
// ────────────────────────────────────────────────────────────────────

/// Probability (in percent) that a node acts as a *provider* for a given
/// blob transaction hash in the current epoch.
pub const PROVIDER_PROBABILITY_PCT: u64 = 15;

/// Number of extra columns a *sampler* fetches beyond its custody columns.
pub const C_EXTRA: u32 = 1;

/// Minimum number of distinct peers that must have announced a blob tx
/// (via NewPooledTransactionHashes72) before the sampler starts requesting
/// cells from them.
pub const MIN_PROVIDERS_BEFORE_SAMPLING: usize = 2;

// ────────────────────────────────────────────────────────────────────
// TxCells — per-tx cell storage
// ────────────────────────────────────────────────────────────────────

/// Stored cells for a single blob transaction.
///
/// `mask`: bitmask of column indices for which we have received and verified
/// cells (bit i = column i is available).
/// `cells`: one slot per blob in the tx; each slot is a `Vec` indexed by
/// popcount-position within `mask` (i.e. position 0 = lowest set bit).
/// An inner element of `None` means the cell is expected but not yet
/// verified.
#[derive(Debug, Clone, Default)]
pub struct TxCells {
    /// Number of blobs in the tx (from the sidecar commitment count).
    pub blob_count: usize,
    /// Cell bytes keyed by `blob_idx * CELLS_PER_EXT_BLOB + column`.
    /// Proofs are not stored here; they live in the sidecar `BlobsBundle`
    /// (`blobs_bundle_pool`) and are used to verify cells at ingest time.
    pub cells: FxHashMap<usize, Box<[u8; BYTES_PER_CELL]>>,
}

impl TxCells {
    /// Bitmask of columns held for EVERY blob of the tx (a column is "available"
    /// only when its cell is present for all blobs).
    pub fn mask(&self) -> u128 {
        if self.blob_count == 0 {
            return 0;
        }
        let mut mask = 0u128;
        for col in 0..CELLS_PER_EXT_BLOB {
            if (0..self.blob_count)
                .all(|b| self.cells.contains_key(&(b * CELLS_PER_EXT_BLOB + col)))
            {
                mask |= 1u128 << col;
            }
        }
        mask
    }
}

/// Maximum number of alternate announcers tracked per hash. Bounds the memory
/// used by the alternates map and prevents pathological peers from filling it.
///
/// TODO(#6849): expose this through `BlockchainOptions` / CLI like the
/// other mempool ceilings (`max_mempool_size`, RBF price-bumps). 8 is
/// conservative; high-fan-in benchmarks and Hive adversarial-mempool scenarios
/// might want to raise it. FIFO eviction keeps the cap safe regardless.
pub const MAX_ALTERNATES_PER_HASH: usize = 8;

/// Maximum number of announced transaction hashes the mempool tracks for one
/// peer at a time: hashes reserved to be requested from it, hashes it is a
/// fallback announcer for, and blob transactions it claimed to fully hold.
/// Keyed by node id, so every session from the same peer shares it. Hashes
/// announced past it are dropped, as go-ethereum's tx fetcher does with
/// `maxTxAnnounces` (also 4096, the devp2p soft limit of one announcement).
pub const MAX_ANNOUNCED_HASHES_PER_PEER: usize = 4096;

/// How long the transactions of a new head block are remembered as included. A peer that
/// announced one of them before the block may no longer hold it when we ask, which devp2p
/// allows, so this lets the requester tell that apart from a peer withholding what it
/// announced. It covers a request's 30-second timeout and one retry on another announcer.
pub const RECENTLY_INCLUDED_TTL: Duration = Duration::from_secs(60);

/// Maximum number of blob (EIP-4844) transactions retained in the mempool,
/// independent of `max_mempool_size`. Blob txs live in a dedicated sub-pool so a
/// flood of regular transactions cannot evict them, and the sub-pool itself is
/// evicted by value/nonce (see `remove_worst_blob_transaction`), never FIFO, so
/// the node keeps the (scarce, high-value, includable) blob txs it needs to build
/// full blocks.
///
/// Sized to comfortably hold several blocks' worth of includable blobs (Amsterdam
/// allows up to 21 blobs/block) while bounding worst-case memory: blobs are held
/// in RAM, so the bound is this count times the per-tx limit (`MAX_BLOB_TX_SIZE`,
/// ~1 MiB) ⇒ ~0.5 GiB worst case.
///
/// TODO(#6849): expose through CLI and prefer a byte-based cap (like geth's
/// blobpool `datacap`) so memory is bounded regardless of blobs-per-tx.
pub const MAX_BLOB_MEMPOOL_SIZE: usize = 512;

/// Transactions [`Mempool::subscribe_new_transactions`] buffers for a subscriber
/// that has not read them yet, the same as geth's `txChanSize`. A subscriber
/// further behind skips the oldest ones.
pub const NEW_TRANSACTIONS_CAPACITY: usize = 4096;

/// Keccak-256 hash of the canonical paymaster bytecode (EIP-8141).
///
/// OQ1 (canonical paymaster bytecode): UNRESOLVED. The draft EIP does not pin
/// the canonical paymaster's bytecode, and no reference implementation
/// (execution-specs, execution-spec-tests, geth, goevmlab, hive) ships one.
/// Until it is pinned, this is a sentinel (`H256::zero()`) that no real account
/// code can hash to, so [`is_canonical_paymaster`] returns `false` for every
/// paymaster. That is the conservative interim: ALL paymasters are treated as
/// non-canonical, which only ever over-rejects (de-facto limit of one pending
/// sponsored frame tx per paymaster), never under-rejects. When the canonical
/// hash is pinned, replace this sentinel and the exact-match body below flips on
/// with no other change.
pub const FRAME_CANONICAL_PAYMASTER_CODE_HASH: H256 = H256::zero();

/// Whether `code` is the canonical EIP-8141 paymaster bytecode.
///
/// OQ1 interim: returns `false` for all paymasters because
/// [`FRAME_CANONICAL_PAYMASTER_CODE_HASH`] is an unresolved sentinel that no
/// real bytecode hashes to. The exact-keccak-match body is kept so this flips on
/// for free once the canonical hash is pinned upstream.
pub fn is_canonical_paymaster(code: &[u8]) -> bool {
    keccak(code) == FRAME_CANONICAL_PAYMASTER_CODE_HASH
}

/// A paymaster reservation recorded for a pending frame transaction (EIP-8141).
///
/// Computed during admission (`Blockchain::validate_transaction`) and threaded
/// into the locked insert in [`Mempool::add_transaction`], so a frame tx that
/// fails a later admission check never leaks a reservation. Decremented from all
/// reservation maps in the single removal path
/// ([`MempoolInner::remove_transaction_with_lock`]).
#[derive(Debug, Clone)]
pub struct FramePaymasterReservation {
    /// The paymaster (payer) that covers this transaction's max cost. For a
    /// self-funded sender this is the sender itself (OQ2).
    pub paymaster: Address,
    /// The max cost (TXPARAM 0x06) reserved against the paymaster's balance.
    pub reserved_cost: U256,
    /// What the payer is. Every kind reserves against the payer's balance; only
    /// a custom paymaster counts toward the one-pending-tx limit of a
    /// non-canonical paymaster (never canonical today, OQ1).
    pub payer_kind: PayerKind,
    /// The paymaster's head balance captured at admission time, so the locked
    /// re-check in [`Mempool::add_transaction`] can re-validate availability
    /// against the live reservation map without an async storage read while
    /// holding the write lock.
    pub paymaster_balance: U256,
    /// The addresses the validation prefix recovers with `ecrecover`, each
    /// listed once (EIP-8151).
    pub signer_dependencies: Vec<SignerDependency>,
    /// The storage slots the validation prefix read, each listed once, in
    /// order: the sender's own, and the key slots of a keyed account the default
    /// code authenticated (EIP-8141).
    pub storage_dependencies: Vec<StorageDependency>,
}

/// An address a pending frame transaction's validation prefix recovers with
/// `ecrecover`, other than its sender (EIP-8151). A change of that address's
/// code class can invalidate the transaction, so the pool limits how many
/// pending transactions depend on one address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SignerDependency {
    pub signer: Address,
}

/// A storage slot a pending frame transaction's validation prefix read
/// (EIP-8141): a slot of its sender, or a key slot of a keyed account whose key
/// the default code read. A block that changes the slot can invalidate the
/// transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StorageDependency {
    pub address: Address,
    pub slot: H256,
}

/// A pending frame transaction's revalidation descriptor: `(hash, payload hash,
/// sender, paymaster, payer kind)`. Returned by [`Mempool::pending_frame_txs`] for
/// the post-block revalidation pass, whose updates and evictions apply only to the
/// variant with that payload hash.
pub type PendingFrameTx = (H256, H256, Address, Address, PayerKind);

/// Precomputed inputs for the per-sender admission gates, re-checked atomically
/// inside [`Mempool::add_transaction`] under the insertion write lock so the
/// checks and the insert share one lock scope. `Blockchain::validate_transaction`
/// (which has the sender's on-chain nonce, balance, and the tx cost) computes
/// these and threads them through, closing the read-lock/write-lock TOCTOU where
/// two concurrent same-sender submissions could both pass against a stale
/// snapshot and then both insert, busting the per-sender budget (issue #6938).
///
/// The unlocked checks in `validate_transaction` remain as a cheap pre-filter;
/// this guard is the authoritative re-check under the write lock.
#[derive(Debug, Clone, Copy)]
pub struct SenderAdmission {
    /// The sender's on-chain nonce, used to tell executable txs from future
    /// ones and to measure the nonce gap.
    pub account_nonce: u64,
    /// Maximum number of queued (future/nonce-gapped) txs allowed for the
    /// sender (#6603).
    pub queued_max: usize,
    /// Mempool occupancy percentage at or above which a gapped-nonce tx is
    /// rejected; `100` disables the gate (#6609).
    pub gap_threshold: u8,
    /// Cumulative-balance inputs (#6606). `None` for frame txs, whose payer is
    /// unknown until execution and which are therefore not balance-gated.
    pub balance_check: Option<BalanceCheck>,
}

/// Inputs for the cumulative-balance gate (#6606): the incoming tx's cost and
/// the sender's on-chain balance, checked against the summed cost of the
/// sender's pooled txs.
#[derive(Debug, Clone, Copy)]
pub struct BalanceCheck {
    pub tx_cost: U256,
    pub sender_balance: U256,
}

/// An alternate announcer for a known-in-flight transaction hash. Carries the
/// announcer's own announced type and size so the eventual retry can validate
/// the response against the alternate's metadata (which may differ from the
/// primary announcer's, e.g. when one peer advertises a bare blob tx while
/// another advertises the full sidecar).
#[derive(Debug, Clone, Copy)]
pub struct Alternate {
    pub peer_id: H256,
    pub tx_type: u8,
    pub tx_size: usize,
}

/// The blob proofs a sidecar carries, which decide the requests it can serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobProofKind {
    /// One EIP-4844 proof per blob (a version-0 sidecar).
    Blob,
    /// One proof per cell of the extended blob (an EIP-7594 sidecar).
    Cell,
}

impl BlobProofKind {
    /// Whether `bundle` carries proofs of this kind.
    fn carried_by(self, bundle: &BlobsBundle) -> bool {
        match self {
            BlobProofKind::Blob => bundle.version == 0,
            BlobProofKind::Cell => bundle.version != 0,
        }
    }
}

/// Copies borrowed blob tuples out of the pool.
fn owned_blob_tuples(refs: &[Option<(&Blob, &Commitment, &[Proof])>]) -> Vec<Option<BlobTuple>> {
    refs.iter()
        .map(|entry| {
            entry.map(|(blob, commitment, proofs)| (Box::new(*blob), *commitment, proofs.to_vec()))
        })
        .collect()
}

/// Maps keyed by values that peers and RPC callers choose (transaction hashes, including hashes
/// a peer only announces, blob versioned hashes, sender and paymaster addresses, and peer ids,
/// which remote nodes pick for themselves) use a seeded hasher. With an unseeded one, a caller
/// can pick keys that share a bucket and turn every insert and lookup made under the mempool
/// lock into a scan. Only cell indices, bounded by a transaction's blob and column counts, keep
/// the unseeded hasher.
#[derive(Debug, Default)]
struct MempoolInner {
    broadcast_pool: SeededHashSet<H256>,
    /// The validated transactions, by transaction hash: what JSON-RPC looks them up
    /// by, block inclusion removes them by, and the duplicate check of EIP-8141
    /// acceptance (step 2) tests. Every map below that names a pooled transaction
    /// by hash uses this key too, except `by_payload_hash`, `in_flight_txs`,
    /// `alternates` and `recently_included`, which hold the hashes peers use.
    transaction_pool: SeededHashMap<H256, MempoolTransaction>,
    /// The transaction hash of every pooled transaction, by its payload hash (see
    /// [`Transaction::payload_hash`]): the hash peers announce, request and are
    /// served a transaction by, and the pool index those requests are checked
    /// against. The two differ only for an EIP-8141 frame transaction, whose
    /// variants that differ only in proofs of the same length share a transaction
    /// hash but not a payload hash. Written with every insertion into
    /// `transaction_pool` and cleared with every removal from it, so it holds
    /// exactly the pooled transactions.
    by_payload_hash: SeededHashMap<H256, H256>,
    blobs_bundle_pool: SeededHashMap<H256, BlobsBundle>,
    /// Payload hashes that have been requested via GetPooledTransactions but whose
    /// responses haven't arrived yet, each with the peer it is requested from.
    /// Used to avoid sending duplicate requests when multiple peers announce the
    /// same transaction.
    in_flight_txs: SeededHashMap<H256, H256>,
    /// Hashes of transactions admitted with `--mempool.private` set: they
    /// MUST NOT be propagated to peers via any P2P path (broadcast,
    /// new-peer pooled-hash dump, or `GetPooledTransactions` responses).
    /// Cleared on transaction removal alongside `broadcast_pool`.
    private_pool: SeededHashSet<H256>,
    /// For each announced (payload) hash, the queue of *alternate* announcers that also
    /// advertised it while the hash was already in-flight from someone else.
    /// Each entry carries the announcer's own announced type and size so the
    /// retry can validate the response against the alternate's metadata (which
    /// may differ from the primary's). Used as a fallback list when an in-flight
    /// request fails or the responding peer disconnects. The `Instant` records
    /// the last time the entry was touched so a periodic pruner can drop stale
    /// entries.
    alternates: SeededHashMap<H256, (VecDeque<Alternate>, Instant)>,
    /// Maps blob versioned hashes to transaction hashes that include them and a position inside
    /// blob bundle where blob and its adjacent data is available.
    blobs_bundle_by_versioned_hash: SeededHashMap<H256, SeededHashMap<H256, usize>>,
    txs_by_sender_nonce: BTreeMap<(H160, u64), H256>,
    txs_order: VecDeque<H256>,
    max_mempool_size: usize,
    max_blob_mempool_size: usize,
    // Max number of transactions to let the mempool order queue grow before pruning it
    mempool_prune_threshold: usize,

    // ── EIP-8070 / PeerDAS fields ────────────────────────────────────
    /// Bitmask of column indices this node is custodying (set via Engine API
    /// FCU v4 `custodyColumns`; defaults to 0 when sampling is disabled).
    custody_columns: u128,
    /// Verified cells for blob transactions that are in the pool.
    cells: SeededHashMap<H256, TxCells>,
    /// For each blob tx hash, the set of peer IDs that have announced it
    /// via NewPooledTransactionHashes72 (sampler role tracking).
    provider_announcers: SeededHashMap<H256, SeededHashSet<H256>>,
    /// How many hashes each peer holds in `in_flight_txs` (as the peer they are
    /// requested from), `alternates` and `provider_announcers` together, checked
    /// against `MAX_ANNOUNCED_HASHES_PER_PEER`. Every insertion into those maps
    /// charges the peer and every removal releases it; peers at zero are dropped.
    announced_per_peer: SeededHashMap<H256, usize>,
    /// Payload hashes of the transactions of recent head blocks, and of the pooled
    /// transactions those blocks removed, each with when its block was noted; entries
    /// older than `RECENTLY_INCLUDED_TTL` are dropped as the next block is noted.
    recently_included: SeededHashMap<H256, Instant>,
    /// Last announced cell_mask per peer (peer_id -> mask).
    /// Used to check which peers can serve a given column set.
    peer_cell_availability: SeededHashMap<H256, u128>,
    /// Tracks the currently pending frame transaction hash per sender (EIP-8141).
    /// At most one pending frame tx per sender is allowed to avoid ordering
    /// ambiguity and DoS. Populated on insert; cleared on removal.
    /// Must be kept consistent with `remove_transaction_with_lock`.
    pending_frame_tx_by_sender: SeededHashMap<Address, (H256, u64)>,
    /// Sum of reserved max-cost (TXPARAM 0x06) per paymaster across all pending
    /// frame txs that paymaster sponsors (EIP-8141). Admission checks a
    /// paymaster's balance against this running total so concurrently-pending
    /// sponsored txs cannot collectively overdraw it. Incremented in the locked
    /// section of `add_transaction`; decremented in `remove_transaction_with_lock`.
    reserved_pending_cost: SeededHashMap<Address, U256>,
    /// Count of pending frame txs sponsored by each custom (non-canonical)
    /// paymaster (EIP-8141); a default account is not counted. Bounded by
    /// `FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER`.
    /// Incremented in the locked section of `add_transaction`; decremented in
    /// `remove_transaction_with_lock`.
    noncanonical_paymaster_pending: SeededHashMap<Address, u8>,
    /// Per-frame-tx reservation record, keyed by tx hash. Carries the paymaster,
    /// reserved cost, canonical flag, and touched sender slots so the single
    /// removal path can decrement the other maps and the post-block revalidation
    /// can bound its affected set. Populated on insert; removed on removal.
    frame_tx_paymaster: SeededHashMap<H256, FramePaymasterReservation>,
    /// How many pending frame txs depend on each address their validation
    /// prefix recovers with `ecrecover` (EIP-8151), at most
    /// `FRAME_TX_MAX_PENDING_PER_SIGNER` each. Updated with `frame_tx_paymaster`.
    signer_pending_txs: SeededHashMap<Address, usize>,
    /// The pending frame txs that depend on each storage slot their validation
    /// prefix read, the reverse of the reservations' `storage_dependencies`.
    /// Updated with `frame_tx_paymaster`.
    storage_dependents: SeededHashMap<StorageDependency, Vec<H256>>,
}

/// Charges `peer` one announced hash against `MAX_ANNOUNCED_HASHES_PER_PEER`.
fn charge_announcer(announced_per_peer: &mut SeededHashMap<H256, usize>, peer: H256) {
    *announced_per_peer.entry(peer).or_default() += 1;
}

/// Releases one announced hash charged to `peer`, forgetting the peer once it
/// holds none. Every release must match a charge; a mismatch fails debug builds.
fn release_announcer(announced_per_peer: &mut SeededHashMap<H256, usize>, peer: H256) {
    let Entry::Occupied(mut entry) = announced_per_peer.entry(peer) else {
        debug_assert!(
            false,
            "peer {peer:#x} released an announced hash it was not charged for"
        );
        return;
    };
    let held = entry.get_mut();
    *held -= 1;
    if *held == 0 {
        entry.remove();
    }
}

impl MempoolInner {
    fn new(max_mempool_size: usize) -> Self {
        MempoolInner {
            txs_order: VecDeque::with_capacity(max_mempool_size * 2),
            transaction_pool: SeededHashMap::with_capacity_and_hasher(
                max_mempool_size,
                Default::default(),
            ),
            max_mempool_size,
            max_blob_mempool_size: MAX_BLOB_MEMPOOL_SIZE,
            mempool_prune_threshold: max_mempool_size + max_mempool_size / 2,
            ..Default::default()
        }
    }

    /// Rejects `dependencies` when one would take an address past
    /// `FRAME_TX_MAX_PENDING_PER_SIGNER`, not counting what the replaced
    /// transaction's `released` dependencies free.
    fn check_signer_dependencies(
        &self,
        dependencies: &[SignerDependency],
        released: &[SignerDependency],
    ) -> Result<(), MempoolError> {
        for dependency in dependencies {
            let pending = self
                .signer_pending_txs
                .get(&dependency.signer)
                .copied()
                .unwrap_or(0)
                .saturating_sub(usize::from(released.contains(dependency)));
            if pending >= FRAME_TX_MAX_PENDING_PER_SIGNER {
                return Err(MempoolError::FrameTxSignerDependencyLimit);
            }
        }
        Ok(())
    }

    fn add_signer_dependencies(&mut self, dependencies: &[SignerDependency]) {
        for dependency in dependencies {
            let count = self
                .signer_pending_txs
                .entry(dependency.signer)
                .or_insert(0);
            *count = count.saturating_add(1);
        }
    }

    fn add_storage_dependencies(&mut self, hash: H256, dependencies: &[StorageDependency]) {
        for dependency in dependencies {
            let dependents = self.storage_dependents.entry(*dependency).or_default();
            if !dependents.contains(&hash) {
                dependents.push(hash);
            }
        }
    }

    fn remove_storage_dependencies(&mut self, hash: &H256, dependencies: &[StorageDependency]) {
        for dependency in dependencies {
            if let Entry::Occupied(mut entry) = self.storage_dependents.entry(*dependency) {
                entry.get_mut().retain(|dependent| dependent != hash);
                if entry.get().is_empty() {
                    entry.remove();
                }
            }
        }
    }

    fn remove_signer_dependencies(&mut self, dependencies: &[SignerDependency]) {
        for dependency in dependencies {
            if let Entry::Occupied(mut entry) = self.signer_pending_txs.entry(dependency.signer) {
                *entry.get_mut() = entry.get().saturating_sub(1);
                if *entry.get() == 0 {
                    entry.remove();
                }
            }
        }
    }

    /// Drops every alternate announcer recorded for `hash`, releasing what each
    /// was charged against its announcement budget.
    fn remove_alternates(&mut self, hash: &H256) {
        if let Some((alternates, _)) = self.alternates.remove(hash) {
            for alternate in alternates {
                release_announcer(&mut self.announced_per_peer, alternate.peer_id);
            }
        }
    }

    /// Whether the pool holds, under transaction hash `hash`, the transaction whose
    /// payload hash is `payload_hash`, and not another variant of an EIP-8141 frame
    /// transaction that shares its transaction hash.
    fn holds_variant(&self, hash: &H256, payload_hash: H256) -> bool {
        self.transaction_pool
            .get(hash)
            .is_some_and(|tx| tx.payload_hash() == payload_hash)
    }

    /// Whether `tx_hash` is a pooled EIP-4844 transaction: the one type whose blob
    /// cells eth/72 retrieves and serves apart from its body (EIP-8070). An EIP-8141
    /// frame transaction with blobs travels whole, so its cells are neither served
    /// nor sampled.
    fn has_separate_cells(&self, tx_hash: &H256) -> bool {
        self.transaction_pool
            .get(tx_hash)
            .is_some_and(|tx| matches!(tx.transaction(), Transaction::EIP4844Transaction(_)))
    }

    /// Remove a transaction from the pool with the transaction pool lock already taken
    fn remove_transaction_with_lock(&mut self, hash: &H256) -> Result<(), StoreError> {
        let Some(tx) = self.transaction_pool.remove(hash) else {
            return Ok(());
        };
        if let Entry::Occupied(entry) = self.by_payload_hash.entry(tx.payload_hash())
            && entry.get() == hash
        {
            entry.remove();
        }
        // "Blob" means carrying a sidecar: an EIP-4844 tx or an EIP-8141 frame tx
        // with blobs, whose bundle is stored the same way.
        if tx.transaction().is_blob_carrying() {
            self.remove_blob_bundle(hash);
            // EIP-8070: prune cell data and provider tracking for this tx.
            self.cells.remove(hash);
            if let Some(announcers) = self.provider_announcers.remove(hash) {
                for peer in announcers {
                    release_announcer(&mut self.announced_per_peer, peer);
                }
            }
        }

        self.txs_by_sender_nonce.remove(&(tx.sender(), tx.nonce()));
        self.broadcast_pool.remove(hash);
        self.private_pool.remove(hash);

        // Clear ALL frame-tx reservation state in this single removal path
        // (eviction / inclusion / reorg all funnel through here), so no outer
        // call site must decrement anything (which would risk double-decrement).
        if matches!(tx.tx_type(), TxType::Frame) {
            let sender = tx.sender();
            if self
                .pending_frame_tx_by_sender
                .get(&sender)
                .is_some_and(|(h, _)| h == hash)
            {
                self.pending_frame_tx_by_sender.remove(&sender);
            }

            // Decrement the paymaster reservation maps using the recorded
            // reservation for this tx (if any).
            if let Some(reservation) = self.frame_tx_paymaster.remove(hash) {
                self.remove_signer_dependencies(&reservation.signer_dependencies);
                self.remove_storage_dependencies(hash, &reservation.storage_dependencies);
                let paymaster = reservation.paymaster;
                if let Entry::Occupied(mut entry) = self.reserved_pending_cost.entry(paymaster) {
                    let remaining = entry.get().saturating_sub(reservation.reserved_cost);
                    if remaining.is_zero() {
                        entry.remove();
                    } else {
                        *entry.get_mut() = remaining;
                    }
                }
                if reservation.payer_kind.is_pending_limited()
                    && let Entry::Occupied(mut entry) =
                        self.noncanonical_paymaster_pending.entry(paymaster)
                {
                    let remaining = entry.get().saturating_sub(1);
                    if remaining == 0 {
                        entry.remove();
                    } else {
                        *entry.get_mut() = remaining;
                    }
                }
            }
        }

        Ok(())
    }

    /// Insert a blobs bundle and its versioned-hash index entries with the lock already held.
    fn insert_blob_bundle(&mut self, tx_hash: H256, blobs_bundle: BlobsBundle) {
        for (i, c) in blobs_bundle.commitments.iter().enumerate() {
            let versioned_hash = kzg_commitment_to_versioned_hash(c);
            self.blobs_bundle_by_versioned_hash
                .entry(versioned_hash)
                .or_default()
                .insert(tx_hash, i);
        }
        self.blobs_bundle_pool.insert(tx_hash, blobs_bundle);
    }

    /// Remove a blobs bundle from the pool
    pub fn remove_blob_bundle(&mut self, hash: &H256) {
        let Some(h) = self.blobs_bundle_pool.remove(hash) else {
            return;
        };

        for commitment in &h.commitments {
            let versioned_hash = kzg_commitment_to_versioned_hash(commitment);
            if let Entry::Occupied(mut entry) =
                self.blobs_bundle_by_versioned_hash.entry(versioned_hash)
            {
                let txn_to_bundle = entry.get_mut();
                txn_to_bundle.remove(hash);
                if txn_to_bundle.is_empty() {
                    entry.remove();
                }
            }
        }
    }

    /// The `(tx_hash, blob_index)` of a pooled transaction that holds the blob behind
    /// `versioned_hash` and whose sidecar `serves` accepts, the lowest such pair if several do.
    ///
    /// Several transactions can carry the same blob, and they need not hold the same data: one
    /// can hold the full sidecar while another holds only cells sampled from peers, or the two
    /// can carry different proof formats. Each is checked instead of taking whichever the index
    /// lists first.
    fn blob_holder(
        &self,
        versioned_hash: &H256,
        serves: impl Fn(&H256, &BlobsBundle, usize) -> bool,
    ) -> Option<(H256, usize)> {
        self.blobs_bundle_by_versioned_hash
            .get(versioned_hash)?
            .iter()
            .filter(|(tx_hash, index)| {
                self.blobs_bundle_pool
                    .get(*tx_hash)
                    .is_some_and(|bundle| serves(tx_hash, bundle, **index))
            })
            .map(|(tx_hash, index)| (*tx_hash, *index))
            .min()
    }

    /// Number of blob (EIP-4844) txs currently in the pool. Each blob tx has
    /// exactly one bundle entry, so the bundle pool size is the blob tx count.
    fn blob_tx_count(&self) -> usize {
        self.blobs_bundle_pool.len()
    }

    /// The first nonce for `sender` that is NOT contiguously present starting
    /// from the on-chain `account_nonce` — i.e. the end of the executable run.
    /// A tx whose nonce equals this value is executable (it extends the run); a
    /// tx with a higher nonce is "future"/queued (there is a nonce gap below it).
    /// Lock-free: caller must hold the guard.
    fn next_executable_nonce(&self, sender: Address, account_nonce: u64) -> u64 {
        let mut expected = account_nonce;
        for (&(s, nonce), _) in self
            .txs_by_sender_nonce
            .range((sender, account_nonce)..=(sender, u64::MAX))
        {
            if s != sender || nonce != expected {
                break;
            }
            expected += 1;
        }
        expected
    }

    /// True if a tx at `tx_nonce` from `sender` would be a future/queued tx
    /// (nonce-gapped) rather than executable, given the on-chain `account_nonce`.
    fn is_future(&self, sender: Address, account_nonce: u64, tx_nonce: u64) -> bool {
        tx_nonce > self.next_executable_nonce(sender, account_nonce)
    }

    /// Count of `sender`'s pooled txs that are future/queued (beyond the
    /// contiguous executable run from `account_nonce`).
    fn queued_count_for_sender(&self, sender: Address, account_nonce: u64) -> usize {
        let gap = self.next_executable_nonce(sender, account_nonce);
        self.txs_by_sender_nonce
            .range((sender, gap)..=(sender, u64::MAX))
            .count()
    }

    /// Pool occupancy as an integer percentage of the configured maximum, in
    /// `[0, 100]`; `0` when the pool is unbounded (`max_mempool_size == 0`). See
    /// [`Mempool::occupancy_pct`] for the rationale; this is the lock-free core
    /// so it can be reused under an already-held write lock.
    fn occupancy_pct_inner(&self) -> u8 {
        if self.max_mempool_size == 0 {
            return 0;
        }
        let pct = self.transaction_pool.len().saturating_mul(100) / self.max_mempool_size;
        pct.min(100) as u8
    }

    /// Sum of the cost (`cost_without_base_fee`) of `sender`'s pooled txs at or
    /// above `account_nonce`, optionally excluding one hash. See
    /// [`Mempool::sum_cost_for_sender`] for the fail-closed rationale; this is
    /// the lock-free core so it can be reused under an already-held write lock.
    fn sum_cost_for_sender_inner(
        &self,
        sender: Address,
        account_nonce: u64,
        exclude: Option<H256>,
    ) -> Result<U256, MempoolError> {
        let mut total = U256::zero();
        for (_key, hash) in self
            .txs_by_sender_nonce
            .range((sender, account_nonce)..=(sender, u64::MAX))
        {
            if Some(*hash) == exclude {
                continue;
            }
            let tx = self.transaction_pool.get(hash).ok_or_else(|| {
                MempoolError::StoreError(StoreError::Custom(format!(
                    "mempool index/pool inconsistency: hash {hash:?} in sender-nonce index but missing from transaction_pool",
                )))
            })?;
            let cost = tx
                .cost_without_base_fee()
                .ok_or(MempoolError::InvalidTxGasvalues)?;
            total = total
                .checked_add(cost)
                .ok_or(MempoolError::InvalidTxGasvalues)?;
        }
        Ok(total)
    }

    /// Authoritative per-sender admission re-check, run under the insertion
    /// write lock so each gate reads the live pool state that the insert will
    /// mutate — closing the TOCTOU against the unlocked pre-filter in
    /// `validate_transaction` (issue #6938). The incoming tx is not yet in the
    /// pool; the caller removes any replaced tx *after* this check (under the
    /// same lock), so a same-`(sender, nonce)` predecessor is still present here.
    fn check_admission(
        &self,
        sender: Address,
        tx_nonce: u64,
        admission: &SenderAdmission,
    ) -> Result<(), MempoolError> {
        // Whether this insert replaces a tx already occupying the sender's nonce
        // slot, determined *live* under the write lock rather than precomputed in
        // `validate_transaction` — otherwise a concurrent removal in the
        // validate→insert window could leave a stale "is replacement" flag and
        // let a now-fresh gapped/future tx skip the gates below (issue #6938).
        let replaced = self.txs_by_sender_nonce.get(&(sender, tx_nonce)).copied();

        // A replacement neither grows the queue nor introduces a nonce gap, so it
        // is exempt from the queued cap and the gap gate.
        if replaced.is_none() {
            // Per-account queued (future/nonce-gapped) cap (#6603). Only future
            // txs count; executable/contiguous ones are never capped.
            if self.is_future(sender, admission.account_nonce, tx_nonce) {
                let queued = self.queued_count_for_sender(sender, admission.account_nonce);
                if queued >= admission.queued_max {
                    return Err(MempoolError::MaxQueuedTxsPerAccountExceeded {
                        sender,
                        count: queued,
                        limit: admission.queued_max,
                    });
                }
            }
            // Gapped-nonce rejection under pool pressure (#6609). A gap is a
            // forward jump (`>`); `tx_nonce < account_nonce` was already rejected
            // as `NonceTooLow` in `validate_transaction`, so `>` and `!=` coincide
            // here, but `>` states the intent and is robust to future refactors.
            if tx_nonce > admission.account_nonce && admission.gap_threshold < 100 {
                let occupancy_pct = self.occupancy_pct_inner();
                if occupancy_pct >= admission.gap_threshold {
                    return Err(MempoolError::GapAdmissionDeniedUnderPressure {
                        occupancy_pct,
                        nonce_gap: tx_nonce.saturating_sub(admission.account_nonce),
                    });
                }
            }
        }
        // Cumulative balance across the sender's pending txs (#6606). Runs for
        // replacements too — `replaced` (the predecessor at this nonce, still in
        // the pool) is excluded from the sum so the bump isn't double-counted.
        // Skipped for frame txs (`None`).
        if let Some(BalanceCheck {
            tx_cost,
            sender_balance,
        }) = admission.balance_check
        {
            let existing =
                self.sum_cost_for_sender_inner(sender, admission.account_nonce, replaced)?;
            let total = existing
                .checked_add(tx_cost)
                .ok_or(MempoolError::InvalidTxGasvalues)?;
            if total > sender_balance {
                return Err(MempoolError::InsufficientCumulativeBalance {
                    required: total,
                    available: sender_balance,
                });
            }
        }
        Ok(())
    }

    /// Number of non-blob txs currently in the pool.
    fn regular_tx_count(&self) -> usize {
        // `saturating_sub`: a blob bundle is inserted before its tx (see
        // `add_blob_transaction_to_pool`), so in that window the bundle count can
        // briefly exceed the tx entries. Treat the undercount as 0 regular txs
        // rather than underflowing (which would wrongly trigger eviction).
        self.transaction_pool
            .len()
            .saturating_sub(self.blob_tx_count())
    }

    /// Evict the oldest regular (non-blob) transactions until the regular pool is
    /// back under its cap. Only drains `txs_order`, so blob txs are never evicted
    /// by regular-tx pressure.
    fn remove_oldest_regular_transaction(&mut self) -> Result<(), StoreError> {
        while self.regular_tx_count() >= self.max_mempool_size {
            let Some(oldest_hash) = self.txs_order.pop_front() else {
                warn!(
                    "Regular mempool is full but there are no transactions to remove, this should not happen and will make the mempool grow indefinitely"
                );
                break;
            };
            let is_frame_tx = self
                .transaction_pool
                .get(&oldest_hash)
                .is_some_and(|tx| matches!(&**tx, Transaction::FrameTransaction(_)));
            let victim = if is_frame_tx {
                self.worst_frame_tx().unwrap_or(oldest_hash)
            } else {
                oldest_hash
            };
            // The arrival-order entry is spent only when it is the victim; a
            // reprieved transaction keeps its place at the head of the queue.
            if victim != oldest_hash {
                self.txs_order.push_front(oldest_hash);
            }
            self.remove_transaction_with_lock(&victim)?;
        }

        Ok(())
    }

    /// The frame transaction the EIP-8141 eviction order sacrifices first:
    /// nearest expiry deadline, then lowest priority fee. Transactions with no
    /// deadline sort last.
    ///
    /// The order's first tier, transactions already invalid against the current
    /// head, is served by the revalidation after each block, which has the
    /// head-state view this path lacks.
    ///
    /// Scans the pool, so it runs only when arrival order already picked a frame
    /// transaction for eviction.
    fn worst_frame_tx(&self) -> Option<H256> {
        self.transaction_pool
            .iter()
            .filter_map(|(hash, tx)| match &**tx {
                Transaction::FrameTransaction(frame_tx) => Some((
                    *hash,
                    frame_tx.expiry_deadline().unwrap_or(u64::MAX),
                    tx.max_priority_fee().unwrap_or_default(),
                )),
                _ => None,
            })
            .min_by_key(|&(_, deadline, priority_fee)| (deadline, priority_fee))
            .map(|(hash, _, _)| hash)
    }

    /// Evict blob transactions until the blob sub-pool is back under its cap.
    ///
    /// Unlike a FIFO, this drops the *least includable* blob tx first. "Least
    /// includable" is approximated by how deep a tx sits in its own sender's
    /// queue: the nonce offset from that sender's lowest pooled blob nonce. A
    /// large offset means the tx sits behind earlier same-sender blobs and
    /// can't be included until those clear, so it is the safest to drop. Ties
    /// are broken by lowest blob fee.
    ///
    /// The offset is measured per-sender on purpose. A raw cross-sender nonce
    /// comparison would penalize long-lived high-throughput senders (e.g. a
    /// rollup sequencer) whose on-wire nonces are large but whose txs are
    /// perfectly includable. Measuring within a sender preserves the
    /// low-offset, ready-to-include blobs the block builder actually needs
    /// instead of FIFO-evicting them just because they arrived early.
    fn remove_worst_blob_transaction(&mut self) -> Result<(), StoreError> {
        while self.blob_tx_count() > self.max_blob_mempool_size {
            // `blobs_bundle_pool` is keyed by blob-tx hash, so its keys are
            // exactly the blob txs currently held. First pass: lowest pooled
            // blob nonce per sender, the per-sender baseline for the offset.
            let mut min_nonce_by_sender: SeededHashMap<Address, u64> = SeededHashMap::default();
            for tx in self
                .blobs_bundle_pool
                .keys()
                .filter_map(|hash| self.transaction_pool.get(hash))
            {
                min_nonce_by_sender
                    .entry(tx.sender())
                    .and_modify(|n| *n = (*n).min(tx.nonce()))
                    .or_insert(tx.nonce());
            }
            // O(N) scan over the blob sub-pool (N <= max_blob_mempool_size, 512
            // today). Fine at this cap; revisit (e.g. a priority index) before
            // exposing a much larger cap via CLI.
            let worst = self
                .blobs_bundle_pool
                .keys()
                .filter_map(|hash| self.transaction_pool.get(hash).map(|tx| (*hash, tx)))
                .max_by_key(|(_, tx)| {
                    let baseline = min_nonce_by_sender.get(&tx.sender()).copied().unwrap_or(0);
                    let offset = tx.nonce().saturating_sub(baseline);
                    (offset, Reverse(tx.max_fee_per_blob_gas()))
                })
                .map(|(hash, _)| hash);
            match worst {
                Some(hash) => self.remove_transaction_with_lock(&hash)?,
                None => {
                    warn!(
                        "Blob mempool is over cap but no evictable blob transaction is present, this should not happen"
                    );
                    break;
                }
            }
        }

        Ok(())
    }

    /// Check whether a new frame transaction from `sender` at `nonce` can be
    /// admitted under the one-pending-frame-tx-per-sender policy.
    ///
    /// - If no frame tx from `sender` is pending: permit (return `Ok(None)`).
    /// - If a frame tx with the **same nonce** is pending: defer to fee-bump
    ///   replacement (`find_tx_to_replace` handles price checks); return the
    ///   existing hash so the caller can remove it first.
    /// - If a frame tx with a **different nonce** is pending: reject with
    ///   `FrameTxSenderAlreadyPending`.
    ///
    /// Must be called under the mempool write lock so the check and the
    /// subsequent insert are atomic (no TOCTOU race).
    fn check_frame_tx_sender_pending(
        &self,
        sender: Address,
        nonce: u64,
        incoming_hash: H256,
    ) -> Result<Option<H256>, MempoolError> {
        let Some(&(existing_hash, existing_nonce)) = self.pending_frame_tx_by_sender.get(&sender)
        else {
            return Ok(None);
        };
        if existing_hash == incoming_hash {
            // Same tx already in pool (re-announced); not a conflict.
            return Ok(None);
        }
        if existing_nonce == nonce {
            // Same nonce: the incoming tx is a fee-bump replacement; let
            // `find_tx_to_replace` validate the price bump.
            Ok(Some(existing_hash))
        } else {
            // Different nonce: a live frame tx from this sender is already
            // pending at a different nonce, reject.
            Err(MempoolError::FrameTxSenderAlreadyPending)
        }
    }
}

#[derive(Debug)]
pub struct Mempool {
    inner: RwLock<MempoolInner>,
    /// Signaled on transaction and blobs bundle insertions so payload
    /// builders can await new work instead of busy-looping.
    tx_added: tokio::sync::Notify,
    /// Monotonic counter incremented on every transaction insertion. Used by
    /// the payload builder to detect whether new txs landed since it last
    /// snapshotted the mempool, so it can decide whether a stale build is safe
    /// to return.
    tx_seq: AtomicU64,
    /// Every transaction added to the pool for broadcast, with its hash. Private
    /// transactions are left out, as they are from P2P.
    new_transactions: tokio::sync::broadcast::Sender<(H256, MempoolTransaction)>,
    /// When true, the EIP-8070 sampler/provider state machine is active.
    /// When false (default), the node always acts as provider (p=1.0).
    pub blob_sampling_enabled: bool,
    /// When true, this node always acts as provider (p=1.0) for every blob tx
    /// regardless of the pseudo-random role decision. Block builders SHOULD
    /// permanently act in eager mode (EIP-8070) to ensure they hold complete blob
    /// data for every tx they include. Set at startup via `--blob-eager-provider`,
    /// and latched permanently by [`Mempool::latch_eager_provider`] the first time
    /// the CL asks this node to build a payload.
    eager_provider: AtomicBool,
    /// Monotonic counter bumped whenever `custody_columns` changes value (via
    /// the Engine API FCU v4). The p2p sweep compares it against its last-seen
    /// value to re-sample pending blob txs for newly-custodied columns.
    custody_generation: AtomicU64,
    /// Immutable replacement fee bump policy `(regular_pct, blob_pct)` used by the
    /// locked replacement check in `add_transaction_inner`. Configured explicitly via
    /// [`Self::with_price_bumps`] or latched once from the first `find_tx_to_replace`
    /// call (matching `Blockchain`'s immutable `BlockchainOptions`), defaulting to
    /// `(DEFAULT_PRICE_BUMP_PERCENT, DEFAULT_BLOB_PRICE_BUMP_PERCENT)`.
    replacement_policy: std::sync::OnceLock<(u64, u64)>,
}

impl Default for Mempool {
    fn default() -> Self {
        Self::new(0)
    }
}

/// Snapshot of a pooled blob transaction's announcement metadata computed under a single
/// mempool read lock without cloning the `BlobsBundle` (up to ~786 KiB per tx).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobAnnouncementInfo {
    /// Whether the stored bundle holds full blobs matching its commitments (required for
    /// pre-eth/72 announcements; elided eth/72 bundles have `blobs.len() != commitments.len()`).
    pub is_full_bundle: bool,
    /// RLP payload byte length of `(wrapper_version?, blobs, commitments, proofs)` in
    /// `WrappedEIP4844Transaction` encoding.
    pub sidecar_fields_rlp_len: usize,
    /// Cell availability mask for eth/72 announcements (`u128::MAX` if full blobs are held,
    /// otherwise the sampled cells mask).
    pub available_cell_mask: u128,
}

impl Mempool {
    pub fn new(max_mempool_size: usize) -> Self {
        Mempool {
            inner: RwLock::new(MempoolInner::new(max_mempool_size)),
            tx_added: tokio::sync::Notify::new(),
            tx_seq: AtomicU64::new(0),
            new_transactions: tokio::sync::broadcast::channel(NEW_TRANSACTIONS_CAPACITY).0,
            blob_sampling_enabled: false,
            eager_provider: AtomicBool::new(false),
            custody_generation: AtomicU64::new(0),
            replacement_policy: std::sync::OnceLock::new(),
        }
    }

    /// Configure immutable replacement price bump percentages (defaults to
    /// [`crate::DEFAULT_PRICE_BUMP_PERCENT`] and [`crate::DEFAULT_BLOB_PRICE_BUMP_PERCENT`]).
    /// Builder-style; once set, lookups cannot overwrite this policy.
    pub fn with_price_bumps(self, price_bump_percent: u64, blob_price_bump_percent: u64) -> Self {
        let _ = self
            .replacement_policy
            .set((price_bump_percent, blob_price_bump_percent));
        self
    }

    fn replacement_price_bumps(&self) -> (u64, u64) {
        self.replacement_policy.get().copied().unwrap_or((
            crate::DEFAULT_PRICE_BUMP_PERCENT,
            crate::DEFAULT_BLOB_PRICE_BUMP_PERCENT,
        ))
    }

    /// Create a mempool with blob sampling enabled.
    pub fn new_with_sampling(max_mempool_size: usize) -> Self {
        Mempool {
            blob_sampling_enabled: true,
            ..Self::new(max_mempool_size)
        }
    }

    /// Override the blob sub-pool capacity (defaults to [`MAX_BLOB_MEMPOOL_SIZE`]).
    /// Builder-style; intended for configuration and tests.
    pub fn with_max_blob_mempool_size(self, max_blob_mempool_size: usize) -> Self {
        if let Ok(mut inner) = self.inner.write() {
            inner.max_blob_mempool_size = max_blob_mempool_size;
        }
        self
    }

    /// Create a mempool with blob sampling enabled and eager-provider mode on.
    /// Block builders should use this so they always act as providers (EIP-8070,
    /// "Execution clients :: Local block builders").
    pub fn new_with_eager_provider(max_mempool_size: usize) -> Self {
        Mempool {
            blob_sampling_enabled: true,
            eager_provider: AtomicBool::new(true),
            ..Self::new(max_mempool_size)
        }
    }

    /// Whether this node acts as an eager provider (p=1.0 for every blob tx).
    pub fn is_eager_provider(&self) -> bool {
        self.eager_provider.load(Ordering::Acquire)
    }

    /// Latch eager-provider mode on permanently. Called when the CL asks this node
    /// to build a payload: EIP-8070 says a block builder SHOULD permanently act in
    /// eager mode, so that it holds complete blob data for every tx it includes.
    /// The latch is one-way on purpose — dropping back to sampling between slots
    /// would leak the node's proposer schedule through its fetch pattern.
    ///
    /// Inert unless sampling is enabled: without `--blob-sampling` the node is
    /// already a full-replication provider.
    pub fn latch_eager_provider(&self) {
        if !self.blob_sampling_enabled {
            return;
        }
        if !self.eager_provider.swap(true, Ordering::AcqRel) {
            info!(
                "Local payload build requested: latching EIP-8070 eager-provider mode (full blob payloads for every blob tx)"
            );
            // Blob txs already pending were fetched as a sampler, so only custody
            // columns are held — far short of the 64 needed to reconstruct a blob.
            // Bumping the generation makes the p2p sweep back-fill the missing
            // columns, so the pool holds complete blobs by the time transactions
            // are selected.
            self.custody_generation.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Receives every transaction added to the pool from now on, with its hash,
    /// except private ones. Backs `eth_newPendingTransactionFilter` and
    /// `eth_subscribe("newPendingTransactions")`.
    pub fn subscribe_new_transactions(
        &self,
    ) -> tokio::sync::broadcast::Receiver<(H256, MempoolTransaction)> {
        self.new_transactions.subscribe()
    }

    pub(crate) fn tx_added(&self) -> &tokio::sync::Notify {
        &self.tx_added
    }

    pub(crate) fn tx_seq(&self) -> u64 {
        self.tx_seq.load(Ordering::Acquire)
    }

    fn write(&self) -> Result<std::sync::RwLockWriteGuard<'_, MempoolInner>, StoreError> {
        self.inner
            .write()
            .map_err(|error| StoreError::MempoolWriteLock(error.to_string()))
    }

    fn read(&self) -> Result<std::sync::RwLockReadGuard<'_, MempoolInner>, StoreError> {
        self.inner
            .read()
            .map_err(|error| StoreError::MempoolReadLock(error.to_string()))
    }

    /// Add transaction to the pool without doing validity checks, except for the
    /// one-pending-frame-tx-per-sender policy which must run under this lock to
    /// avoid a TOCTOU race (EIP-8141, review fix 1.6).
    ///
    /// The per-sender admission gates (queued cap, gapped-nonce, cumulative
    /// balance) are re-checked *here*, atomically under the write lock, when a
    /// [`SenderAdmission`] is passed (see [`MempoolInner::check_admission`]).
    /// `Blockchain::validate_transaction` supplies the precomputed inputs so the
    /// gates read the live pool state the insert will mutate. Executable
    /// (contiguous-nonce) txs are never queued-capped, so a single sender can
    /// hold arbitrarily many (bounded only by the global mempool size).
    ///
    /// The transaction's hash is queued for P2P broadcast. Use
    /// [`Self::add_transaction_no_broadcast`] for the private-mempool path.
    pub fn add_transaction(
        &self,
        hash: H256,
        sender: Address,
        transaction: MempoolTransaction,
        frame_reservation: Option<FramePaymasterReservation>,
        sender_admission: Option<SenderAdmission>,
    ) -> Result<(), MempoolError> {
        self.add_transaction_inner(
            hash,
            sender,
            transaction,
            None,
            frame_reservation,
            sender_admission,
            true,
        )
    }

    /// Add transaction to the pool without queueing it for P2P broadcast.
    /// Used by the private-mempool path: the tx is available to the local
    /// payload builder but never gossiped to peers. Admission gating is
    /// identical to [`Self::add_transaction`] — only propagation differs.
    pub fn add_transaction_no_broadcast(
        &self,
        hash: H256,
        sender: Address,
        transaction: MempoolTransaction,
        frame_reservation: Option<FramePaymasterReservation>,
        sender_admission: Option<SenderAdmission>,
    ) -> Result<(), MempoolError> {
        self.add_transaction_inner(
            hash,
            sender,
            transaction,
            None,
            frame_reservation,
            sender_admission,
            false,
        )
    }

    /// Atomically add a blob transaction and its sidecar bundle under a single write lock.
    ///
    /// Re-checks `contains_key(&hash)` under the write lock before running admission or
    /// same-nonce replacement, so concurrent submissions of the same blob tx hash cannot
    /// overwrite or strip the existing sidecar bundle.
    pub fn add_blob_transaction(
        &self,
        hash: H256,
        sender: Address,
        transaction: MempoolTransaction,
        blobs_bundle: BlobsBundle,
        frame_reservation: Option<FramePaymasterReservation>,
        sender_admission: Option<SenderAdmission>,
    ) -> Result<(), MempoolError> {
        self.add_transaction_inner(
            hash,
            sender,
            transaction,
            Some(blobs_bundle),
            frame_reservation,
            sender_admission,
            true,
        )
    }

    /// Private-mempool counterpart of [`Self::add_blob_transaction`].
    pub fn add_blob_transaction_no_broadcast(
        &self,
        hash: H256,
        sender: Address,
        transaction: MempoolTransaction,
        blobs_bundle: BlobsBundle,
        frame_reservation: Option<FramePaymasterReservation>,
        sender_admission: Option<SenderAdmission>,
    ) -> Result<(), MempoolError> {
        self.add_transaction_inner(
            hash,
            sender,
            transaction,
            Some(blobs_bundle),
            frame_reservation,
            sender_admission,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn add_transaction_inner(
        &self,
        hash: H256,
        sender: Address,
        transaction: MempoolTransaction,
        blobs_bundle: Option<BlobsBundle>,
        frame_reservation: Option<FramePaymasterReservation>,
        sender_admission: Option<SenderAdmission>,
        broadcast: bool,
    ) -> Result<(), MempoolError> {
        let mut inner = self.write()?;
        let is_frame = matches!(transaction.tx_type(), TxType::Frame);
        let is_blob = transaction.transaction().is_blob_carrying();

        // Re-check for an existing identical hash under the write lock before
        // admission/replacement. Two concurrent submissions can both pass the
        // unlocked pre-check (e.g. while KZG verification or validation runs
        // off-thread); without this locked guard, same-nonce replacement would
        // either delete the first submission's sidecar bundle for `hash` or
        // reject the duplicate as an underpriced replacement.
        if (blobs_bundle.is_some() || sender_admission.is_some() || is_frame)
            && inner.transaction_pool.contains_key(&hash)
        {
            if !broadcast && inner.broadcast_pool.contains(&hash) {
                warn!(%hash, "tx already public; --mempool.private cannot retroactively un-broadcast");
            }
            return Ok(());
        }

        // Atomic replacement price-bump & category re-check under the write lock
        // against the LIVE occupant of `(sender, nonce)`. The unlocked
        // `find_tx_to_replace` check in `validate_transaction` is only a
        // pre-filter: a higher-priced tx can land in `(sender, nonce)` during
        // the validate→insert window, so without this locked re-check a
        // concurrent lower-priced submission would displace it.
        if (sender_admission.is_some() || is_frame)
            && let Some(&old_hash) = inner
                .txs_by_sender_nonce
                .get(&(sender, transaction.nonce()))
            && old_hash != hash
        {
            let old_tx = inner.transaction_pool.get(&old_hash).ok_or_else(|| {
                MempoolError::StoreError(StoreError::Custom(format!(
                    "mempool index/pool inconsistency: hash {old_hash:?} in sender-nonce index but missing from transaction_pool",
                )))
            })?;
            let (price_bump_percent, blob_price_bump_percent) = self.replacement_price_bumps();
            validate_replacement(
                old_tx.transaction(),
                transaction.transaction(),
                price_bump_percent,
                blob_price_bump_percent,
            )?;
        }

        // Per-sender admission gates (queued cap #6603, gapped-nonce #6609,
        // cumulative balance #6606), re-checked atomically under the same write
        // lock as the insertion so two concurrent submissions from one sender
        // can't both pass against a stale snapshot and race past the budget
        // (issue #6938). Runs before any mutation so a rejection has no side
        // effect. `None` for direct/test inserts that bypass admission.
        if let Some(admission) = &sender_admission {
            inner.check_admission(sender, transaction.nonce(), admission)?;

            // Non-frame replacement: remove the tx currently occupying this
            // sender's nonce slot (if any) under this same lock, *after*
            // `validate_replacement` and `check_admission` observed it (for the
            // price bump, replacement exemption, and excluded-cost sum). Doing
            // the removal here — rather than in the caller before the lock —
            // keeps replacement validation, the gates, the removal, and the
            // insert in one atomic scope (issue #6938). Gated on the admission
            // guard, so raw index-only inserts (`None`, used by direct callers)
            // keep their existing behavior. Frame txs defer their slot removal
            // to the paymaster re-check below, so a rejected fee-bump leaves the
            // old tx intact.
            if !is_frame
                && let Some(&old_hash) = inner
                    .txs_by_sender_nonce
                    .get(&(sender, transaction.nonce()))
            {
                inner.remove_transaction_with_lock(&old_hash)?;
            }
        }

        // One-pending-frame-tx-per-sender gate (EIP-8141 §Mempool, review fix 1.6).
        // Must run under the write lock so the check and insert are atomic.
        if is_frame {
            let nonce = transaction.nonce();
            // Same-nonce replacement: capture the old tx's hash WITHOUT removing
            // it yet. Removal must be atomic with the re-check below so a
            // rejected fee-bump never leaves the sender with neither the old nor
            // the new tx. Price validation already ran in validate_transaction.
            let existing_frame_hash = inner.check_frame_tx_sender_pending(sender, nonce, hash)?;

            // Paymaster availability + non-canonical-limit re-check under the
            // write lock. The check in `validate_transaction` is an unlocked
            // pre-filter; this locked re-check against the live reservation maps
            // is what holds the limit and the availability invariant under
            // concurrent admissions for different senders sharing one paymaster
            // (the same TOCTOU class review fix 1.6 closed for the per-sender
            // gate). Runs before any insertion or removal so a rejection has no
            // side effect.
            if let Some(reservation) = &frame_reservation {
                // Account for the impending removal of the old same-nonce tx: if
                // it shares the new tx's paymaster, its reservation will be
                // released the moment we remove it, so it must not block a
                // same-paymaster fee-bump. Subtract the old tx's reserved cost
                // (availability) and one pending slot (non-canonical limit).
                let old_reservation = existing_frame_hash
                    .as_ref()
                    .and_then(|old_hash| inner.frame_tx_paymaster.get(old_hash))
                    .filter(|old| old.paymaster == reservation.paymaster);

                if reservation.payer_kind.is_pending_limited() {
                    let mut pending = inner
                        .noncanonical_paymaster_pending
                        .get(&reservation.paymaster)
                        .copied()
                        .unwrap_or(0);
                    if old_reservation.is_some_and(|old| old.payer_kind.is_pending_limited()) {
                        pending = pending.saturating_sub(1);
                    }
                    if pending >= FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER {
                        return Err(MempoolError::FrameTxNonCanonicalPaymasterLimit);
                    }
                }
                let released = existing_frame_hash
                    .as_ref()
                    .and_then(|old_hash| inner.frame_tx_paymaster.get(old_hash))
                    .map_or(&[][..], |old| old.signer_dependencies.as_slice());
                inner.check_signer_dependencies(&reservation.signer_dependencies, released)?;
                let mut reserved = inner
                    .reserved_pending_cost
                    .get(&reservation.paymaster)
                    .copied()
                    .unwrap_or_default();
                if let Some(old) = old_reservation {
                    reserved = reserved.saturating_sub(old.reserved_cost);
                }
                if reservation.paymaster_balance.saturating_sub(reserved)
                    < reservation.reserved_cost
                {
                    return Err(MempoolError::FrameTxPaymasterUnderfunded);
                }
            }

            // Re-check passed: now remove whatever tx currently occupies this
            // sender's nonce slot (releasing any reservation) so the new frame tx
            // can take it. Done only after the re-check so a rejection leaves the
            // original pending tx intact. The predecessor may be a NON-frame tx:
            // `find_tx_to_replace` (which validated the fee bump in
            // `validate_transaction`) matches any tx type, but
            // `check_frame_tx_sender_pending`/`existing_frame_hash` only sees frame
            // predecessors. Removing by the (sender, nonce) slot — instead of just
            // `existing_frame_hash` — covers both, so a same-nonce legacy/EIP-1559
            // tx is properly replaced rather than orphaned in the pool (its index
            // entry is overwritten below while the tx itself leaks). When the
            // predecessor is the same-nonce frame tx, the slot already points to it,
            // so this is equivalent to the previous `existing_frame_hash` removal.
            if let Some(&old_hash) = inner.txs_by_sender_nonce.get(&(sender, nonce)) {
                inner.remove_transaction_with_lock(&old_hash)?;
            }
        }

        // Prune the regular order queue if it has grown too much
        if inner.txs_order.len() > inner.mempool_prune_threshold {
            // NOTE: we do this to avoid borrow checker errors
            let txpool = core::mem::take(&mut inner.transaction_pool);
            inner.txs_order.retain(|tx| txpool.contains_key(tx));
            inner.transaction_pool = txpool;
        }
        // Blob txs are evicted against their own cap so a flood of regular txs
        // can't push them out (and vice versa). Blob eviction is value/nonce
        // ordered (see `remove_worst_blob_transaction`), not FIFO, so it never
        // drops the next-includable blob tx; regular txs stay FIFO.
        if is_blob {
            // Insert the sidecar under this same write lock after admission and
            // same-nonce replacement succeed, so `blob_tx_count` counts the incoming
            // tx during cap eviction while `transaction_pool` does not yet contain
            // `hash` (so `remove_worst_blob_transaction` cannot evict the incoming tx).
            let inserted_bundle = if let Some(bundle) = blobs_bundle {
                inner.insert_blob_bundle(hash, bundle);
                true
            } else {
                false
            };
            if inner.blob_tx_count() > inner.max_blob_mempool_size
                && let Err(e) = inner.remove_worst_blob_transaction()
            {
                if inserted_bundle {
                    inner.remove_blob_bundle(&hash);
                }
                return Err(e.into());
            }
        } else {
            // The regular tx isn't in the pool yet (inserted below), so
            // `regular_tx_count()` is the count *before* this tx: `>= max` means
            // we're already at cap and must evict to make room. (Mirror of the
            // blob branch, which uses `>` because the bundle is inserted first
            // and is therefore already counted by `blob_tx_count`.)
            if inner.regular_tx_count() >= inner.max_mempool_size {
                inner.remove_oldest_regular_transaction()?;
            }
            inner.txs_order.push_back(hash);
        }
        let tx_nonce = transaction.nonce();
        let payload_hash = transaction.payload_hash();
        let announced = broadcast.then(|| transaction.clone());
        inner.txs_by_sender_nonce.insert((sender, tx_nonce), hash);
        // An entry under the same transaction hash is replaced only by a raw insert
        // of a transaction that is not a frame transaction, whose payload hash is its
        // transaction hash; still, never leave a stale payload hash behind.
        if let Some(replaced) = inner.transaction_pool.insert(hash, transaction)
            && replaced.payload_hash() != payload_hash
        {
            inner.by_payload_hash.remove(&replaced.payload_hash());
        }
        inner.by_payload_hash.insert(payload_hash, hash);
        // Private txs are held for local block building only: they never enter
        // the broadcast pool, so no P2P path can pick them up.
        if broadcast {
            inner.broadcast_pool.insert(hash);
        } else {
            inner.private_pool.insert(hash);
        }
        inner.remove_alternates(&payload_hash);

        // Track per-sender pending frame tx for EIP-8141 admission gating.
        // Storing the nonce alongside the hash keeps the conflict check O(1).
        if is_frame {
            inner
                .pending_frame_tx_by_sender
                .insert(sender, (hash, tx_nonce));

            // Increment the paymaster reservation maps for this frame tx. The
            // reservation was computed during admission (validate_transaction)
            // and is applied here, under the write lock, only once the tx has
            // cleared every admission check and is actually being inserted (so a
            // tx rejected after the availability check never leaks a
            // reservation). Decremented atomically in the single removal path.
            if let Some(reservation) = frame_reservation {
                let paymaster = reservation.paymaster;
                *inner
                    .reserved_pending_cost
                    .entry(paymaster)
                    .or_insert(U256::zero()) += reservation.reserved_cost;
                if reservation.payer_kind.is_pending_limited() {
                    let count = inner
                        .noncanonical_paymaster_pending
                        .entry(paymaster)
                        .or_insert(0);
                    *count = count.saturating_add(1);
                }
                inner.add_signer_dependencies(&reservation.signer_dependencies);
                inner.add_storage_dependencies(hash, &reservation.storage_dependencies);
                inner.frame_tx_paymaster.insert(hash, reservation);
            }
        }

        // Drop the write lock before notifying to avoid holding it while waking waiters
        drop(inner);
        // Bump `tx_seq` *after* releasing the write lock. The payload builder
        // snapshots `tx_seq` before reading the mempool; with this ordering,
        // any reader that observes the new tx is guaranteed to also observe a
        // bumped seq on its next load, so the builder never misses a tx it
        // already incorporated as "new since last build".
        self.tx_seq.fetch_add(1, Ordering::Release);
        self.tx_added.notify_waiters();
        if let Some(transaction) = announced {
            // An error only means nobody is subscribed.
            let _ = self.new_transactions.send((hash, transaction));
        }

        Ok(())
    }

    pub fn get_txs_for_broadcast(&self) -> Result<Vec<MempoolTransaction>, StoreError> {
        let inner = self.read()?;
        let txs = inner
            .transaction_pool
            .iter()
            .filter_map(|(hash, tx)| {
                if !inner.broadcast_pool.contains(hash) {
                    None
                } else {
                    Some(tx.clone())
                }
            })
            .collect::<Vec<_>>();
        Ok(txs)
    }

    /// Takes off the broadcast queue the transactions a broadcast pass sent, given as
    /// `(transaction hash, payload hash)` pairs. The queue is keyed by transaction
    /// hash, so an entry is taken off only while the pool still holds the variant the
    /// pass snapshotted: another variant with the same transaction hash, admitted
    /// while the pass was sending, stays queued and is announced by the next pass.
    pub fn remove_broadcasted_txs(&self, sent: &[(H256, H256)]) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        for (hash, payload_hash) in sent {
            if inner.holds_variant(hash, *payload_hash) {
                inner.broadcast_pool.remove(hash);
            }
        }
        Ok(())
    }

    /// `(sender, lowest pooled nonce)` for every sender with a tx in the pool.
    pub fn lowest_nonce_by_sender(&self) -> Result<Vec<(Address, u64)>, StoreError> {
        let inner = self.read()?;
        let mut lowest: Vec<(Address, u64)> = Vec::new();
        // `txs_by_sender_nonce` is ordered by `(sender, nonce)`, so a sender's
        // first entry holds its lowest nonce.
        for &(sender, nonce) in inner.txs_by_sender_nonce.keys() {
            if lowest.last().is_none_or(|&(last, _)| last != sender) {
                lowest.push((sender, nonce));
            }
        }
        Ok(lowest)
    }

    /// Removes every tx whose nonce is below its sender's `account_nonce`, all
    /// under a single write lock.
    pub fn remove_txs_below_nonce(
        &self,
        account_nonces: &[(Address, u64)],
    ) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        for &(sender, account_nonce) in account_nonces {
            let stale: Vec<H256> = inner
                .txs_by_sender_nonce
                .range((sender, 0)..(sender, account_nonce))
                .map(|(_, hash)| *hash)
                .collect();
            for hash in stale {
                inner.remove_transaction_with_lock(&hash)?;
            }
        }
        Ok(())
    }

    /// Removes every pooled transaction of `senders` other than a frame
    /// transaction, all under a single write lock. EIP-7851: the ECDSA key of an
    /// ECDSA-disabled account authorizes no transaction, while its frame
    /// transactions authenticate through the account's code.
    pub fn remove_ecdsa_signed_txs_of(&self, senders: &[Address]) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        for &sender in senders {
            let ecdsa_signed: Vec<H256> = inner
                .txs_by_sender_nonce
                .range((sender, 0)..=(sender, u64::MAX))
                .map(|(_, hash)| *hash)
                .filter(|hash| {
                    inner.transaction_pool.get(hash).is_some_and(|tx| {
                        !matches!(tx.transaction(), Transaction::FrameTransaction(_))
                    })
                })
                .collect();
            for hash in ecdsa_signed {
                inner.remove_transaction_with_lock(&hash)?;
            }
        }
        Ok(())
    }

    /// Moves a pending frame transaction's signer dependencies (EIP-8151) and
    /// storage dependencies (EIP-8141) to those its post-block revalidation
    /// observed, under one write lock. Returns `false` when the transaction must
    /// be evicted instead, because the new signer dependencies would take an
    /// address past its share; its old dependencies then stay recorded until the
    /// removal releases them. The revalidation evaluated the variant whose payload
    /// hash is `payload_hash`: a transaction no longer pooled, or replaced by another
    /// variant with the same transaction hash, is left as it is.
    pub fn update_frame_tx_dependencies(
        &self,
        hash: &H256,
        payload_hash: H256,
        signers: Vec<SignerDependency>,
        storage: Vec<StorageDependency>,
    ) -> Result<bool, StoreError> {
        let mut inner = self.write()?;
        if !inner.holds_variant(hash, payload_hash) {
            return Ok(true);
        }
        let Some(reservation) = inner.frame_tx_paymaster.get(hash) else {
            return Ok(true);
        };
        let old_signers = reservation.signer_dependencies.clone();
        let old_storage = reservation.storage_dependencies.clone();
        if old_signers != signers {
            if inner
                .check_signer_dependencies(&signers, &old_signers)
                .is_err()
            {
                return Ok(false);
            }
            inner.remove_signer_dependencies(&old_signers);
            inner.add_signer_dependencies(&signers);
        }
        if old_storage != storage {
            inner.remove_storage_dependencies(hash, &old_storage);
            inner.add_storage_dependencies(*hash, &storage);
        }
        if let Some(reservation) = inner.frame_tx_paymaster.get_mut(hash) {
            reservation.signer_dependencies = signers;
            reservation.storage_dependencies = storage;
        }
        Ok(true)
    }

    /// The signer dependencies (EIP-8151) recorded for the pending frame
    /// transaction `hash`, if it is pooled with a reservation.
    pub fn frame_tx_signer_dependencies(
        &self,
        hash: &H256,
    ) -> Result<Option<Vec<SignerDependency>>, StoreError> {
        Ok(self
            .read()?
            .frame_tx_paymaster
            .get(hash)
            .map(|reservation| reservation.signer_dependencies.clone()))
    }

    /// The storage dependencies (EIP-8141) recorded for the pending frame
    /// transaction `hash`, if it is pooled with a reservation.
    pub fn frame_tx_storage_dependencies(
        &self,
        hash: &H256,
    ) -> Result<Option<Vec<StorageDependency>>, StoreError> {
        Ok(self
            .read()?
            .frame_tx_paymaster
            .get(hash)
            .map(|reservation| reservation.storage_dependencies.clone()))
    }

    /// The pending frame transactions whose validation prefix read
    /// `dependency` (EIP-8141), in the order they were recorded.
    pub fn frame_txs_reading(
        &self,
        dependency: StorageDependency,
    ) -> Result<Vec<H256>, StoreError> {
        Ok(self
            .read()?
            .storage_dependents
            .get(&dependency)
            .cloned()
            .unwrap_or_default())
    }

    /// How many pending frame transactions depend on `signer`, an address their
    /// validation prefix recovers (EIP-8151).
    pub fn signer_pending_txs(&self, signer: Address) -> Result<usize, StoreError> {
        Ok(self
            .read()?
            .signer_pending_txs
            .get(&signer)
            .copied()
            .unwrap_or(0))
    }

    /// Add a blobs bundle to the pool by its blob transaction hash
    pub fn add_blobs_bundle(
        &self,
        tx_hash: H256,
        blobs_bundle: BlobsBundle,
    ) -> Result<(), StoreError> {
        self.write()?.insert_blob_bundle(tx_hash, blobs_bundle);
        Ok(())
    }

    /// Atomically caches a reconstructed full `BlobsBundle` back into the pool ONLY IF
    /// `tx_hash` is still present in `transaction_pool` and still holds a matching elided
    /// sidecar (same version and commitments, empty `blobs`).
    ///
    /// Prevents a background/unlocked KZG recovery from resurrecting an orphaned bundle
    /// after the transaction was concurrently evicted or replaced (which would otherwise
    /// corrupt `blob_tx_count()` / `regular_tx_count()` and leak versioned-hash entries).
    pub fn cache_reconstructed_bundle_if_present(
        &self,
        tx_hash: H256,
        reconstructed: BlobsBundle,
    ) -> Result<bool, StoreError> {
        let mut inner = self.write()?;
        if !inner.transaction_pool.contains_key(&tx_hash) {
            return Ok(false);
        }
        let matches_elided = inner.blobs_bundle_pool.get(&tx_hash).is_some_and(|cur| {
            cur.blobs.is_empty()
                && cur.version == reconstructed.version
                && cur.commitments == reconstructed.commitments
        });
        if !matches_elided {
            return Ok(false);
        }
        inner.insert_blob_bundle(tx_hash, reconstructed);
        Ok(true)
    }

    /// Remove a blobs bundle by its blob transaction hash, clearing both the
    /// bundle pool and the versioned-hash index. Used to roll back a bundle that
    /// was inserted just before a transaction insert that then failed, so the
    /// orphaned bundle isn't leaked.
    pub fn remove_blobs_bundle(&self, tx_hash: &H256) -> Result<(), StoreError> {
        self.write()?.remove_blob_bundle(tx_hash);
        Ok(())
    }

    /// Get a blobs bundle to the pool given its blob transaction hash
    pub fn get_blobs_bundle(&self, tx_hash: H256) -> Result<Option<BlobsBundle>, StoreError> {
        Ok(self.read()?.blobs_bundle_pool.get(&tx_hash).cloned())
    }

    /// Reads the announcement size, full-bundle status, and eth/72 cell availability mask
    /// for a pooled blob transaction under a single read lock without cloning the bundle.
    pub fn blob_announcement_info(
        &self,
        tx_hash: H256,
    ) -> Result<Option<BlobAnnouncementInfo>, StoreError> {
        let inner = self.read()?;
        let Some(bundle) = inner.blobs_bundle_pool.get(&tx_hash) else {
            return Ok(None);
        };
        let wrapper_version = (bundle.version != 0).then_some(bundle.version);
        let sidecar_fields_rlp_len =
            ethrex_common::types::wrapped_eip4844_sidecar_fields_rlp_len(wrapper_version, bundle);
        let is_full_bundle = bundle.blobs.len() == bundle.commitments.len();
        let available_cell_mask = if !bundle.blobs.is_empty() {
            u128::MAX
        } else {
            inner.cells.get(&tx_hash).map(|tc| tc.mask()).unwrap_or(0)
        };
        Ok(Some(BlobAnnouncementInfo {
            is_full_bundle,
            sidecar_fields_rlp_len,
            available_cell_mask,
        }))
    }

    /// Reconstruct a full BlobsBundle (with blobs) for an elided eth/72 tx.
    ///
    /// Returns `Ok(None)` when:
    /// - the tx has no stored bundle, or
    /// - fewer than 64 columns are held for any blob (insufficient data to recover).
    ///
    /// Security invariant: eth/72 elided bundles enter the pool without full KZG proof
    /// verification (`validate_elided` only checks structure; partial cell downloads only
    /// verify the downloaded subset of columns). Therefore:
    /// - On the Reed-Solomon recovery path (`!data_cols_present`), we use the freshly
    ///   recovered cell proofs returned by `recover_cells_and_kzg_proofs` rather than
    ///   the partially-unverified `elided.proofs`.
    /// - On BOTH paths we verify all `128 * blob_count` cell proofs against the
    ///   reconstructed blobs and stored commitments via `verify_kzg_proofs()` before
    ///   returning the bundle, failing closed on any proof or commitment mismatch.
    #[cfg(feature = "c-kzg")]
    #[allow(unknown_lints, clippy::large_unopt_stack_frames)]
    pub fn reconstruct_blobs_bundle(
        &self,
        tx_hash: H256,
    ) -> Result<Option<BlobsBundle>, StoreError> {
        use ethrex_crypto::kzg::{
            BYTES_PER_CELL as KZG_BYTES_PER_CELL, recover_cells_and_kzg_proofs,
        };

        // Isolated non-inlined helper so the temporary `Blob` move frame never
        // overlaps with `recover_cells_and_kzg_proofs` or `verify_kzg_proofs` stack frames.
        #[inline(never)]
        fn push_blob_from_data_cells(
            blobs: &mut Vec<Blob>,
            data_cells: &[[u8; KZG_BYTES_PER_CELL]],
        ) {
            let mut raw = vec![0u8; ethrex_common::types::BYTES_PER_BLOB];
            for (col, cell) in data_cells.iter().take(CELLS_PER_EXT_BLOB / 2).enumerate() {
                let dst = &mut raw[col * KZG_BYTES_PER_CELL..(col + 1) * KZG_BYTES_PER_CELL];
                dst.copy_from_slice(cell);
            }
            let boxed: Box<Blob> = raw
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!("BYTES_PER_BLOB length is fixed"));
            blobs.push(*boxed);
        }

        // Snapshot elided metadata and required cells under the read lock, then drop
        // the lock before running expensive KZG recovery and batch verification.
        enum RecoveryInput {
            DataCols(Vec<Vec<[u8; KZG_BYTES_PER_CELL]>>),
            Partial(Vec<(Vec<u64>, Vec<[u8; KZG_BYTES_PER_CELL]>)>),
        }

        let (elided, input) = {
            let inner = self.read()?;

            let elided = match inner.blobs_bundle_pool.get(&tx_hash) {
                Some(b) => b.clone(),
                None => return Ok(None),
            };

            let blob_count = elided.commitments.len();
            if blob_count == 0 {
                return Ok(None);
            }
            if elided.version != 1 {
                return Err(StoreError::Custom(format!(
                    "elided blobs bundle for tx {tx_hash} has unsupported version {}",
                    elided.version
                )));
            }

            let tx_cells = match inner.cells.get(&tx_hash) {
                Some(tc) => tc,
                None => return Ok(None),
            };

            let mask = tx_cells.mask();
            // Need at least 64 columns (any 64 suffice for Reed-Solomon recovery).
            if mask.count_ones() < 64 {
                return Ok(None);
            }

            // Data columns 0..63 carry the blob verbatim (see `cells_to_blob`); when
            // they are all held for every blob we concatenate directly, otherwise we
            // Reed-Solomon recover from any >=64 columns.
            let data_cols_mask = (1u128 << (CELLS_PER_EXT_BLOB / 2)) - 1;
            let data_cols_present = mask & data_cols_mask == data_cols_mask;

            let input = if data_cols_present {
                let mut per_blob_cells = Vec::with_capacity(blob_count);
                for blob_idx in 0..blob_count {
                    let mut data_cells = Vec::with_capacity(CELLS_PER_EXT_BLOB / 2);
                    for col in 0..CELLS_PER_EXT_BLOB / 2 {
                        let Some(cell) = tx_cells.cells.get(&(blob_idx * CELLS_PER_EXT_BLOB + col))
                        else {
                            return Ok(None);
                        };
                        data_cells.push(**cell);
                    }
                    per_blob_cells.push(data_cells);
                }
                RecoveryInput::DataCols(per_blob_cells)
            } else {
                let mut per_blob_partial = Vec::with_capacity(blob_count);
                for blob_idx in 0..blob_count {
                    let mut indices: Vec<u64> = Vec::with_capacity(mask.count_ones() as usize);
                    let mut cell_bytes: Vec<[u8; KZG_BYTES_PER_CELL]> =
                        Vec::with_capacity(mask.count_ones() as usize);
                    for col in 0..CELLS_PER_EXT_BLOB {
                        if (mask >> col) & 1 == 1
                            && let Some(cell) =
                                tx_cells.cells.get(&(blob_idx * CELLS_PER_EXT_BLOB + col))
                        {
                            indices.push(col as u64);
                            cell_bytes.push(**cell);
                        }
                    }
                    // If we can't get ≥64 cells for this specific blob, skip the tx.
                    if indices.len() < 64 {
                        return Ok(None);
                    }
                    per_blob_partial.push((indices, cell_bytes));
                }
                RecoveryInput::Partial(per_blob_partial)
            };

            (elided, input)
        };

        let blob_count = elided.commitments.len();
        let expected_proofs_len = blob_count.checked_mul(CELLS_PER_EXT_BLOB).ok_or_else(|| {
            StoreError::Custom(format!("blob proof count overflow for tx {tx_hash}"))
        })?;

        let (blobs, proofs) = match input {
            RecoveryInput::DataCols(per_blob_cells) => {
                if elided.proofs.len() != expected_proofs_len {
                    return Err(StoreError::Custom(format!(
                        "elided blobs bundle for tx {tx_hash} has {} proofs, expected {expected_proofs_len}",
                        elided.proofs.len()
                    )));
                }
                let mut blobs = Vec::with_capacity(blob_count);
                for cells in &per_blob_cells {
                    push_blob_from_data_cells(&mut blobs, cells);
                }
                (blobs, elided.proofs)
            }
            RecoveryInput::Partial(per_blob_partial) => {
                let mut blobs = Vec::with_capacity(blob_count);
                let mut recovered_all_proofs = Vec::with_capacity(expected_proofs_len);
                for (indices, cell_bytes) in per_blob_partial {
                    let (recovered_cells, recovered_proofs) =
                        recover_cells_and_kzg_proofs(&indices, &cell_bytes).map_err(|e| {
                            warn!("cell recovery failed for blob tx {tx_hash}: {e}");
                            StoreError::Custom(format!(
                                "cell recovery failed for tx {tx_hash}: {e}"
                            ))
                        })?;
                    if recovered_cells.len() != CELLS_PER_EXT_BLOB
                        || recovered_proofs.len() != CELLS_PER_EXT_BLOB
                    {
                        return Err(StoreError::Custom(format!(
                            "cell recovery returned unexpected lengths ({}, {}) for tx {tx_hash}",
                            recovered_cells.len(),
                            recovered_proofs.len()
                        )));
                    }
                    push_blob_from_data_cells(&mut blobs, &recovered_cells);
                    recovered_all_proofs.extend(recovered_proofs);
                }
                (blobs, recovered_all_proofs)
            }
        };

        let reconstructed = BlobsBundle {
            blobs,
            commitments: elided.commitments,
            proofs,
            version: elided.version,
        };

        // Fail closed unless EVERY cell proof across ALL 128 columns verifies
        // against the reconstructed blobs and stored commitments.
        reconstructed.verify_kzg_proofs().map_err(|e| {
            warn!("reconstructed blobs bundle failed KZG verification for tx {tx_hash}: {e}");
            StoreError::Custom(format!(
                "reconstructed blobs bundle failed KZG verification for tx {tx_hash}: {e}"
            ))
        })?;

        Ok(Some(reconstructed))
    }

    /// Reconstruct a full BlobsBundle for an elided eth/72 tx (no-c-kzg stub).
    #[cfg(not(feature = "c-kzg"))]
    pub fn reconstruct_blobs_bundle(
        &self,
        _tx_hash: H256,
    ) -> Result<Option<BlobsBundle>, StoreError> {
        Ok(None)
    }

    /// Remove a transaction from the pool
    pub fn remove_transaction(&self, hash: &H256) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        inner.remove_transaction_with_lock(hash)?;
        Ok(())
    }

    /// Removes the transaction `hash` only while the pool holds the variant whose
    /// payload hash is `payload_hash`, and returns whether it did. An eviction
    /// decided on a snapshot of one variant of an EIP-8141 frame transaction then
    /// never removes another variant with the same transaction hash that replaced it
    /// in the meantime. Removing the transactions of an included block keys by
    /// transaction hash instead (see [`Self::remove_included_transactions`]).
    pub fn remove_variant(&self, hash: &H256, payload_hash: H256) -> Result<bool, StoreError> {
        let mut inner = self.write()?;
        if !inner.holds_variant(hash, payload_hash) {
            return Ok(false);
        }
        inner.remove_transaction_with_lock(hash)?;
        Ok(true)
    }

    /// Removes the transactions of a new head block, given as `(transaction hash, payload
    /// hash)` pairs, by transaction hash, and notes them as included in `recently_included`
    /// by payload hash, all under a single mempool write lock. A pooled transaction removed
    /// this way may be another variant of the one the block holds, an EIP-8141 frame
    /// transaction with other proofs of the same length: its own payload hash is noted too,
    /// since peers announced it by that one and will not serve it any longer.
    pub fn remove_included_transactions(
        &self,
        included: Vec<(H256, H256)>,
    ) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        let now = Instant::now();
        inner
            .recently_included
            .retain(|_, noted| now.saturating_duration_since(*noted) < RECENTLY_INCLUDED_TTL);
        for (tx_hash, payload_hash) in included {
            if let Some(pooled) = inner.transaction_pool.get(&tx_hash) {
                let pooled_payload_hash = pooled.payload_hash();
                inner.recently_included.insert(pooled_payload_hash, now);
            }
            inner.remove_transaction_with_lock(&tx_hash)?;
            inner.recently_included.insert(payload_hash, now);
        }
        Ok(())
    }

    /// Applies the filter and returns a set of suitable transactions from the mempool.
    /// These transactions will be grouped by sender and sorted by nonce
    pub fn filter_transactions(
        &self,
        filter: &PendingTxFilter,
    ) -> Result<SeededHashMap<Address, Vec<MempoolTransaction>>, StoreError> {
        let filter_tx = |tx: &Transaction| -> bool {
            // Filter by blob-carrying: an EIP-4844 tx or a frame tx with blobs
            let is_blob_tx = tx.is_blob_carrying();
            if filter.only_plain_txs && is_blob_tx || filter.only_blob_txs && !is_blob_tx {
                return false;
            }

            // Filter by tip & base_fee
            if let Some(min_tip) = filter.min_tip.map(U256::from) {
                if tx
                    .effective_gas_tip(filter.base_fee)
                    .is_none_or(|tip| tip < min_tip)
                {
                    return false;
                }
            // This is a temporary fix to avoid invalid transactions to be included.
            // This should be removed once https://github.com/lambdaclass/ethrex/issues/680
            // is addressed.
            } else if tx.effective_gas_tip(filter.base_fee).is_none() {
                return false;
            }

            // Filter by blob gas fee
            if is_blob_tx && let Some(blob_fee) = filter.blob_fee {
                let covers_blob_fee = match tx {
                    // EIP-8141: one `max_fee` budget pays for the blob gas too, so it
                    // must cover the worst case at both base fees.
                    Transaction::FrameTransaction(frame_tx) => frame_tx
                        .fee_budget(
                            U256::from(filter.base_fee.unwrap_or_default()),
                            U256::from(blob_fee),
                        )
                        .is_some(),
                    _ => tx
                        .max_fee_per_blob_gas()
                        .is_some_and(|fee| fee >= blob_fee.into()),
                };
                if !covers_blob_fee {
                    return false;
                }
            }
            true
        };
        self.filter_transactions_with_filter_fn(&filter_tx)
    }

    /// Gets all the transactions in the mempool
    pub fn get_all_txs_by_sender(
        &self,
    ) -> Result<SeededHashMap<Address, Vec<MempoolTransaction>>, StoreError> {
        let mut txs_by_sender: SeededHashMap<Address, Vec<MempoolTransaction>> =
            SeededHashMap::with_capacity_and_hasher(128, Default::default());
        let tx_pool = &self.read()?.transaction_pool;

        for tx in tx_pool.values() {
            txs_by_sender
                .entry(tx.sender())
                .or_insert_with(|| Vec::with_capacity(1))
                .push(tx.clone())
        }

        txs_by_sender.iter_mut().for_each(|(_, txs)| txs.sort());
        Ok(txs_by_sender)
    }

    /// Applies the filter and returns a set of suitable transactions from the mempool.
    /// These transactions will be grouped by sender and sorted by nonce
    pub fn filter_transactions_with_filter_fn(
        &self,
        filter: &dyn Fn(&Transaction) -> bool,
    ) -> Result<SeededHashMap<Address, Vec<MempoolTransaction>>, StoreError> {
        let mut txs_by_sender: SeededHashMap<Address, Vec<MempoolTransaction>> =
            SeededHashMap::with_capacity_and_hasher(128, Default::default());
        let tx_pool = &self.read()?.transaction_pool;

        for tx in tx_pool.values() {
            if filter(tx) {
                txs_by_sender
                    .entry(tx.sender())
                    .or_insert_with(|| Vec::with_capacity(1))
                    .push(tx.clone())
            }
        }

        txs_by_sender.iter_mut().for_each(|(_, txs)| txs.sort());
        Ok(txs_by_sender)
    }

    /// Filters hashes to those not already in the mempool or in-flight, and
    /// atomically marks the returned hashes as in-flight under a single write
    /// lock so that concurrent peer handlers cannot request the same hashes.
    ///
    /// For hashes that get filtered out *because they're already in-flight
    /// from another peer*, records `announcer` as a fallback so the request
    /// can be retried against this peer if the original responder fails. New
    /// hashes that the caller is about to request do not need an alternates
    /// entry yet: the caller is the primary, and one will be created only if
    /// some other peer later announces the same hash while it's in-flight.
    /// Reserve hashes the caller wants to request, returning only those that are
    /// neither already in-flight nor already in the pool. Any hash filtered out
    /// because it's in-flight from another peer is registered with the caller's
    /// own (type, size) metadata as an alternate, so a later retry can validate
    /// the response against this announcer's announcement.
    ///
    /// Each reservation and each alternate registration is charged to
    /// `announcer`; once it holds `MAX_ANNOUNCED_HASHES_PER_PEER`, the rest of
    /// the announcement is dropped. Hashes already in the pool cost nothing.
    ///
    /// `hashes`, `types`, and `sizes` must be the same length (one entry per
    /// announced hash).
    pub fn reserve_unknown_hashes(
        &self,
        hashes: &[H256],
        types: &[u8],
        sizes: &[usize],
        announcer: H256,
    ) -> Result<Vec<H256>, StoreError> {
        debug_assert_eq!(hashes.len(), types.len());
        debug_assert_eq!(hashes.len(), sizes.len());

        let mut guard = self.write()?;
        let inner = &mut *guard;
        let mut room = MAX_ANNOUNCED_HASHES_PER_PEER.saturating_sub(
            inner
                .announced_per_peer
                .get(&announcer)
                .copied()
                .unwrap_or(0),
        );

        // `seen` dedups within this announcement: a duplicated hash (e.g. `[h, h]`) would
        // otherwise be requested twice — an honest responder then echoes the tx twice, which the
        // response-side duplicate guard (`PooledTransactions::validate_requested`) would wrongly
        // treat as a fault.
        let mut seen = SeededHashSet::default();
        let mut unknown = Vec::new();
        let now = Instant::now();
        for (i, hash) in hashes.iter().enumerate() {
            // Announced hashes are payload hashes: a pooled variant that shares only its
            // transaction hash with an announced one does not make that one known.
            if !seen.insert(*hash) || inner.by_payload_hash.contains_key(hash) {
                continue;
            }
            // Already requested from this announcer: it cannot also be its own fallback.
            if inner.in_flight_txs.get(hash) == Some(&announcer) {
                continue;
            }
            // Already a fallback for this hash: only refresh the entry.
            if inner.in_flight_txs.contains_key(hash)
                && let Some((alternates, last_seen)) = inner.alternates.get_mut(hash)
                && alternates.iter().any(|a| a.peer_id == announcer)
            {
                *last_seen = now;
                continue;
            }
            if room == 0 {
                debug!(
                    peer = %format!("{announcer:#x}"),
                    unprocessed = hashes.len() - i,
                    "Peer reached its announced-hash budget, ignoring the rest of its announcement"
                );
                break;
            }
            room -= 1;
            charge_announcer(&mut inner.announced_per_peer, announcer);
            if !inner.in_flight_txs.contains_key(hash) {
                inner.in_flight_txs.insert(*hash, announcer);
                unknown.push(*hash);
                continue;
            }
            // In flight from someone else: register this announcer as a fallback.
            let (alternates, last_seen) = inner
                .alternates
                .entry(*hash)
                .or_insert_with(|| (VecDeque::new(), now));
            *last_seen = now;
            if alternates.len() >= MAX_ALTERNATES_PER_HASH
                && let Some(evicted) = alternates.pop_front()
            {
                release_announcer(&mut inner.announced_per_peer, evicted.peer_id);
            }
            alternates.push_back(Alternate {
                peer_id: announcer,
                tx_type: types[i],
                tx_size: sizes[i],
            });
        }

        Ok(unknown)
    }

    /// Removes transaction hashes from the in-flight set, typically called
    /// when the GetPooledTransactions response arrives (or the connection drops).
    pub fn clear_in_flight_txs(&self, hashes: &[H256]) -> Result<(), StoreError> {
        let mut guard = self.write()?;
        let inner = &mut *guard;
        for hash in hashes {
            if let Some(peer) = inner.in_flight_txs.remove(hash) {
                release_announcer(&mut inner.announced_per_peer, peer);
            }
        }
        Ok(())
    }

    /// Forgets the alternate announcers of transactions a peer has delivered,
    /// whether or not the pool kept them. They exist to retry a request that
    /// fails, and a delivered transaction is not requested again unless it is
    /// announced again, so keeping them only holds the announcers' budgets.
    pub fn forget_alternates(&self, hashes: &[H256]) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        for hash in hashes {
            inner.remove_alternates(hash);
        }
        Ok(())
    }

    /// Pops the next alternate announcer for the given hash, if any. Returns
    /// `Ok(None)` when no alternates remain. The caller uses the popped
    /// `Alternate` to look up the peer connection and build a retry request
    /// against that peer's own announcement metadata.
    pub fn pop_alternate(&self, hash: H256) -> Result<Option<Alternate>, StoreError> {
        let mut guard = self.write()?;
        let inner = &mut *guard;
        let Some((alternates, _)) = inner.alternates.get_mut(&hash) else {
            return Ok(None);
        };
        let popped = alternates.pop_front();
        if alternates.is_empty() {
            inner.alternates.remove(&hash);
        }
        if let Some(alternate) = &popped {
            release_announcer(&mut inner.announced_per_peer, alternate.peer_id);
        }
        Ok(popped)
    }

    /// Drop alternates entries that haven't been touched in the last `ttl`.
    /// Called periodically to bound the size of the alternates map when
    /// announced txs never make it into the pool.
    pub fn prune_alternates(&self, ttl: Duration) -> Result<(), StoreError> {
        let mut guard = self.write()?;
        let MempoolInner {
            alternates,
            announced_per_peer,
            ..
        } = &mut *guard;
        let now = Instant::now();
        alternates.retain(|_, (entries, last_seen)| {
            let keep = now.saturating_duration_since(*last_seen) < ttl;
            if !keep {
                for alternate in entries.iter() {
                    release_announcer(announced_per_peer, alternate.peer_id);
                }
            }
            keep
        });
        Ok(())
    }

    /// Drops `peer` as a fallback announcer and as a blob provider everywhere, releasing what
    /// it was charged for both. Called when its session ends: a disconnected peer can serve
    /// neither a retry nor cells. Hashes reserved to be requested from it are released by the
    /// session itself as it clears its requests.
    pub fn forget_peer_announcements(&self, peer: H256) -> Result<(), StoreError> {
        let mut guard = self.write()?;
        // A peer charged for nothing has nothing recorded: skip the walk over every entry.
        if !guard.announced_per_peer.contains_key(&peer) {
            return Ok(());
        }
        let MempoolInner {
            alternates,
            provider_announcers,
            announced_per_peer,
            ..
        } = &mut *guard;
        alternates.retain(|_, (entries, _)| {
            entries.retain(|alternate| {
                let keep = alternate.peer_id != peer;
                if !keep {
                    release_announcer(announced_per_peer, peer);
                }
                keep
            });
            !entries.is_empty()
        });
        provider_announcers.retain(|_, announcers| {
            if announcers.remove(&peer) {
                release_announcer(announced_per_peer, peer);
            }
            !announcers.is_empty()
        });
        Ok(())
    }

    /// Notes `hashes`, the payload hashes of the transactions of a new head block, as
    /// included, and forgets those noted more than `RECENTLY_INCLUDED_TTL` ago.
    pub fn note_included_txs(
        &self,
        hashes: impl IntoIterator<Item = H256>,
    ) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        let now = Instant::now();
        inner
            .recently_included
            .retain(|_, noted| now.saturating_duration_since(*noted) < RECENTLY_INCLUDED_TTL);
        inner
            .recently_included
            .extend(hashes.into_iter().map(|hash| (hash, now)));
        Ok(())
    }

    /// The payload hashes of `hashes` no longer wanted from peers, in their order: those of
    /// pooled transactions and those a recent head block included (see `note_included_txs`).
    pub fn settled_txs(&self, hashes: &[H256]) -> Result<Vec<H256>, StoreError> {
        let inner = self.read()?;
        Ok(hashes
            .iter()
            .filter(|hash| {
                inner.by_payload_hash.contains_key(*hash)
                    || inner.recently_included.contains_key(*hash)
            })
            .copied()
            .collect())
    }

    /// How many announced hashes the mempool currently tracks for `peer`,
    /// out of `MAX_ANNOUNCED_HASHES_PER_PEER`.
    pub fn announced_hashes_tracked_for(&self, peer: H256) -> Result<usize, StoreError> {
        Ok(self
            .read()?
            .announced_per_peer
            .get(&peer)
            .copied()
            .unwrap_or(0))
    }

    pub fn get_transaction_by_hash(
        &self,
        transaction_hash: H256,
    ) -> Result<Option<Transaction>, StoreError> {
        let tx = self
            .read()?
            .transaction_pool
            .get(&transaction_hash)
            .map(|e| e.transaction().clone());

        Ok(tx)
    }

    /// Look up a broadcast-eligible P2P transaction by its payload hash (see
    /// [`Transaction::payload_hash`]), the hash peers request it by, under a single read
    /// lock. A pooled EIP-8141 frame transaction is never served for another variant's
    /// payload hash, even one that shares its transaction hash.
    ///
    /// Returns `Ok(None)` when no pooled transaction has that payload hash, or it is
    /// private (`--mempool.private`), privileged, or a blob transaction missing its
    /// sidecar bundle. Avoids repeated lock acquisitions and heap error formatting on
    /// normal misses.
    pub fn get_p2p_transaction_by_hash(
        &self,
        payload_hash: H256,
    ) -> Result<Option<P2PTransaction>, StoreError> {
        let inner = self.read()?;
        let Some(&hash) = inner.by_payload_hash.get(&payload_hash) else {
            return Ok(None);
        };
        if inner.private_pool.contains(&hash) {
            return Ok(None);
        }
        let Some(entry) = inner.transaction_pool.get(&hash) else {
            return Ok(None);
        };
        let tx = match entry.transaction() {
            Transaction::LegacyTransaction(itx) => P2PTransaction::LegacyTransaction(itx.clone()),
            Transaction::EIP2930Transaction(itx) => P2PTransaction::EIP2930Transaction(itx.clone()),
            Transaction::EIP1559Transaction(itx) => P2PTransaction::EIP1559Transaction(itx.clone()),
            // A blob-carrying tx travels with its sidecar, an EIP-4844 tx and an
            // EIP-8141 frame tx with blobs alike.
            tx if tx.is_blob_carrying() => {
                let Some(bundle) = inner.blobs_bundle_pool.get(&hash) else {
                    return Ok(None);
                };
                let Some(p2p_tx) = P2PTransaction::with_blobs_bundle(tx.clone(), bundle.clone())
                else {
                    return Ok(None);
                };
                p2p_tx
            }
            Transaction::EIP7702Transaction(itx) => P2PTransaction::EIP7702Transaction(itx.clone()),
            // Exclude privileged transactions as they are only created by the lead sequencer.
            Transaction::PrivilegedL2Transaction(_) => return Ok(None),
            Transaction::FeeTokenTransaction(itx) => {
                P2PTransaction::FeeTokenTransaction(itx.clone())
            }
            Transaction::FrameTransaction(itx) => P2PTransaction::FrameTransaction(itx.clone()),
            // Blob-carrying, so taken by the arm above.
            Transaction::EIP4844Transaction(_) => return Ok(None),
        };
        Ok(Some(tx))
    }

    pub fn get_nonce(&self, address: &Address) -> Result<Option<u64>, MempoolError> {
        Ok(self
            .read()?
            .txs_by_sender_nonce
            .range((*address, 0)..=(*address, u64::MAX))
            .last()
            .map(|((_address, nonce), _hash)| nonce + 1))
    }

    /// Returns the sum of `cost_without_base_fee()` for every pending
    /// transaction from `sender` currently in the pool, optionally excluding
    /// `exclude` (used by the cumulative-balance admission gate to drop the
    /// cost of a tx that's about to be replaced at the same nonce).
    ///
    /// Used at mempool admission to gate a sender's cumulative pending cost
    /// against their on-chain balance: without this check, a sender at the
    /// per-sender slot cap can have most of their pending txs be
    /// guaranteed-fail at execution time and waste pool space.
    ///
    /// Fails closed on any inconsistency: if `txs_by_sender_nonce` references
    /// a hash missing from `transaction_pool`, or if any included tx's cost
    /// can't be computed, the function returns an error rather than silently
    /// undercounting (which would let a malformed or invariant-violating tx
    /// bypass the cumulative check).
    pub fn sum_cost_for_sender(
        &self,
        sender: Address,
        account_nonce: u64,
        exclude: Option<H256>,
    ) -> Result<U256, MempoolError> {
        // Start at `account_nonce`, not 0, so obsoleted txs (nonce below the
        // sender's on-chain nonce — already executed but not yet pruned from the
        // pool) don't count toward the sender's required balance.
        self.read()?
            .sum_cost_for_sender_inner(sender, account_nonce, exclude)
    }

    pub fn get_mempool_size(&self) -> Result<(u64, u64), MempoolError> {
        let txs_size = {
            let pool_lock = &self.read()?.transaction_pool;
            pool_lock.len()
        };
        let blobs_size = {
            let pool_lock = &self.read()?.blobs_bundle_pool;
            pool_lock.len()
        };

        Ok((txs_size as u64, blobs_size as u64))
    }

    /// Returns the current occupancy of the transaction pool as an integer
    /// percentage of its configured maximum size, in the range `[0, 100]`.
    ///
    /// Returns `0` when the pool has unlimited capacity (`max_mempool_size == 0`)
    /// to avoid a division by zero and to signal that pressure-gated admission
    /// rules should treat the pool as empty in that configuration.
    ///
    /// The computation uses integer arithmetic (`len * 100 / max`) so threshold
    /// boundary comparisons are deterministic — float rounding from a prior
    /// `f64`-based implementation could misclassify near-boundary cases.
    pub fn occupancy_pct(&self) -> Result<u8, MempoolError> {
        Ok(self.read()?.occupancy_pct_inner())
    }

    /// Returns all transactions currently in the pool
    pub fn content(&self) -> Result<Vec<Transaction>, MempoolError> {
        let pooled_transactions = &self.read()?.transaction_pool;
        Ok(pooled_transactions
            .values()
            .map(MempoolTransaction::transaction)
            .cloned()
            .collect())
    }

    /// Returns all blobs bundles currently in the pool
    pub fn get_blobs_bundle_pool(&self) -> Result<Vec<BlobsBundle>, MempoolError> {
        let blobs_bundle_pool = &self.read()?.blobs_bundle_pool;
        Ok(blobs_bundle_pool.values().cloned().collect())
    }

    /// Invokes `f` with borrowed blob tuples for `versioned_hashes` under a single read lock,
    /// avoiding copying 128 KiB blobs and proof vectors when callers serialize directly.
    ///
    /// Each tuple comes from a transaction that holds the full blob, with whichever proofs its
    /// sidecar carries; see [`Self::with_blobs_data_by_versioned_hashes_and_proofs`] to ask for
    /// one proof format.
    pub fn with_blobs_data_by_versioned_hashes<T, F>(
        &self,
        versioned_hashes: &[H256],
        f: F,
    ) -> Result<T, MempoolError>
    where
        F: FnOnce(&[Option<(&Blob, &Commitment, &[Proof])>]) -> T,
    {
        self.with_blobs_data_inner(versioned_hashes, None, f)
    }

    /// Like [`Self::with_blobs_data_by_versioned_hashes`], taking each tuple from a transaction
    /// whose sidecar carries `proofs`. A blob no such transaction holds in full is `None`.
    pub fn with_blobs_data_by_versioned_hashes_and_proofs<T, F>(
        &self,
        versioned_hashes: &[H256],
        proofs: BlobProofKind,
        f: F,
    ) -> Result<T, MempoolError>
    where
        F: FnOnce(&[Option<(&Blob, &Commitment, &[Proof])>]) -> T,
    {
        self.with_blobs_data_inner(versioned_hashes, Some(proofs), f)
    }

    fn with_blobs_data_inner<T, F>(
        &self,
        versioned_hashes: &[H256],
        proofs: Option<BlobProofKind>,
        f: F,
    ) -> Result<T, MempoolError>
    where
        F: FnOnce(&[Option<(&Blob, &Commitment, &[Proof])>]) -> T,
    {
        let mempool = self.read()?;
        let mut refs = Vec::with_capacity(versioned_hashes.len());
        for vh in versioned_hashes {
            let entry = mempool
                .blob_holder(vh, |_, bundle, index| {
                    proofs.is_none_or(|proofs| proofs.carried_by(bundle))
                        && bundle.get_blob_tuple_ref_by_index(index).is_some()
                })
                .and_then(|(tx_hash, index)| {
                    mempool
                        .blobs_bundle_pool
                        .get(&tx_hash)?
                        .get_blob_tuple_ref_by_index(index)
                });
            refs.push(entry);
        }
        Ok(f(&refs))
    }

    /// Returns blobs data (blob, commitment, proof) associated with the versioned hashes
    pub fn get_blobs_data_by_versioned_hashes(
        &self,
        versioned_hashes: &[H256],
    ) -> Result<Vec<Option<BlobTuple>>, MempoolError> {
        self.with_blobs_data_by_versioned_hashes(versioned_hashes, owned_blob_tuples)
    }

    /// Like [`Self::get_blobs_data_by_versioned_hashes`], taking each blob from a transaction
    /// whose sidecar carries `proofs`.
    pub fn get_blobs_data_by_versioned_hashes_and_proofs(
        &self,
        versioned_hashes: &[H256],
        proofs: BlobProofKind,
    ) -> Result<Vec<Option<BlobTuple>>, MempoolError> {
        self.with_blobs_data_by_versioned_hashes_and_proofs(
            versioned_hashes,
            proofs,
            owned_blob_tuples,
        )
    }

    /// Return a cell for a specific `(tx_hash, blob_idx, column)` triple, or `None`
    /// if not available locally.
    pub fn get_cell(
        &self,
        tx_hash: H256,
        blob_idx: usize,
        col: usize,
    ) -> Option<Box<[u8; BYTES_PER_CELL]>> {
        let Ok(inner) = self.read() else {
            return None;
        };
        inner
            .cells
            .get(&tx_hash)
            .and_then(|tc| tc.cells.get(&(blob_idx * CELLS_PER_EXT_BLOB + col)))
            .cloned()
    }

    /// Look up the `(tx_hash, blob_index)` pair for a versioned blob hash.
    ///
    /// Returns `Ok(None)` when the versioned hash is not present in the pool.
    /// The blob index is the position of the commitment inside its transaction's
    /// sidecar (0-based), matching `BlobsBundle.blobs[blob_idx]`.
    pub fn get_tx_and_blob_idx_by_versioned_hash(
        &self,
        versioned_hash: H256,
    ) -> Result<Option<(H256, usize)>, StoreError> {
        let inner = self.read()?;
        // Prefer a transaction that can serve every cell of the blob: a cell-proof sidecar with
        // the full blob, then one with cells sampled from peers, then any holder.
        let full = inner.blob_holder(&versioned_hash, |_, bundle, index| {
            bundle.version != 0 && bundle.blobs.get(index).is_some()
        });
        Ok(full
            .or_else(|| {
                inner.blob_holder(&versioned_hash, |tx_hash, bundle, index| {
                    bundle.version != 0
                        && inner.cells.get(tx_hash).is_some_and(|tx_cells| {
                            (0..CELLS_PER_EXT_BLOB).any(|column| {
                                tx_cells
                                    .cells
                                    .contains_key(&(index * CELLS_PER_EXT_BLOB + column))
                            })
                        })
                })
            })
            .or_else(|| inner.blob_holder(&versioned_hash, |_, _, _| true)))
    }

    /// Returns the status of the mempool, which is the number of transactions currently in
    /// the pool. Until we add "queue" transactions.
    pub fn status(&self) -> Result<u64, MempoolError> {
        let pool_lock = &self.read()?.transaction_pool;

        Ok(pool_lock.len() as u64)
    }

    pub fn contains_sender_nonce(
        &self,
        sender: Address,
        nonce: u64,
        received_hash: H256,
    ) -> Result<Option<MempoolTransaction>, MempoolError> {
        let inner = self.read()?;
        let Some(&hash) = inner.txs_by_sender_nonce.get(&(sender, nonce)) else {
            return Ok(None);
        };
        if hash == received_hash {
            return Ok(None);
        }

        Ok(inner.transaction_pool.get(&hash).cloned())
    }

    /// Whether the pool holds a validated transaction with transaction hash `tx_hash`:
    /// what JSON-RPC, block inclusion and the duplicate check of EIP-8141 acceptance
    /// (step 2) ask. Peers deciding whether to request, validate or relay a transaction
    /// ask [`Self::contains_p2p_tx`] instead.
    pub fn contains_tx(&self, tx_hash: H256) -> Result<bool, MempoolError> {
        let contains = self.read()?.transaction_pool.contains_key(&tx_hash);
        Ok(contains)
    }

    /// Whether the pool holds the transaction whose payload hash is `payload_hash` (see
    /// [`Transaction::payload_hash`]): what the network asks before requesting,
    /// validating or relaying a transaction. A pooled EIP-8141 frame transaction does not
    /// answer for another variant that shares only its transaction hash.
    pub fn contains_p2p_tx(&self, payload_hash: H256) -> Result<bool, MempoolError> {
        let contains = self.read()?.by_payload_hash.contains_key(&payload_hash);
        Ok(contains)
    }

    // ── EIP-8070 / PeerDAS accessors ─────────────────────────────────

    /// Set the custody column bitmask for this node. Bumps the custody
    /// generation when the value actually changes so the p2p sweep re-samples
    /// pending blob txs for the new columns.
    pub fn set_custody_columns(&self, mask: u128) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        if inner.custody_columns != mask {
            inner.custody_columns = mask;
            drop(inner);
            self.custody_generation.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Get the custody column bitmask for this node.
    pub fn get_custody_columns(&self) -> Result<u128, StoreError> {
        Ok(self.read()?.custody_columns)
    }

    /// Current custody generation (bumped on each custody-set change). Lock-free.
    pub fn custody_generation(&self) -> u64 {
        self.custody_generation.load(Ordering::Relaxed)
    }

    /// For every pending EIP-4844 blob tx, the columns we want but do NOT yet hold
    /// cells for. Used by the p2p sweep to fill the gap after a custody expansion or
    /// after eager mode latched on. Only returns entries with a non-empty mask. An
    /// EIP-8141 frame tx with blobs is held whole, so it has no cells to fetch.
    ///
    /// An eager provider wants every column, since it must hold complete blob data
    /// for any tx it may include in a payload (EIP-8070, "Execution clients ::
    /// Local block builders"). Otherwise the custody set is the target.
    pub fn blob_txs_missing_cells(&self) -> Result<Vec<(H256, u128)>, StoreError> {
        let inner = self.read()?;
        let wanted = if self.is_eager_provider() {
            u128::MAX
        } else {
            inner.custody_columns
        };
        if wanted == 0 {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for tx_hash in inner.blobs_bundle_pool.keys() {
            if !inner.has_separate_cells(tx_hash) {
                continue;
            }
            let have = inner.cells.get(tx_hash).map(|tc| tc.mask()).unwrap_or(0);
            let missing = wanted & !have;
            if missing != 0 {
                out.push((*tx_hash, missing));
            }
        }
        Ok(out)
    }

    /// Record that `peer_id` has announced `tx_hash` via NewPooledTransactionHashes72.
    /// Returns the number of distinct announcers seen so far for this hash.
    ///
    /// The record is charged to `peer_id`'s announced-hash budget until the tx
    /// leaves the pool or `prune_cells` drops it; a peer with no budget left is
    /// not recorded.
    pub fn record_provider_announcement(
        &self,
        tx_hash: H256,
        peer_id: H256,
    ) -> Result<usize, StoreError> {
        let mut guard = self.write()?;
        let inner = &mut *guard;
        let held = inner.announced_per_peer.get(&peer_id).copied().unwrap_or(0);
        let recorded = inner
            .provider_announcers
            .get(&tx_hash)
            .is_some_and(|announcers| announcers.contains(&peer_id));
        if !recorded && held < MAX_ANNOUNCED_HASHES_PER_PEER {
            inner
                .provider_announcers
                .entry(tx_hash)
                .or_default()
                .insert(peer_id);
            charge_announcer(&mut inner.announced_per_peer, peer_id);
        }
        Ok(inner
            .provider_announcers
            .get(&tx_hash)
            .map_or(0, |announcers| announcers.len()))
    }

    /// Record the cell mask advertised by a peer in a NewPooledTransactionHashes72 message.
    pub fn record_peer_cell_availability(
        &self,
        peer_id: H256,
        mask: u128,
    ) -> Result<(), StoreError> {
        self.write()?.peer_cell_availability.insert(peer_id, mask);
        Ok(())
    }

    /// Store verified cells for a blob transaction.
    ///
    /// `blob_count` is the number of blobs in the tx (sidecar commitment count).
    /// `cells` is a list of `(blob_index, column_index, cell_bytes)` triples; the
    /// caller MUST have verified them against the sidecar proofs first.
    pub fn store_cells(
        &self,
        tx_hash: H256,
        blob_count: usize,
        cells: Vec<(usize, usize, Box<[u8; BYTES_PER_CELL]>)>,
    ) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        let entry = inner.cells.entry(tx_hash).or_default();
        entry.blob_count = entry.blob_count.max(blob_count);
        for (blob_idx, col, cell_bytes) in cells {
            if col < CELLS_PER_EXT_BLOB {
                entry
                    .cells
                    .entry(blob_idx * CELLS_PER_EXT_BLOB + col)
                    .or_insert(cell_bytes);
            }
        }
        Ok(())
    }

    /// Store verified cells only if the corresponding blobs bundle is still present in
    /// the mempool under the same write lock, preventing an offloaded cell-verification
    /// task from recreating orphaned cell entries after the transaction was evicted.
    pub fn store_cells_if_bundle_present(
        &self,
        tx_hash: H256,
        blob_count: usize,
        cells: Vec<(usize, usize, Box<[u8; BYTES_PER_CELL]>)>,
    ) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        if !inner.blobs_bundle_pool.contains_key(&tx_hash) {
            return Ok(());
        }
        let entry = inner.cells.entry(tx_hash).or_default();
        entry.blob_count = entry.blob_count.max(blob_count);
        for (blob_idx, col, cell_bytes) in cells {
            if col < CELLS_PER_EXT_BLOB {
                entry
                    .cells
                    .entry(blob_idx * CELLS_PER_EXT_BLOB + col)
                    .or_insert(cell_bytes);
            }
        }
        Ok(())
    }

    /// Return the bitmask of columns for which we have verified cells for `tx_hash`.
    pub fn get_cells_mask(&self, tx_hash: H256) -> Result<u128, StoreError> {
        Ok(self
            .read()?
            .cells
            .get(&tx_hash)
            .map(|tc| tc.mask())
            .unwrap_or(0))
    }

    /// Whether `tx_hash` is a pooled EIP-4844 transaction, the one type whose blob
    /// cells eth/72 serves apart from its body (EIP-8070); `GetCells` serves no
    /// other's.
    pub fn has_separate_cells(&self, tx_hash: H256) -> Result<bool, StoreError> {
        Ok(self.read()?.has_separate_cells(&tx_hash))
    }

    /// Return the set of columns available for `tx_hash` when building outbound
    /// announcements or serving GetCells requests.
    ///
    /// Returns `u128::MAX` when the stored `BlobsBundle` for this hash contains
    /// non-empty blobs (full payload — all 128 columns are derivable on demand).
    /// Otherwise returns the columns for which verified cells are already held
    /// (`TxCells::mask()`). Returns `0` when the hash is unknown.
    ///
    /// This is used by D2 (outbound cell_mask = real availability) and
    /// GetCells::handle (serve cells from full bundle when TxCells absent).
    pub fn available_cell_mask(&self, tx_hash: H256) -> u128 {
        let Ok(inner) = self.read() else {
            return 0;
        };
        // Full payload: all 128 columns are derivable via cells_for_columns.
        if inner
            .blobs_bundle_pool
            .get(&tx_hash)
            .is_some_and(|b| !b.blobs.is_empty())
        {
            return u128::MAX;
        }
        // Sampled cells only.
        inner.cells.get(&tx_hash).map(|tc| tc.mask()).unwrap_or(0)
    }

    /// Known blob count for `tx_hash`, checking stored blobs, sidecar commitments (including
    /// eth/72 elided bundles whose cells have not been fetched yet), and sampled cell metadata.
    /// Returns `0` when the hash is unknown to the mempool.
    pub fn blob_count(&self, tx_hash: H256) -> usize {
        let Ok(inner) = self.read() else {
            return 0;
        };
        if let Some(bundle) = inner.blobs_bundle_pool.get(&tx_hash) {
            let count = bundle.blobs.len().max(bundle.commitments.len());
            if count > 0 {
                return count;
            }
        }
        inner
            .cells
            .get(&tx_hash)
            .map(|tc| tc.blob_count)
            .unwrap_or(0)
    }

    /// Number of blobs behind [`Self::available_cell_mask`] for `tx_hash`: the
    /// stored bundle's blob count when the full payload is held, otherwise the
    /// blob count recorded with the sampled cells. `0` when the hash is unknown.
    ///
    /// Lets a `GetCells` responder size its reply (`blob count * served
    /// columns`) from bookkeeping alone, before any cell is expanded.
    pub fn servable_blob_count(&self, tx_hash: H256) -> usize {
        let Ok(inner) = self.read() else {
            return 0;
        };
        if let Some(bundle) = inner.blobs_bundle_pool.get(&tx_hash)
            && !bundle.blobs.is_empty()
        {
            return bundle.blobs.len();
        }
        inner
            .cells
            .get(&tx_hash)
            .map(|tc| tc.blob_count)
            .unwrap_or(0)
    }

    /// Return the bitmask of custody columns for which we are still missing cells.
    pub fn missing_custody_columns(&self, tx_hash: H256) -> Result<u128, StoreError> {
        let inner = self.read()?;
        let custody = inner.custody_columns;
        let have = inner.cells.get(&tx_hash).map(|tc| tc.mask()).unwrap_or(0);
        Ok(custody & !have)
    }

    /// Drop cells entries whose tx is no longer in the pool.
    pub fn prune_cells(&self) -> Result<(), StoreError> {
        let mut inner = self.write()?;
        let MempoolInner {
            cells,
            provider_announcers,
            announced_per_peer,
            transaction_pool,
            ..
        } = &mut *inner;
        cells.retain(|hash, _| transaction_pool.contains_key(hash));
        // Announcer tracking follows the same lifetime as the cells: without this
        // the map keeps a key (and a per-peer set) for every blob tx that ever
        // passed through the pool.
        provider_announcers.retain(|hash, announcers| {
            let keep = transaction_pool.contains_key(hash);
            if !keep {
                for peer in announcers.iter() {
                    release_announcer(announced_per_peer, *peer);
                }
            }
            keep
        });
        Ok(())
    }

    /// Number of distinct peers that have announced provider availability for `tx_hash`.
    pub fn provider_announcer_count(&self, tx_hash: H256) -> Result<usize, StoreError> {
        Ok(self
            .read()?
            .provider_announcers
            .get(&tx_hash)
            .map(|s| s.len())
            .unwrap_or(0))
    }

    /// Forget a peer's last-advertised cell availability (called on disconnect).
    pub fn clear_peer_cell_availability(&self, peer_id: H256) -> Result<(), StoreError> {
        self.write()?.peer_cell_availability.remove(&peer_id);
        Ok(())
    }

    /// Return the cell availability mask last advertised by `peer_id`, if any.
    pub fn peer_cell_mask(&self, peer_id: H256) -> Result<Option<u128>, StoreError> {
        Ok(self.read()?.peer_cell_availability.get(&peer_id).copied())
    }

    /// Retrieve cells for `tx_hash` matching `column_mask`, packed index-major:
    /// `[colA_blob0, colA_blob1, ..., colB_blob0, ...]` over the columns we hold
    /// within `column_mask` (ascending). Used to build a `Cells` response; this is
    /// the wire order devp2p `caps/eth.md` mandates for eth/72 `Cells` ("cells are
    /// listed by ascending index, and for each index in the order in which the
    /// blobs appear in the transaction").
    pub fn get_tx_cells_for_mask(
        &self,
        tx_hash: H256,
        column_mask: u128,
    ) -> Vec<[u8; BYTES_PER_CELL]> {
        let Ok(inner) = self.read() else {
            return Vec::new();
        };
        let Some(tc) = inner.cells.get(&tx_hash) else {
            return Vec::new();
        };
        let have = tc.mask() & column_mask;
        let mut result = Vec::with_capacity((have.count_ones() as usize) * tc.blob_count);
        for col in 0..CELLS_PER_EXT_BLOB {
            if (have >> col) & 1 != 1 {
                continue;
            }
            for blob_idx in 0..tc.blob_count {
                if let Some(cell) = tc.cells.get(&(blob_idx * CELLS_PER_EXT_BLOB + col)) {
                    result.push(**cell);
                }
            }
        }
        result
    }

    /// Returns `true` if the transaction was admitted with `--mempool.private`
    /// set (via [`Self::add_transaction_no_broadcast`]). Callers on the P2P
    /// path MUST consult this before serving the tx to peers — the private
    /// pool intentionally bypasses gossip, the new-peer pooled-hash dump,
    /// and `GetPooledTransactions` responses.
    pub fn is_private(&self, hash: H256) -> Result<bool, StoreError> {
        Ok(self.read()?.private_pool.contains(&hash))
    }

    /// Returns all broadcast-eligible txs under a single read lock. Excludes
    /// privileged txs and any tx in the private pool. Used by the new-peer
    /// pooled-hashes dump so the caller takes one lock instead of one per tx.
    pub fn get_txs_for_new_peer_dump(&self) -> Result<Vec<MempoolTransaction>, StoreError> {
        let inner = self.read()?;
        let mut txs: Vec<MempoolTransaction> = inner
            .transaction_pool
            .iter()
            .filter(|(hash, tx)| !inner.private_pool.contains(hash) && !tx.is_privileged())
            .map(|(_, tx)| tx.clone())
            .collect();
        // Announce grouped by sender and ascending by nonce, matching what the
        // previous `get_all_txs_by_sender`-based dump produced. This is NOT
        // cosmetic: `transaction_pool` is a hash map, so an unsorted dump
        // announces a sender's transactions in arbitrary order, and a peer that
        // fetches them in that order sees nonce gaps. Gapped transactions are
        // future/queued on the receiving side, so they can be turned away by
        // the gap-admission gate or counted against the per-sender queued cap
        // and never enter the peer's pool at all.
        txs.sort_by(|a, b| a.sender().cmp(&b.sender()).then_with(|| a.cmp(b)));
        Ok(txs)
    }

    /// For the per-account **queued** (future-nonce) cap: if a tx at `tx_nonce`
    /// from `sender` would be a future/queued tx given the on-chain
    /// `account_nonce`, returns `Some(current_queued_count)` for the caller to
    /// compare against the cap. Returns `None` for executable (contiguous-nonce)
    /// txs, which are never capped. Single read-lock.
    pub fn queued_count_if_future(
        &self,
        sender: Address,
        account_nonce: u64,
        tx_nonce: u64,
    ) -> Result<Option<usize>, MempoolError> {
        let inner = self.read()?;
        Ok(inner
            .is_future(sender, account_nonce, tx_nonce)
            .then(|| inner.queued_count_for_sender(sender, account_nonce)))
    }

    pub fn find_tx_to_replace(
        &self,
        sender: Address,
        nonce: u64,
        tx: &Transaction,
        price_bump_percent: u64,
        blob_price_bump_percent: u64,
    ) -> Result<Option<H256>, MempoolError> {
        // Latch policy once if not already configured via `with_price_bumps`, so a
        // subsequent lookup with different parameters can never overwrite an explicit
        // or already-latched pool policy.
        let _ = self
            .replacement_policy
            .get_or_init(|| (price_bump_percent, blob_price_bump_percent));
        let Some(tx_in_pool) = self.contains_sender_nonce(sender, nonce, tx.hash(&NativeCrypto))?
        else {
            return Ok(None);
        };

        validate_replacement(
            tx_in_pool.transaction(),
            tx,
            price_bump_percent,
            blob_price_bump_percent,
        )?;

        Ok(Some(tx_in_pool.hash(&NativeCrypto)))
    }

    /// Current reserved max-cost total for `paymaster` across pending frame txs
    /// (EIP-8141). Returns zero when the paymaster sponsors no pending frame tx.
    pub fn reserved_pending_cost(&self, paymaster: Address) -> Result<U256, StoreError> {
        Ok(self
            .read()?
            .reserved_pending_cost
            .get(&paymaster)
            .copied()
            .unwrap_or_else(U256::zero))
    }

    /// Number of pending frame txs sponsored by `paymaster` as a custom
    /// (non-canonical) paymaster (EIP-8141). Returns zero when none are pending.
    pub fn noncanonical_paymaster_pending(&self, paymaster: Address) -> Result<u8, StoreError> {
        Ok(self
            .read()?
            .noncanonical_paymaster_pending
            .get(&paymaster)
            .copied()
            .unwrap_or(0))
    }

    /// Snapshot of every pending frame transaction's `(hash, sender, paymaster)`
    /// for the post-block revalidation pass (EIP-8141, task 3.5). Cloned under
    /// the read lock so revalidation can re-simulate without holding it.
    pub fn pending_frame_txs(&self) -> Result<Vec<PendingFrameTx>, StoreError> {
        let inner = self.read()?;
        Ok(inner
            .frame_tx_paymaster
            .iter()
            .filter_map(|(hash, reservation)| {
                inner.transaction_pool.get(hash).map(|tx| {
                    (
                        *hash,
                        tx.payload_hash(),
                        tx.sender(),
                        reservation.paymaster,
                        reservation.payer_kind,
                    )
                })
            })
            .collect())
    }

    /// The transaction stored under `hash`, if any. Used by revalidation to
    /// re-simulate a pending frame tx.
    pub fn get_mempool_transaction_by_hash(
        &self,
        hash: H256,
    ) -> Result<Option<MempoolTransaction>, StoreError> {
        Ok(self.read()?.transaction_pool.get(&hash).cloned())
    }

    /// Sizes of the four frame-tx tracking maps:
    /// `(pending_frame_tx_by_sender, reserved_pending_cost,
    /// noncanonical_paymaster_pending, frame_tx_paymaster)`. Exposed for tests
    /// that assert the maps return to empty after add + remove (EIP-8141).
    pub fn frame_tracking_map_sizes(&self) -> Result<(usize, usize, usize, usize), StoreError> {
        let inner = self.read()?;
        Ok((
            inner.pending_frame_tx_by_sender.len(),
            inner.reserved_pending_cost.len(),
            inner.noncanonical_paymaster_pending.len(),
            inner.frame_tx_paymaster.len(),
        ))
    }
}

/// Validates that `new_tx` is permitted to replace `old_tx` at the same `(sender, nonce)`:
/// - Rejects blob ↔ non-blob category changes (`ReplacementTypeMismatch`).
/// - Requires `new_tx` to strictly out-bid `old_tx` on fee cap and tip, and meet
///   the percentage bump threshold on all applicable fee dimensions (`UnderpricedReplacement`).
fn validate_replacement(
    old_tx: &Transaction,
    new_tx: &Transaction,
    price_bump_percent: u64,
    blob_price_bump_percent: u64,
) -> Result<(), MempoolError> {
    // Reject blob ↔ non-blob category changes. Peer clients keep blob
    // and non-blob transactions in separate sub-pools precisely so a
    // cheap-to-replicate non-blob tx can't displace a blob tx (with its
    // expensive sidecar) or vice versa. ethrex has a single pool, so the
    // same guarantee has to be enforced here. Type changes WITHIN the
    // regular pool (legacy ↔ 2930 ↔ 1559 ↔ 7702) are allowed, matching
    // geth/reth/nethermind.
    //
    // "Blob" here means *carries a sidecar*, not "is type 0x03": an
    // EIP-8141 frame tx with a non-empty `blob_versioned_hashes` carries
    // one too.
    let new_is_blob = new_tx.is_blob_carrying();
    let old_is_blob = old_tx.is_blob_carrying();
    if new_is_blob != old_is_blob {
        return Err(MempoolError::ReplacementTypeMismatch);
    }

    // Blob replacements use a stricter bump (default 100%) because blob
    // sidecars are expensive to re-propagate; all other tx types use the
    // base bump (default 10%).
    let bump = if new_is_blob {
        blob_price_bump_percent
    } else {
        price_bump_percent
    };

    // A replacement must STRICTLY out-bid the pooled tx on both fee
    // dimensions before the percentage threshold is even considered —
    // geth applies exactly this guard in `legacypool`'s `list.Add`:
    //
    //     if old.GasFeeCapCmp(tx) >= 0 || old.GasTipCapCmp(tx) >= 0 { reject }
    if new_tx.gas_fee_cap() <= old_tx.gas_fee_cap() || new_tx.gas_tip_cap() <= old_tx.gas_tip_cap()
    {
        return Err(MempoolError::UnderpricedReplacement);
    }

    let bumped_fee_cap = is_bumped_u256(old_tx.gas_fee_cap(), new_tx.gas_fee_cap(), bump);
    let bumped_tip = is_bumped_u256(old_tx.gas_tip_cap(), new_tx.gas_tip_cap(), bump);
    // Blob fee dimension (both sides are blob txs here, per the gate). An
    // EIP-8141 frame tx has none: its `max_fee` budget, compared above as the
    // fee cap, pays for its blob gas too.
    let bumped_blob = if new_is_blob && !matches!(new_tx, Transaction::FrameTransaction(_)) {
        is_bumped_u256(
            old_tx.max_fee_per_blob_gas().unwrap_or_default(),
            new_tx.max_fee_per_blob_gas().unwrap_or_default(),
            bump,
        )
    } else {
        true
    };

    if !(bumped_fee_cap && bumped_tip && bumped_blob) {
        return Err(MempoolError::UnderpricedReplacement);
    }

    Ok(())
}

/// Returns true iff `new >= floor(existing * (100 + bump_percent) / 100)`.
///
/// Used for every fee dimension compared during replacement: fee cap, tip
/// (both via the `gas_fee_cap`/`gas_tip_cap` U256 accessors) and
/// `max_fee_per_blob_gas`.
///
/// Threshold rounds down (toward zero), so `new == floor(existing * (100 +
/// bump) / 100)` is admitted — matches geth's and reth's replacement rules.
/// A `bump_percent` of 0 collapses to `new >= existing`.
///
/// Both the multiplier and the product are computed in `U256`, so neither the
/// `100 + bump_percent` addition nor the multiplication can wrap into a
/// smaller threshold. An overflow of the product is treated as "reject"
/// rather than silently admitting an under-priced replacement.
fn is_bumped_u256(existing: U256, new: U256, bump_percent: u64) -> bool {
    let multiplier = U256::from(100u64) + U256::from(bump_percent);
    let Some(threshold) = existing
        .checked_mul(multiplier)
        .map(|v| v / U256::from(100u64))
    else {
        return false;
    };
    new >= threshold
}

/// Filter applied by the payload builder when querying pending transactions
/// from the pool. NOT a mempool admission gate — all fields here are
/// query-time filters used to pick block-includable transactions. Admission
/// rules are enforced in `Blockchain::validate_transaction`.
#[derive(Debug, Default)]
pub struct PendingTxFilter {
    /// Minimum effective priority fee for a transaction to be surfaced to
    /// the payload builder. This is a block-building filter, not an
    /// admission check — see `crates/common/types/constants.rs::MIN_GAS_TIP`.
    pub min_tip: Option<u64>,
    pub base_fee: Option<u64>,
    pub blob_fee: Option<u64>,
    pub only_plain_txs: bool,
    pub only_blob_txs: bool,
}

pub fn transaction_intrinsic_gas(
    tx: &Transaction,
    sender: Address,
    header: &BlockHeader,
    config: &ChainConfig,
) -> Result<u64, MempoolError> {
    // EIP-8141 frame txs: gas_limit() IS the computed `max_gas`, which already
    // includes the frame-tx intrinsic overhead. The fork-general formula below
    // misprices them (their data() is empty and the base differs), so report
    // exactly the non-frame-gas overhead the VM charges as intrinsic.
    if let Transaction::FrameTransaction(frame_tx) = tx {
        return Ok(frame_tx
            .mandatory_gas()
            .saturating_add(frame_tx.data_cost()));
    }

    // Mempool admission must charge the same intrinsic gas LEVM enforces at
    // execution, or we admit txs the VM later rejects (pool pollution, wasted
    // payload-builder cycles). Reuse the VM's two helpers directly rather than
    // re-deriving the cost here:
    //   - `intrinsic_gas_dimensions` → (regular, state) including the EIP-7702
    //     per-authorization-tuple cost, EIP-7981 access-list data bytes, and
    //     the Amsterdam EIP-2780/8037/8038 weighted state gas (CREATE base +
    //     per-new-account state bytes), which is why it needs `sender`;
    //   - `intrinsic_gas_floor` → the EIP-7623/7976 calldata floor.
    // The VM requires `gas_limit >= max(intrinsic_regular + intrinsic_state,
    // floor)` (two separate checks in `validate_gas_allowance` +
    // `validate_min_gas_limit`); mirror that max here. This is fork-general,
    // so it covers Prague (auth-list cost + calldata floor) as well as
    // Amsterdam, and keeps mempool admission in lockstep with the VM.
    let fork = config.fork(header.timestamp);
    let (regular, state) = intrinsic_gas_dimensions(tx, sender, fork, header.gas_limit)
        .map_err(|e| MempoolError::IntrinsicGasError(e.to_string()))?;
    let intrinsic = regular
        .checked_add(state)
        .ok_or(MempoolError::TxGasOverflowError)?;
    // The EIP-7623 calldata floor only exists from Prague onward; the VM gates
    // it the same way (`fork >= Fork::Prague` in the default hook). Applying it
    // pre-Prague would spuriously raise the admission threshold.
    let calldata_floor = if fork >= Fork::Prague {
        intrinsic_gas_floor(tx, sender, fork)
            .map_err(|e| MempoolError::IntrinsicGasError(e.to_string()))?
    } else {
        0
    };
    Ok(intrinsic.max(calldata_floor))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{EIP1559Transaction, EIP4844Transaction, Transaction, TxKind};
    use ethrex_common::{Address, Bytes};

    /// A one-blob sidecar of `version` for the commitment every test blob shares, with the blob
    /// itself only when `full` (a transaction announced with sampled cells holds none).
    fn shared_blob_bundle(version: u8, full: bool) -> BlobsBundle {
        let proofs = if version == 0 {
            vec![[1u8; 48]]
        } else {
            vec![[2u8; 48]; CELLS_PER_EXT_BLOB]
        };
        BlobsBundle {
            blobs: if full {
                vec![[3u8; ethrex_common::types::BYTES_PER_BLOB]]
            } else {
                Vec::new()
            },
            commitments: vec![[7u8; 48]],
            proofs,
            version,
        }
    }

    /// When two pooled transactions carry the same blob, one with the full cell-proof sidecar and
    /// one with only sampled cells, the blob lookups SHALL serve it from the one that can, in
    /// whichever order the transactions arrived; with no holder able to, they SHALL return
    /// nothing, and each proof format SHALL come from a sidecar that carries it.
    #[test]
    fn blob_lookups_take_a_holder_that_can_serve_the_request() {
        let versioned_hash = kzg_commitment_to_versioned_hash(&[7u8; 48]);
        // The sampled holder sorts first, so taking the first or lowest entry would pick it.
        let (sampled, full, blob_proof_full) = (
            H256::repeat_byte(0x01),
            H256::repeat_byte(0xf0),
            H256::repeat_byte(0x80),
        );
        for round in 0..16 {
            let mempool = Mempool::new(16);
            let add_sampled = || {
                mempool
                    .add_blobs_bundle(sampled, shared_blob_bundle(1, false))
                    .expect("add sampled bundle");
                mempool
                    .store_cells(sampled, 1, vec![(0, 5, Box::new([9u8; BYTES_PER_CELL]))])
                    .expect("store sampled cell");
            };
            let add_full = || {
                mempool
                    .add_blobs_bundle(full, shared_blob_bundle(1, true))
                    .expect("add full bundle");
            };
            if round % 2 == 0 {
                add_sampled();
                add_full();
            } else {
                add_full();
                add_sampled();
            }

            let cell = mempool
                .get_blobs_data_by_versioned_hashes_and_proofs(
                    &[versioned_hash],
                    BlobProofKind::Cell,
                )
                .expect("lookup");
            let (blob, _, proofs) = cell[0].as_ref().expect("the full sidecar serves the blob");
            assert_eq!(blob[0], 3);
            assert_eq!(proofs.len(), CELLS_PER_EXT_BLOB);
            assert!(
                mempool
                    .get_blobs_data_by_versioned_hashes(&[versioned_hash])
                    .expect("lookup")[0]
                    .is_some()
            );
            assert!(
                mempool
                    .get_blobs_data_by_versioned_hashes_and_proofs(
                        &[versioned_hash],
                        BlobProofKind::Blob
                    )
                    .expect("lookup")[0]
                    .is_none(),
                "no holder carries a blob proof"
            );
            assert_eq!(
                mempool
                    .get_tx_and_blob_idx_by_versioned_hash(versioned_hash)
                    .expect("lookup"),
                Some((full, 0))
            );

            mempool
                .remove_blobs_bundle(&full)
                .expect("remove full bundle");
            assert!(
                mempool
                    .get_blobs_data_by_versioned_hashes_and_proofs(
                        &[versioned_hash],
                        BlobProofKind::Cell
                    )
                    .expect("lookup")[0]
                    .is_none(),
                "the sampled holder has no blob to serve"
            );
            assert_eq!(
                mempool
                    .get_tx_and_blob_idx_by_versioned_hash(versioned_hash)
                    .expect("lookup"),
                Some((sampled, 0)),
                "the sampled holder still serves its cells"
            );

            mempool
                .add_blobs_bundle(blob_proof_full, shared_blob_bundle(0, true))
                .expect("add blob-proof bundle");
            let blob = mempool
                .get_blobs_data_by_versioned_hashes_and_proofs(
                    &[versioned_hash],
                    BlobProofKind::Blob,
                )
                .expect("lookup");
            assert_eq!(blob[0].as_ref().map(|(_, _, proofs)| proofs.len()), Some(1));
            assert!(
                mempool
                    .get_blobs_data_by_versioned_hashes_and_proofs(
                        &[versioned_hash],
                        BlobProofKind::Cell
                    )
                    .expect("lookup")[0]
                    .is_none()
            );
        }
    }

    fn dummy_mempool_tx(sender: Address, nonce: u64) -> MempoolTransaction {
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 0,
            gas_limit: 21_000,
            to: TxKind::Call(Address::from_low_u64_be(1)),
            value: U256::zero(),
            data: Bytes::default(),
            access_list: Default::default(),
            ..Default::default()
        });
        MempoolTransaction::new(tx, sender)
    }

    fn fill_mempool(mempool: &Mempool, count: usize) {
        for i in 0..count {
            let sender = Address::from_low_u64_be(i as u64 + 1);
            let hash = H256::from_low_u64_be(i as u64 + 1);
            mempool
                .add_transaction(hash, sender, dummy_mempool_tx(sender, 0), None, None)
                .expect("Failed to add transaction");
        }
    }

    #[test]
    fn new_transactions_announce_broadcast_txs_only() {
        let mempool = Mempool::new(100);
        let mut new_transactions = mempool.subscribe_new_transactions();
        let sender = Address::from_low_u64_be(1);
        let (public, private) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        mempool
            .add_transaction_no_broadcast(private, sender, dummy_mempool_tx(sender, 0), None, None)
            .unwrap();
        let public_tx = dummy_mempool_tx(sender, 1);
        mempool
            .add_transaction(public, sender, public_tx.clone(), None, None)
            .unwrap();
        assert_eq!(new_transactions.try_recv(), Ok((public, public_tx)));
        assert!(new_transactions.try_recv().is_err());
    }

    #[test]
    fn occupancy_pct_empty_pool() {
        let mempool = Mempool::new(100);
        assert_eq!(mempool.occupancy_pct().unwrap(), 0);
    }

    #[test]
    fn occupancy_pct_half_full_pool() {
        let mempool = Mempool::new(100);
        fill_mempool(&mempool, 50);
        assert_eq!(mempool.occupancy_pct().unwrap(), 50);
    }

    #[test]
    fn occupancy_pct_full_pool() {
        let mempool = Mempool::new(100);
        fill_mempool(&mempool, 100);
        assert_eq!(mempool.occupancy_pct().unwrap(), 100);
    }

    fn build_tx(nonce: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            ..Default::default()
        })
    }

    #[test]
    fn new_peer_dump_is_grouped_by_sender_and_nonce_ordered() {
        // Regression: the dump reads from `transaction_pool`, a hash map, so
        // without an explicit sort it emits a sender's txs in arbitrary order.
        // The peer then fetches them out of nonce order, sees gaps, and its own
        // gap-admission / queued-cap gates can turn them away — transactions
        // silently never reach the peer's pool.
        let pool = Mempool::new(64);
        let a = Address::from_low_u64_be(0xA);
        let b = Address::from_low_u64_be(0xB);

        // Insert deliberately out of order, interleaving senders. `to` is
        // derived from the sender so the two senders' txs hash differently —
        // `dummy_mempool_tx` doesn't embed the sender, so same-nonce txs from
        // different senders would otherwise collide on hash.
        let make = |sender: Address, nonce: u64| {
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                nonce,
                gas_limit: 21_000,
                to: TxKind::Call(sender),
                ..Default::default()
            });
            MempoolTransaction::new(tx, sender)
        };
        for (sender, nonce) in [(a, 2u64), (b, 1), (a, 0), (b, 0), (a, 1)] {
            let mtx = make(sender, nonce);
            let hash = mtx.hash(&NativeCrypto);
            pool.add_transaction(hash, sender, mtx, None, None).unwrap();
        }

        let dumped = pool.get_txs_for_new_peer_dump().unwrap();
        assert_eq!(dumped.len(), 5);

        // Each sender's slice must be strictly ascending by nonce.
        for sender in [a, b] {
            let nonces: Vec<u64> = dumped
                .iter()
                .filter(|tx| tx.sender() == sender)
                .map(|tx| tx.nonce())
                .collect();
            let mut sorted = nonces.clone();
            sorted.sort_unstable();
            assert_eq!(
                nonces, sorted,
                "dump must be nonce-ordered per sender, got {nonces:?} for {sender:?}"
            );
        }

        // And a sender's txs must be contiguous, not interleaved with the other's.
        let senders: Vec<Address> = dumped.iter().map(|tx| tx.sender()).collect();
        let mut deduped = senders.clone();
        deduped.dedup();
        assert_eq!(
            deduped.len(),
            2,
            "each sender's txs must form one contiguous run, got {senders:?}"
        );
    }

    fn add_tx(pool: &Mempool, sender: Address, nonce: u64) -> H256 {
        let tx = build_tx(nonce);
        let mtx = MempoolTransaction::new(tx, sender);
        let hash = mtx.hash(&NativeCrypto);
        pool.add_transaction(hash, sender, mtx, None, None).unwrap();
        hash
    }

    // The per-account cap is on the QUEUED (future/nonce-gapped) subpool only,
    // computed relative to the sender's on-chain nonce; executable (contiguous)
    // txs are never capped. `queued_count_if_future` is the check the admission
    // path (`validate_transaction`) uses: it returns `Some(queued_count)` for a
    // future tx and `None` for an executable one.

    #[test]
    fn contiguous_txs_are_executable_not_future() {
        // Sender at on-chain nonce 0 with contiguous 0,1,2 pooled: the next
        // contiguous nonce (3) — and any already-covered nonce — is executable.
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        for nonce in 0..3 {
            add_tx(&pool, sender, nonce);
        }
        assert_eq!(pool.queued_count_if_future(sender, 0, 3).unwrap(), None);
        assert_eq!(pool.queued_count_if_future(sender, 0, 2).unwrap(), None);
    }

    #[test]
    fn executable_flood_is_never_capped() {
        // A large contiguous run from the on-chain nonce (the `LargeTxRequest`
        // shape) stays executable regardless of count → never future/capped.
        let pool = Mempool::new(10_000);
        let sender = Address::from_low_u64_be(1);
        for nonce in 0..2000 {
            add_tx(&pool, sender, nonce);
        }
        // Any nonce up to the contiguous end (2000) is executable.
        assert_eq!(pool.queued_count_if_future(sender, 0, 1999).unwrap(), None);
        assert_eq!(pool.queued_count_if_future(sender, 0, 2000).unwrap(), None);
    }

    #[test]
    fn gapped_tx_is_future_and_counts_only_queued() {
        // Pool {0,1,2} then a gapped 5. Executable run ends at 3, so only nonce
        // 5 is queued. A new future tx (nonce 6) reports queued_count == 1.
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        for nonce in 0..3 {
            add_tx(&pool, sender, nonce);
        }
        add_tx(&pool, sender, 5);
        assert_eq!(pool.queued_count_if_future(sender, 0, 6).unwrap(), Some(1));
    }

    #[test]
    fn queued_count_grows_with_more_future_txs() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        // On-chain nonce 0, no tx at nonce 0 → everything from 5 up is future.
        for nonce in [5u64, 6, 7] {
            add_tx(&pool, sender, nonce);
        }
        // The next future tx sees the 3 already-queued.
        assert_eq!(pool.queued_count_if_future(sender, 0, 8).unwrap(), Some(3));
    }

    #[test]
    fn future_count_is_relative_to_on_chain_nonce() {
        // Pooled nonces below the on-chain nonce are stale (not queued): with
        // on-chain nonce 3 and pool {0,1,2}, a fresh future tx sees 0 queued.
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        for nonce in 0..3 {
            add_tx(&pool, sender, nonce);
        }
        assert_eq!(pool.queued_count_if_future(sender, 3, 9).unwrap(), Some(0));
    }

    #[test]
    fn queued_cap_isolates_senders() {
        let pool = Mempool::new(64);
        let a = Address::from_low_u64_be(1);
        let b = Address::from_low_u64_be(2);
        add_tx(&pool, a, 5); // future for a
        add_tx(&pool, a, 6); // future for a
        // b's future tx is unaffected by a's queued txs.
        assert_eq!(pool.queued_count_if_future(b, 0, 9).unwrap(), Some(0));
        assert_eq!(pool.queued_count_if_future(a, 0, 9).unwrap(), Some(2));
    }

    // Adds a future tx through `add_transaction` with a `SenderAdmission` that
    // enables only the queued cap (gap gate disabled, no balance check),
    // exercising the atomic cap enforcement (not just the count helper).
    fn add_future_with_cap(
        pool: &Mempool,
        sender: Address,
        nonce: u64,
        account_nonce: u64,
        max: usize,
    ) -> Result<(), MempoolError> {
        let mtx = MempoolTransaction::new(build_tx(nonce), sender);
        let hash = mtx.hash(&NativeCrypto);
        pool.add_transaction(
            hash,
            sender,
            mtx,
            None,
            Some(SenderAdmission {
                account_nonce,
                queued_max: max,
                gap_threshold: 100, // disabled
                balance_check: None,
            }),
        )
    }

    #[test]
    fn add_transaction_rejects_future_tx_over_queued_cap() {
        // On-chain nonce 0 with no tx at 0, so pooled nonces 5,6,7 are all
        // future → the sender is at a queued cap of 3. One more future tx,
        // checked against the cap, must be rejected under the write lock.
        const CAP: usize = 3;
        let pool = Mempool::new(10_000);
        let sender = Address::from_low_u64_be(1);
        for nonce in [5u64, 6, 7] {
            add_tx(&pool, sender, nonce);
        }
        let res = add_future_with_cap(&pool, sender, 8, 0, CAP);
        assert!(
            matches!(
                res,
                Err(MempoolError::MaxQueuedTxsPerAccountExceeded { count, limit, .. })
                    if count == CAP && limit == CAP
            ),
            "expected MaxQueuedTxsPerAccountExceeded(count=3, limit=3), got {res:?}"
        );
    }

    #[test]
    fn add_transaction_accepts_future_tx_below_queued_cap() {
        // Two queued txs with a cap of 3: a third future tx is under the cap and
        // is accepted.
        const CAP: usize = 3;
        let pool = Mempool::new(10_000);
        let sender = Address::from_low_u64_be(1);
        for nonce in [5u64, 6] {
            add_tx(&pool, sender, nonce);
        }
        assert!(
            add_future_with_cap(&pool, sender, 7, 0, CAP).is_ok(),
            "a future tx below the queued cap must be accepted"
        );
    }

    #[test]
    fn add_transaction_never_caps_executable_txs() {
        // A contiguous run from the on-chain nonce is executable, never future,
        // so the cap never fires even far past it.
        const CAP: usize = 3;
        let pool = Mempool::new(10_000);
        let sender = Address::from_low_u64_be(1);
        for nonce in 0..10 {
            assert!(
                add_future_with_cap(&pool, sender, nonce, 0, CAP).is_ok(),
                "contiguous (executable) tx at nonce {nonce} must never be capped"
            );
        }
    }

    // #6938: the cumulative-balance (#6606) and gapped-nonce (#6609) gates are
    // re-checked atomically inside `add_transaction` under the write lock, not
    // only in the unlocked `validate_transaction` pre-filter. These exercise
    // that locked path directly through a `SenderAdmission`.

    // For EIP-1559, `cost_without_base_fee = max_fee_per_gas * gas_limit + value`,
    // so `max_fee_per_gas = 1, gas_limit = cost` yields a tx of exactly `cost`.
    fn build_tx_cost(nonce: u64, cost: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            max_fee_per_gas: 1,
            gas_limit: cost,
            ..Default::default()
        })
    }

    // Seed a cost-bearing tx directly into the pool (no admission gate).
    fn add_tx_cost(pool: &Mempool, sender: Address, nonce: u64, cost: u64) -> H256 {
        let mtx = MempoolTransaction::new(build_tx_cost(nonce, cost), sender);
        let hash = mtx.hash(&NativeCrypto);
        pool.add_transaction(hash, sender, mtx, None, None).unwrap();
        hash
    }

    // Add a tx through `add_transaction` with only the cumulative-balance gate
    // active (queued cap and gap gate disabled).
    fn add_with_balance(
        pool: &Mempool,
        sender: Address,
        nonce: u64,
        account_nonce: u64,
        tx_cost: u64,
        sender_balance: u64,
    ) -> Result<(), MempoolError> {
        let mtx = MempoolTransaction::new(build_tx_cost(nonce, tx_cost), sender);
        let hash = mtx.hash(&NativeCrypto);
        pool.add_transaction(
            hash,
            sender,
            mtx,
            None,
            Some(SenderAdmission {
                account_nonce,
                queued_max: usize::MAX,
                gap_threshold: 100, // disabled
                balance_check: Some(BalanceCheck {
                    tx_cost: U256::from(tx_cost),
                    sender_balance: U256::from(sender_balance),
                }),
            }),
        )
    }

    // Add a tx through `add_transaction` with only the gap gate active. Whether
    // it counts as a replacement is derived live from the pool (slot occupancy),
    // so callers seed a same-nonce tx first to exercise the replacement path.
    fn add_with_gap_gate(
        pool: &Mempool,
        sender: Address,
        nonce: u64,
        account_nonce: u64,
        gap_threshold: u8,
    ) -> Result<(), MempoolError> {
        let mtx = MempoolTransaction::new(build_tx_cost(nonce, 1), sender);
        let hash = mtx.hash(&NativeCrypto);
        pool.add_transaction(
            hash,
            sender,
            mtx,
            None,
            Some(SenderAdmission {
                account_nonce,
                queued_max: usize::MAX,
                gap_threshold,
                balance_check: None,
            }),
        )
    }

    #[test]
    fn add_transaction_rejects_over_cumulative_balance() {
        // Three pending txs of cost 100 (sum 300) + a 4th of cost 100 = 400,
        // over a balance of 350 → rejected under the write lock.
        let pool = Mempool::new(10_000);
        let sender = Address::from_low_u64_be(1);
        for nonce in 0..3 {
            add_tx_cost(&pool, sender, nonce, 100);
        }
        let res = add_with_balance(&pool, sender, 3, 0, 100, 350);
        assert!(
            matches!(
                res,
                Err(MempoolError::InsufficientCumulativeBalance { required, available })
                    if required == U256::from(400) && available == U256::from(350)
            ),
            "expected InsufficientCumulativeBalance(required=400, available=350), got {res:?}"
        );
    }

    #[test]
    fn add_transaction_accepts_within_cumulative_balance() {
        // Same 300 pooled + 100 new = 400, under a balance of 500 → accepted.
        let pool = Mempool::new(10_000);
        let sender = Address::from_low_u64_be(1);
        for nonce in 0..3 {
            add_tx_cost(&pool, sender, nonce, 100);
        }
        assert!(
            add_with_balance(&pool, sender, 3, 0, 100, 500).is_ok(),
            "cumulative cost within balance must be accepted"
        );
    }

    #[test]
    fn add_transaction_rejects_gapped_tx_under_pressure() {
        // Pool at 100% occupancy; a gapped tx (nonce 5, on-chain 0) with a 90%
        // threshold is rejected atomically under the write lock.
        let pool = Mempool::new(10);
        fill_mempool(&pool, 10);
        let sender = Address::from_low_u64_be(0xAAA);
        let res = add_with_gap_gate(&pool, sender, 5, 0, 90);
        assert!(
            matches!(
                res,
                Err(MempoolError::GapAdmissionDeniedUnderPressure { .. })
            ),
            "expected GapAdmissionDeniedUnderPressure, got {res:?}"
        );
    }

    #[test]
    fn add_transaction_accepts_gapped_tx_below_pressure() {
        // Pool at 50% occupancy, below the 90% threshold → gapped tx accepted.
        let pool = Mempool::new(10);
        fill_mempool(&pool, 5);
        let sender = Address::from_low_u64_be(0xAAA);
        assert!(
            add_with_gap_gate(&pool, sender, 5, 0, 90).is_ok(),
            "gapped tx below the occupancy threshold must be accepted"
        );
    }

    #[test]
    fn add_transaction_replacement_bypasses_gap_gate() {
        // A tx already occupying the sender's nonce slot makes the next insert a
        // replacement, detected live under the lock — so it bypasses the gap gate
        // even at 100% occupancy (whereas a fresh gapped tx would be rejected, per
        // `add_transaction_rejects_gapped_tx_under_pressure`).
        let pool = Mempool::new(10);
        fill_mempool(&pool, 9);
        let sender = Address::from_low_u64_be(0xAAA);
        // Seed the sender's own tx at nonce 5 (10th tx → pool now at 100%).
        add_tx_cost(&pool, sender, 5, 100);
        // A properly fee-bumped tx at the same nonce is a replacement and must be admitted.
        let replacement = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce: 5,
            max_fee_per_gas: 2,
            max_priority_fee_per_gas: 1,
            gas_limit: 1,
            ..Default::default()
        });
        let mtx = MempoolTransaction::new(replacement, sender);
        let hash = mtx.hash(&NativeCrypto);
        assert!(
            pool.add_transaction(
                hash,
                sender,
                mtx,
                None,
                Some(SenderAdmission {
                    account_nonce: 0,
                    queued_max: usize::MAX,
                    gap_threshold: 90,
                    balance_check: None,
                }),
            )
            .is_ok(),
            "a replacement must bypass the gap gate under pressure"
        );
    }

    #[test]
    fn rejected_balance_replacement_keeps_original() {
        // A replacement that fails the *locked* cumulative-balance re-check must
        // leave the original same-nonce tx intact: the replaced tx is removed only
        // after `check_admission` passes, inside the same write lock as the insert
        // (mirroring the frame-tx path), so a rejected fee-bump can't leave the
        // sender with neither tx (issue #6938 / Codex + Claude review).
        let pool = Mempool::new(10_000);
        let sender = Address::from_low_u64_be(1);
        // Original at nonce 5 (cost 50) and another pending tx at nonce 6 (cost
        // 100). The replacement's balance sum excludes the original (nonce 5) but
        // still includes nonce 6.
        let original = add_tx_cost(&pool, sender, 5, 50);
        add_tx_cost(&pool, sender, 6, 100);
        // Fee-bumped replacement at nonce 5 with cost 100 (2 * 50), balance 150:
        // excluded-sum is 100 (nonce 6), 100 + 100 = 200 > 150 → rejected under the write lock.
        let replacement = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce: 5,
            max_fee_per_gas: 2,
            max_priority_fee_per_gas: 1,
            gas_limit: 50,
            ..Default::default()
        });
        let mtx = MempoolTransaction::new(replacement, sender);
        let hash = mtx.hash(&NativeCrypto);
        let res = pool.add_transaction(
            hash,
            sender,
            mtx,
            None,
            Some(SenderAdmission {
                account_nonce: 0,
                queued_max: usize::MAX,
                gap_threshold: 100,
                balance_check: Some(BalanceCheck {
                    tx_cost: U256::from(100u64),
                    sender_balance: U256::from(150u64),
                }),
            }),
        );
        assert!(
            matches!(res, Err(MempoolError::InsufficientCumulativeBalance { .. })),
            "expected the replacement to be rejected on cumulative balance, got {res:?}"
        );
        assert!(
            pool.contains_tx(original).unwrap(),
            "a rejected fee-bump must leave the original same-nonce tx in the pool"
        );
    }

    #[test]
    fn reserve_unknown_hashes_dedups_within_announcement() {
        // A duplicated hash in one announcement must be reserved (and thus requested) only once,
        // otherwise an honest responder echoes the tx twice and trips the response-side dup guard.
        let pool = Mempool::new(64);
        let h = H256::from_low_u64_be(0xabc);
        let announcer = H256::from_low_u64_be(1);
        let unknown = pool
            .reserve_unknown_hashes(&[h, h], &[0, 0], &[100, 100], announcer)
            .unwrap();
        assert_eq!(
            unknown,
            vec![h],
            "duplicate announced hash must be reserved once"
        );
    }

    fn distinct_hashes(from: u64, count: usize) -> Vec<H256> {
        (from..from + count as u64)
            .map(H256::from_low_u64_be)
            .collect()
    }

    fn reserve_all(pool: &Mempool, hashes: &[H256], announcer: H256) -> Vec<H256> {
        pool.reserve_unknown_hashes(
            hashes,
            &vec![2; hashes.len()],
            &vec![100; hashes.len()],
            announcer,
        )
        .unwrap()
    }

    #[test]
    fn announcements_past_the_peer_budget_are_dropped() {
        let pool = Mempool::new(64);
        let peer = H256::from_low_u64_be(1);
        let announced = distinct_hashes(1_000, MAX_ANNOUNCED_HASHES_PER_PEER + 100);

        let reserved = reserve_all(&pool, &announced, peer);
        assert_eq!(reserved, announced[..MAX_ANNOUNCED_HASHES_PER_PEER]);
        assert_eq!(
            pool.announced_hashes_tracked_for(peer).unwrap(),
            MAX_ANNOUNCED_HASHES_PER_PEER
        );

        // The budget is the peer's, not the session's: a second session of the same node id
        // announcing other hashes gets nothing reserved and is not registered as a fallback.
        let from_second_session = reserve_all(&pool, &distinct_hashes(50_000, 10), peer);
        assert!(from_second_session.is_empty());
        let in_flight_elsewhere = announced[0];
        assert!(reserve_all(&pool, &[in_flight_elsewhere], H256::from_low_u64_be(2)).is_empty());
        assert_eq!(
            pool.pop_alternate(in_flight_elsewhere)
                .unwrap()
                .map(|alt| alt.peer_id),
            Some(H256::from_low_u64_be(2)),
            "another peer has its own budget"
        );
    }

    #[test]
    fn released_reservations_free_the_peer_budget() {
        let pool = Mempool::new(64);
        let peer = H256::from_low_u64_be(1);
        let announced = distinct_hashes(1_000, MAX_ANNOUNCED_HASHES_PER_PEER);
        reserve_all(&pool, &announced, peer);

        pool.clear_in_flight_txs(&announced[..10]).unwrap();
        assert_eq!(
            pool.announced_hashes_tracked_for(peer).unwrap(),
            MAX_ANNOUNCED_HASHES_PER_PEER - 10
        );
        let more = distinct_hashes(50_000, 20);
        assert_eq!(reserve_all(&pool, &more, peer), more[..10]);

        pool.clear_in_flight_txs(&announced).unwrap();
        pool.clear_in_flight_txs(&more).unwrap();
        assert_eq!(pool.announced_hashes_tracked_for(peer).unwrap(), 0);
    }

    #[test]
    fn alternate_registrations_are_charged_until_released() {
        let pool = Mempool::new(64);
        let primary = H256::from_low_u64_be(1);
        let fallback = H256::from_low_u64_be(2);
        let hashes = distinct_hashes(1_000, 4);
        reserve_all(&pool, &hashes, primary);
        assert!(reserve_all(&pool, &hashes, fallback).is_empty());
        assert_eq!(pool.announced_hashes_tracked_for(fallback).unwrap(), 4);

        // Re-announcing what it is already a fallback for costs nothing more.
        reserve_all(&pool, &hashes, fallback);
        assert_eq!(pool.announced_hashes_tracked_for(fallback).unwrap(), 4);

        // Popped for a retry, forgotten once delivered, pruned when stale.
        pool.pop_alternate(hashes[0]).unwrap();
        pool.forget_alternates(&hashes[1..2]).unwrap();
        assert_eq!(pool.announced_hashes_tracked_for(fallback).unwrap(), 2);
        pool.prune_alternates(Duration::ZERO).unwrap();
        assert_eq!(pool.announced_hashes_tracked_for(fallback).unwrap(), 0);
    }

    #[test]
    fn settled_transactions_are_those_pooled_or_recently_included() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        let mtx = MempoolTransaction::new(build_tx(0), sender);
        let pooled = mtx.hash(&NativeCrypto);
        pool.add_transaction(pooled, sender, mtx, None, None)
            .unwrap();
        let included = H256::from_low_u64_be(1);
        let unknown = H256::from_low_u64_be(2);
        pool.note_included_txs([included]).unwrap();

        assert_eq!(
            pool.settled_txs(&[pooled, included, unknown]).unwrap(),
            [pooled, included]
        );
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "released an announced hash it was not charged for")]
    fn releasing_more_than_a_peer_was_charged_is_caught() {
        let mut announced_per_peer = SeededHashMap::default();
        let peer = H256::from_low_u64_be(1);
        charge_announcer(&mut announced_per_peer, peer);
        release_announcer(&mut announced_per_peer, peer);
        release_announcer(&mut announced_per_peer, peer);
    }

    #[test]
    fn re_announcing_a_hash_requested_from_the_announcer_costs_nothing() {
        let pool = Mempool::new(64);
        let peer = H256::from_low_u64_be(1);
        let hash = H256::from_low_u64_be(0xabc);
        assert_eq!(reserve_all(&pool, &[hash], peer), [hash]);

        // The peer is not its own fallback: a retry must go to someone else.
        assert!(reserve_all(&pool, &[hash], peer).is_empty());
        assert_eq!(pool.announced_hashes_tracked_for(peer).unwrap(), 1);
        assert!(pool.pop_alternate(hash).unwrap().is_none());
    }

    #[test]
    fn an_alternate_evicted_from_a_full_queue_is_released() {
        let pool = Mempool::new(64);
        let hash = H256::from_low_u64_be(0xabc);
        reserve_all(&pool, &[hash], H256::from_low_u64_be(100));
        let fallbacks = distinct_hashes(1, MAX_ALTERNATES_PER_HASH + 1);
        for peer in &fallbacks {
            reserve_all(&pool, &[hash], *peer);
        }
        assert_eq!(pool.announced_hashes_tracked_for(fallbacks[0]).unwrap(), 0);
        assert_eq!(pool.announced_hashes_tracked_for(fallbacks[1]).unwrap(), 1);
    }

    #[test]
    fn admitting_a_transaction_releases_its_alternates() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        let mtx = MempoolTransaction::new(build_tx(0), sender);
        let hash = mtx.hash(&NativeCrypto);
        let fallback = H256::from_low_u64_be(2);
        reserve_all(&pool, &[hash], H256::from_low_u64_be(1));
        reserve_all(&pool, &[hash], fallback);
        assert_eq!(pool.announced_hashes_tracked_for(fallback).unwrap(), 1);

        pool.add_transaction(hash, sender, mtx, None, None).unwrap();
        assert_eq!(pool.announced_hashes_tracked_for(fallback).unwrap(), 0);
    }

    #[test]
    fn provider_announcements_are_charged_and_capped() {
        let pool = Mempool::new(64);
        let peer = H256::from_low_u64_be(1);
        let blob_tx = H256::from_low_u64_be(0xb10b);
        assert_eq!(pool.record_provider_announcement(blob_tx, peer).unwrap(), 1);
        assert_eq!(pool.record_provider_announcement(blob_tx, peer).unwrap(), 1);
        assert_eq!(pool.announced_hashes_tracked_for(peer).unwrap(), 1);

        // The blob tx never reached the pool, so the record is pruned and released.
        pool.prune_cells().unwrap();
        assert_eq!(pool.announced_hashes_tracked_for(peer).unwrap(), 0);

        // A peer with no budget left is not recorded as a provider.
        reserve_all(
            &pool,
            &distinct_hashes(1_000, MAX_ANNOUNCED_HASHES_PER_PEER),
            peer,
        );
        assert_eq!(pool.record_provider_announcement(blob_tx, peer).unwrap(), 0);
        assert!(
            !pool
                .read()
                .unwrap()
                .provider_announcers
                .contains_key(&blob_tx)
        );
    }

    #[test]
    fn a_peers_announcements_are_forgotten_with_its_session() {
        let pool = Mempool::new(64);
        let (primary, leaving, staying) = (
            H256::from_low_u64_be(1),
            H256::from_low_u64_be(2),
            H256::from_low_u64_be(3),
        );
        let hashes = distinct_hashes(1_000, 3);
        let blob_tx = H256::from_low_u64_be(0xb10b);
        reserve_all(&pool, &hashes, primary);
        reserve_all(&pool, &hashes, leaving);
        reserve_all(&pool, &hashes[..1], staying);
        pool.record_provider_announcement(blob_tx, leaving).unwrap();
        pool.record_provider_announcement(blob_tx, staying).unwrap();
        assert_eq!(pool.announced_hashes_tracked_for(leaving).unwrap(), 4);

        pool.forget_peer_announcements(leaving).unwrap();
        assert_eq!(pool.announced_hashes_tracked_for(leaving).unwrap(), 0);
        assert_eq!(pool.announced_hashes_tracked_for(staying).unwrap(), 2);
        assert_eq!(pool.provider_announcer_count(blob_tx).unwrap(), 1);
        assert_eq!(
            pool.pop_alternate(hashes[0])
                .unwrap()
                .map(|alt| alt.peer_id),
            Some(staying)
        );
        assert!(pool.pop_alternate(hashes[1]).unwrap().is_none());
        // Reservations are the session's to release, not this call's.
        assert_eq!(pool.announced_hashes_tracked_for(primary).unwrap(), 3);
    }

    // --- RBF price-bump helpers --------------------------------------------

    fn add_to_pool(pool: &Mempool, sender: Address, tx: Transaction) -> H256 {
        let mtx = MempoolTransaction::new(tx, sender);
        let hash = mtx.hash(&NativeCrypto);
        pool.add_transaction(hash, sender, mtx, None, None).unwrap();
        hash
    }

    fn eip1559(nonce: u64, max_fee: u64, max_priority: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: max_priority,
            ..Default::default()
        })
    }

    fn eip4844(nonce: u64, max_fee: u64, max_priority: u64, blob_fee: u64) -> Transaction {
        Transaction::EIP4844Transaction(EIP4844Transaction {
            nonce,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: max_priority,
            max_fee_per_blob_gas: U256::from(blob_fee),
            ..Default::default()
        })
    }

    fn legacy(nonce: u64, gas_price: u64) -> Transaction {
        Transaction::LegacyTransaction(ethrex_common::types::LegacyTransaction {
            nonce,
            gas_price: U256::from(gas_price),
            ..Default::default()
        })
    }

    // --- is_bumped_u256 ------------------------------------------------

    #[test]
    fn is_bumped_u256_blob_100_percent_accepted() {
        assert!(is_bumped_u256(U256::from(50u64), U256::from(100u64), 100));
    }

    #[test]
    fn is_bumped_u256_blob_99_percent_rejected() {
        assert!(!is_bumped_u256(U256::from(100u64), U256::from(199u64), 100));
    }

    #[test]
    fn is_bumped_u256_exact_10_percent_accepted() {
        assert!(is_bumped_u256(U256::from(100u64), U256::from(110u64), 10));
    }

    #[test]
    fn is_bumped_u256_just_below_10_percent_rejected() {
        assert!(!is_bumped_u256(U256::from(100u64), U256::from(109u64), 10));
    }

    #[test]
    fn is_bumped_u256_zero_bump_allows_equal() {
        assert!(is_bumped_u256(U256::from(100u64), U256::from(100u64), 0));
    }

    #[test]
    fn is_bumped_u256_zero_existing_always_accepted() {
        assert!(is_bumped_u256(U256::zero(), U256::zero(), 100));
        assert!(is_bumped_u256(U256::one(), U256::one(), 0));
    }

    #[test]
    fn is_bumped_u256_rounds_threshold_down() {
        // floor(101 * 110 / 100) = floor(111.1) = 111, so exactly 111 is
        // admitted and 110 is not. Pins the round-down + `>=` boundary that
        // matches geth/reth.
        assert!(is_bumped_u256(U256::from(101u64), U256::from(111u64), 10));
        assert!(!is_bumped_u256(U256::from(101u64), U256::from(110u64), 10));
    }

    #[test]
    fn is_bumped_u256_overflowing_threshold_rejects() {
        // At `existing = U256::MAX` the 100%-bumped product overflows U256,
        // so `checked_mul` returns None and the helper must REJECT rather
        // than admit. This is the branch production actually reaches on an
        // absurd in-pool fee; a saturating implementation would instead
        // collapse the threshold to ~U256::MAX/100 and wrongly admit.
        assert!(!is_bumped_u256(U256::MAX, U256::MAX, 100));
        // A huge `bump_percent` must not wrap the `100 + bump` multiplier
        // into something small; the threshold stays unreachable.
        assert!(!is_bumped_u256(U256::MAX, U256::MAX, u64::MAX));
        // And no panics on extreme inputs.
        let _ = is_bumped_u256(U256::MAX, U256::zero(), u64::MAX);
    }

    // --- find_tx_to_replace ---------------------------------------------

    #[test]
    fn replacement_1_wei_bump_rejected_at_10_percent() {
        // Spec scenario: "Strict-greater-than but below 10% bump rejected"
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        let old = eip1559(0, 1_000, 100);
        add_to_pool(&pool, sender, old);

        let new = eip1559(0, 1_001, 100); // +1 wei on max_fee, no bump on tip
        let err = pool
            .find_tx_to_replace(sender, 0, &new, 10, 100)
            .unwrap_err();
        assert!(matches!(err, MempoolError::UnderpricedReplacement));
    }

    #[test]
    fn identical_fees_rejected_even_when_threshold_rounds_down() {
        // Regression for the devp2p `InvalidTxs` conformance failure.
        //
        // The percentage threshold uses integer division, so for any fee
        // below 10 a 10% bump rounds back onto the original value:
        // `floor(1 * 110 / 100) == 1`. A pure `new >= threshold` test would
        // therefore accept an IDENTICAL-fee tx as a valid replacement, evict
        // the pooled tx and re-gossip the replacement. devp2p submits invalid
        // txs at an already-pooled nonce with `GasTipCap: 1` and fails if any
        // of them propagate.
        //
        // geth guards this in `list.Add` by requiring a strict increase on
        // both fee fields before the threshold is consulted.
        // A distinct tx (different gas limit → different hash, so it is not
        // deduplicated) carrying the SAME fees as the pooled one. This is the
        // devp2p shape: same sender, same nonce, same 1 wei fees, different
        // payload.
        let same_fees_other_tx = |gas: u64| {
            Transaction::EIP1559Transaction(EIP1559Transaction {
                nonce: 0,
                max_fee_per_gas: 1,
                max_priority_fee_per_gas: 1,
                gas_limit: gas,
                ..Default::default()
            })
        };

        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        add_to_pool(&pool, sender, same_fees_other_tx(21_000));

        // Equal fees must never count as a bump.
        let err = pool
            .find_tx_to_replace(sender, 0, &same_fees_other_tx(100_000), 10, 100)
            .unwrap_err();
        assert!(
            matches!(err, MempoolError::UnderpricedReplacement),
            "equal fees must be rejected even where the 10% threshold rounds down to a no-op, got {err:?}"
        );

        // Same trap with a zero bump configured: geth still demands a strict
        // increase, so equality must not slip through.
        let err = pool
            .find_tx_to_replace(sender, 0, &same_fees_other_tx(200_000), 0, 0)
            .unwrap_err();
        assert!(
            matches!(err, MempoolError::UnderpricedReplacement),
            "equal fees must be rejected under a zero bump too, got {err:?}"
        );

        // A genuine strict increase that also clears the threshold still works
        // at these magnitudes (floor(1 * 110/100) == 1, and 2 >= 1).
        assert!(
            pool.find_tx_to_replace(sender, 0, &eip1559(0, 2, 2), 10, 100)
                .is_ok(),
            "a strictly higher replacement must still be accepted"
        );
    }

    #[test]
    fn replacement_full_10_percent_bump_on_both_axes_accepted() {
        // Spec scenario: "10% bump on both axes accepted"
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        let old = eip1559(0, 1_000, 100);
        let old_hash = add_to_pool(&pool, sender, old);

        let new = eip1559(0, 1_100, 110);
        let found = pool
            .find_tx_to_replace(sender, 0, &new, 10, 100)
            .unwrap()
            .expect("replacement should be admitted");
        assert_eq!(found, old_hash);
    }

    #[test]
    fn replacement_asymmetric_bump_rejected() {
        // Spec scenario: "10% bump on only one axis rejected"
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        let old = eip1559(0, 1_000, 100);
        add_to_pool(&pool, sender, old);

        let new = eip1559(0, 1_100, 105); // 10% on fee cap, 5% on tip
        let err = pool
            .find_tx_to_replace(sender, 0, &new, 10, 100)
            .unwrap_err();
        assert!(matches!(err, MempoolError::UnderpricedReplacement));
    }

    #[test]
    fn blob_replacement_50_percent_bump_rejected() {
        // Spec scenario: "Blob 50% bump rejected"
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(2);
        let old = eip4844(0, 1_000, 100, 50);
        add_to_pool(&pool, sender, old);

        // 50% bump on all three fields, but blob threshold is 100%.
        let new = eip4844(0, 1_500, 150, 75);
        let err = pool
            .find_tx_to_replace(sender, 0, &new, 10, 100)
            .unwrap_err();
        assert!(matches!(err, MempoolError::UnderpricedReplacement));
    }

    #[test]
    fn blob_replacement_100_percent_bump_on_three_axes_accepted() {
        // Spec scenario: "Blob 100% bump on three axes accepted"
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(2);
        let old = eip4844(0, 1_000, 100, 50);
        let old_hash = add_to_pool(&pool, sender, old);

        let new = eip4844(0, 2_000, 200, 100);
        let found = pool
            .find_tx_to_replace(sender, 0, &new, 10, 100)
            .unwrap()
            .expect("blob replacement should be admitted");
        assert_eq!(found, old_hash);
    }

    #[test]
    fn no_existing_tx_returns_none() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(1);
        let new = eip1559(0, 1_000, 100);
        let res = pool.find_tx_to_replace(sender, 0, &new, 10, 100).unwrap();
        assert!(res.is_none());
    }

    // --- type-change rejection -----------------------------------------

    #[test]
    fn blob_cannot_be_replaced_by_non_blob() {
        // An EIP-4844 tx with a blob sidecar must not be displaced by a
        // cheaper non-blob tx at the same (sender, nonce), regardless of
        // the fee bump.
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(3);
        add_to_pool(&pool, sender, eip4844(0, 1_000, 100, 50));

        let new = eip1559(0, u64::MAX, u64::MAX); // very high non-blob fees
        let err = pool
            .find_tx_to_replace(sender, 0, &new, 10, 100)
            .unwrap_err();
        assert!(matches!(err, MempoolError::ReplacementTypeMismatch));
    }

    #[test]
    fn non_blob_cannot_be_replaced_by_blob() {
        // The inverse: a 1559 tx in the pool can't be replaced by a 4844
        // tx that suddenly demands sidecar handling.
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(3);
        add_to_pool(&pool, sender, eip1559(0, 1_000, 100));

        let new = eip4844(0, 2_000, 200, 100);
        let err = pool
            .find_tx_to_replace(sender, 0, &new, 10, 100)
            .unwrap_err();
        assert!(matches!(err, MempoolError::ReplacementTypeMismatch));
    }

    // --- cross-type replacements within the regular pool ------------------

    #[test]
    fn legacy_to_1559_replacement_allowed_when_bumped() {
        // Type changes WITHIN the regular pool are allowed — geth/reth/
        // nethermind all accept legacy → 1559 with a sufficient bump. The
        // legacy gas price acts as both fee cap and tip (geth's
        // GasFeeCap/GasTipCap translation).
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(5);
        add_to_pool(&pool, sender, legacy(0, 1_000));

        // +10% on the translated dimensions → accepted.
        let ok = eip1559(0, 1_100, 1_100);
        let found = pool
            .find_tx_to_replace(sender, 0, &ok, 10, 100)
            .unwrap()
            .expect("legacy → 1559 replacement at 10% bump should be admitted");
        assert!(!found.is_zero());

        // Fee cap bumped but tip below the translated floor → rejected.
        let bad = eip1559(0, 1_100, 1_099);
        assert!(matches!(
            pool.find_tx_to_replace(sender, 0, &bad, 10, 100)
                .unwrap_err(),
            MempoolError::UnderpricedReplacement
        ));
    }

    #[test]
    fn typed_replacement_against_legacy_pool_tx_uses_translated_dimensions() {
        // Regression (review): previously the pooled legacy tx's per-field
        // maxes were `None` → 0, so an underpriced typed replacement was
        // accepted. The gas_fee_cap/gas_tip_cap translation closes the hole.
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(6);
        add_to_pool(&pool, sender, legacy(0, 1_000));

        let underpriced = eip1559(0, 1_050, 1_050); // +5% < 10%
        assert!(matches!(
            pool.find_tx_to_replace(sender, 0, &underpriced, 10, 100)
                .unwrap_err(),
            MempoolError::UnderpricedReplacement
        ));
    }

    #[test]
    fn legacy_to_legacy_and_1559_to_legacy_bump_rules() {
        // 1559 → legacy: the pooled typed tx's fee cap/tip are compared
        // against the legacy gas price (translated to both dimensions).
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(7);
        add_to_pool(&pool, sender, eip1559(0, 1_000, 100));

        // gas_price 1_100 = +10% over the pooled fee cap (1_000) and well
        // above the tip floor (110) → accepted.
        let ok = legacy(0, 1_100);
        assert!(
            pool.find_tx_to_replace(sender, 0, &ok, 10, 100)
                .unwrap()
                .is_some()
        );

        // gas_price 1_050 clears the tip floor but not the fee-cap bump → rejected.
        let bad = legacy(0, 1_050);
        assert!(matches!(
            pool.find_tx_to_replace(sender, 0, &bad, 10, 100)
                .unwrap_err(),
            MempoolError::UnderpricedReplacement
        ));
    }

    // --- legacy path ---------------------------------------------------

    #[test]
    fn legacy_replacement_requires_10_percent_bump() {
        // The legacy branch was missing test coverage. Pin it.
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(4);

        let old = Transaction::LegacyTransaction(ethrex_common::types::LegacyTransaction {
            nonce: 0,
            gas_price: U256::from(1_000u64),
            ..Default::default()
        });
        add_to_pool(&pool, sender, old);

        // 1-wei bump rejected.
        let too_small = Transaction::LegacyTransaction(ethrex_common::types::LegacyTransaction {
            nonce: 0,
            gas_price: U256::from(1_001u64),
            ..Default::default()
        });
        assert!(matches!(
            pool.find_tx_to_replace(sender, 0, &too_small, 10, 100)
                .unwrap_err(),
            MempoolError::UnderpricedReplacement
        ));

        // 10% bump accepted.
        let ok = Transaction::LegacyTransaction(ethrex_common::types::LegacyTransaction {
            nonce: 0,
            gas_price: U256::from(1_100u64),
            ..Default::default()
        });
        let found = pool
            .find_tx_to_replace(sender, 0, &ok, 10, 100)
            .unwrap()
            .expect("legacy replacement at 10% bump should be admitted");
        assert!(!found.is_zero());
    }

    #[test]
    fn duplicate_atomic_blob_insert_preserves_sidecar_bundle() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(42);
        let commitment = [0xabu8; 48];
        let versioned_hash = kzg_commitment_to_versioned_hash(&commitment);
        let blob_tx = Transaction::EIP4844Transaction(ethrex_common::types::EIP4844Transaction {
            nonce: 0,
            max_fee_per_gas: 1_000,
            max_priority_fee_per_gas: 100,
            max_fee_per_blob_gas: U256::from(100u64),
            gas: 21_000,
            blob_versioned_hashes: vec![versioned_hash],
            ..Default::default()
        });
        let hash = blob_tx.hash(&NativeCrypto);
        let make_bundle = || BlobsBundle {
            blobs: vec![[0u8; ethrex_common::types::BYTES_PER_BLOB]],
            commitments: vec![commitment],
            proofs: vec![[0u8; 48]],
            version: 0,
        };
        let make_admission = || SenderAdmission {
            account_nonce: 0,
            queued_max: 64,
            gap_threshold: 100,
            balance_check: None,
        };

        // First submission inserts both tx and blobs bundle atomically.
        pool.add_blob_transaction(
            hash,
            sender,
            MempoolTransaction::new(blob_tx.clone(), sender),
            make_bundle(),
            None,
            Some(make_admission()),
        )
        .unwrap();
        assert!(pool.contains_tx(hash).unwrap());
        assert!(pool.get_blobs_bundle(hash).unwrap().is_some());

        // Second submission of the same hash (simulating a concurrent race after
        // the unlocked `contains_tx` check) must short-circuit under the write
        // lock and preserve the stored blobs bundle rather than deleting it via
        // same-nonce replacement.
        pool.add_blob_transaction(
            hash,
            sender,
            MempoolTransaction::new(blob_tx, sender),
            make_bundle(),
            None,
            Some(make_admission()),
        )
        .unwrap();
        assert!(pool.contains_tx(hash).unwrap());
        let stored_bundle = pool
            .get_blobs_bundle(hash)
            .unwrap()
            .expect("blobs bundle must remain attached after duplicate submission");
        assert_eq!(stored_bundle.commitments, vec![commitment]);
    }

    #[cfg(feature = "c-kzg")]
    fn seed_elided_blob_fixture(
        pool: &Mempool,
        tx_hash: H256,
        commitment_payload: &'static [u8],
        cells_payload: &'static [u8],
        corrupt_col: Option<usize>,
        stored_cols: std::ops::Range<usize>,
    ) -> (Vec<Blob>, BlobsBundle) {
        let blob_commit =
            ethrex_common::types::blobs_bundle::blob_from_bytes(commitment_payload.into())
                .expect("commitment blob");
        let valid_bundle =
            BlobsBundle::create_from_blobs(&vec![blob_commit], Some(1)).expect("valid v1 bundle");
        let all_cells = if commitment_payload == cells_payload {
            ethrex_crypto::kzg::compute_cells(&blob_commit).expect("compute cells")
        } else {
            let blob_cells =
                ethrex_common::types::blobs_bundle::blob_from_bytes(cells_payload.into())
                    .expect("cells blob");
            ethrex_crypto::kzg::compute_cells(&blob_cells).expect("compute cells")
        };

        let mut proofs = valid_bundle.proofs.clone();
        if let Some(col) = corrupt_col {
            proofs[col] = valid_bundle.proofs[0];
            assert_ne!(proofs[col], valid_bundle.proofs[col]);
        }

        let elided = BlobsBundle {
            blobs: vec![],
            commitments: valid_bundle.commitments.clone(),
            proofs,
            version: 1,
        };
        pool.add_blobs_bundle(tx_hash, elided).unwrap();

        let partial_cells: Vec<(usize, usize, Box<[u8; BYTES_PER_CELL]>)> = stored_cols
            .map(|col| (0usize, col, Box::new(all_cells[col])))
            .collect();
        pool.store_cells(tx_hash, 1, partial_cells).unwrap();

        (vec![blob_commit], valid_bundle)
    }

    #[test]
    #[cfg(feature = "c-kzg")]
    fn reconstruct_blobs_bundle_recovery_path_replaces_corrupted_unverified_proof() {
        let pool = Mempool::new_with_sampling(100);
        let tx_hash = H256::from_low_u64_be(0x7201);
        // Corrupt unverified column 120 and store 64 non-data columns (32..96) to force
        // the Reed-Solomon recovery path.
        let (expected_blobs, valid_bundle) = seed_elided_blob_fixture(
            &pool,
            tx_hash,
            b"elided recovery test payload",
            b"elided recovery test payload",
            Some(120),
            32..96,
        );

        let reconstructed = pool
            .reconstruct_blobs_bundle(tx_hash)
            .expect("recovery must succeed with valid cells")
            .expect("64 columns are sufficient to recover");
        assert_eq!(reconstructed.blobs, expected_blobs);
        assert_eq!(reconstructed.commitments, valid_bundle.commitments);
        assert_eq!(
            reconstructed.proofs[120], valid_bundle.proofs[120],
            "reconstructed bundle must use cryptographically recovered cell proofs, never unverified elided proofs"
        );
        assert!(
            reconstructed.verify_kzg_proofs().is_ok(),
            "reconstructed bundle must pass full 128-column KZG verification"
        );
    }

    #[test]
    #[cfg(feature = "c-kzg")]
    fn reconstruct_blobs_bundle_fast_path_rejects_corrupted_unverified_proof() {
        let pool = Mempool::new_with_sampling(100);
        let tx_hash = H256::from_low_u64_be(0x7202);
        // Store all 64 data columns (0..64) to hit the fast path while column 120 is
        // unverified and corrupted.
        let _ = seed_elided_blob_fixture(
            &pool,
            tx_hash,
            b"elided fast-path test payload",
            b"elided fast-path test payload",
            Some(120),
            0..64,
        );

        let res = pool.reconstruct_blobs_bundle(tx_hash);
        assert!(
            res.is_err(),
            "fast-path reconstruction must reject elided bundles with a corrupted unverified cell proof, got {res:?}"
        );
    }

    #[test]
    #[cfg(feature = "c-kzg")]
    fn reconstruct_blobs_bundle_recovery_path_rejects_commitment_mismatch() {
        let pool = Mempool::new_with_sampling(100);
        let tx_hash = H256::from_low_u64_be(0x7203);
        // Store 64 cells from blob B under blob A's commitment: recovery succeeds
        // algebraically for blob B, so final KZG verification against blob A's commitment
        // must fail closed.
        let _ = seed_elided_blob_fixture(
            &pool,
            tx_hash,
            b"blob A commitment",
            b"blob B cells",
            None,
            32..96,
        );

        let res = pool.reconstruct_blobs_bundle(tx_hash);
        assert!(
            res.is_err(),
            "recovery must fail closed when recovered cells do not match the stored commitment, got {res:?}"
        );
    }

    #[test]
    fn atomic_replacement_pricing_rejects_underpriced_concurrent_insert_under_lock() {
        let pool = Mempool::new(100).with_price_bumps(10, 100);
        let sender = Address::from_low_u64_be(0xCAFE);
        let make_admission = || SenderAdmission {
            account_nonce: 0,
            queued_max: 64,
            gap_threshold: 100,
            balance_check: None,
        };

        // Higher-priced tx lands in (sender, 0) first.
        let high_tx = eip1559(0, 1_000, 100);
        let high_hash = high_tx.hash(&NativeCrypto);
        pool.add_transaction(
            high_hash,
            sender,
            MempoolTransaction::new(high_tx.clone(), sender),
            None,
            Some(make_admission()),
        )
        .unwrap();

        // Concurrent lower-priced tx that passed an unlocked pre-check before `high_tx`
        // landed must be rejected atomically under the write lock.
        let low_tx = eip1559(0, 500, 50);
        let low_hash = low_tx.hash(&NativeCrypto);
        let err = pool
            .add_transaction(
                low_hash,
                sender,
                MempoolTransaction::new(low_tx, sender),
                None,
                Some(make_admission()),
            )
            .unwrap_err();
        assert!(matches!(err, MempoolError::UnderpricedReplacement));
        assert!(pool.contains_tx(high_hash).unwrap());
        assert!(!pool.contains_tx(low_hash).unwrap());

        // Under-bumped tx (+5% instead of required +10%) is also rejected under lock.
        let underbumped_tx = eip1559(0, 1_050, 105);
        let underbumped_hash = underbumped_tx.hash(&NativeCrypto);
        let err = pool
            .add_transaction(
                underbumped_hash,
                sender,
                MempoolTransaction::new(underbumped_tx, sender),
                None,
                Some(make_admission()),
            )
            .unwrap_err();
        assert!(matches!(err, MempoolError::UnderpricedReplacement));
        assert!(pool.contains_tx(high_hash).unwrap());

        // Blob tx trying to replace a regular tx at the same nonce is rejected under lock.
        let blob_tx = eip4844(0, 10_000, 1_000, 1_000);
        let blob_hash = blob_tx.hash(&NativeCrypto);
        let err = pool
            .add_blob_transaction(
                blob_hash,
                sender,
                MempoolTransaction::new(blob_tx, sender),
                BlobsBundle::default(),
                None,
                Some(make_admission()),
            )
            .unwrap_err();
        assert!(matches!(err, MempoolError::ReplacementTypeMismatch));
        assert!(pool.contains_tx(high_hash).unwrap());

        // Duplicate identical hash short-circuits cleanly without error.
        pool.add_transaction(
            high_hash,
            sender,
            MempoolTransaction::new(high_tx, sender),
            None,
            Some(make_admission()),
        )
        .unwrap();
        assert!(pool.contains_tx(high_hash).unwrap());

        // Properly bumped (+10%) tx atomically replaces `high_tx`.
        let valid_bump_tx = eip1559(0, 1_100, 110);
        let valid_bump_hash = valid_bump_tx.hash(&NativeCrypto);
        pool.add_transaction(
            valid_bump_hash,
            sender,
            MempoolTransaction::new(valid_bump_tx, sender),
            None,
            Some(make_admission()),
        )
        .unwrap();
        assert!(!pool.contains_tx(high_hash).unwrap());
        assert!(pool.contains_tx(valid_bump_hash).unwrap());
    }

    #[test]
    fn atomic_blob_replacement_pricing_enforces_100_percent_bump_under_lock() {
        let pool = Mempool::new(100).with_price_bumps(10, 100);
        let sender = Address::from_low_u64_be(0xBEEF);
        let make_admission = || SenderAdmission {
            account_nonce: 0,
            queued_max: 64,
            gap_threshold: 100,
            balance_check: None,
        };
        let make_bundle = || BlobsBundle {
            blobs: vec![[0u8; ethrex_common::types::BYTES_PER_BLOB]],
            commitments: vec![[1u8; 48]],
            proofs: vec![[2u8; 48]],
            version: 0,
        };

        let high_blob = eip4844(0, 1_000, 100, 200);
        let high_hash = high_blob.hash(&NativeCrypto);
        pool.add_blob_transaction(
            high_hash,
            sender,
            MempoolTransaction::new(high_blob, sender),
            make_bundle(),
            None,
            Some(make_admission()),
        )
        .unwrap();

        // 50% bump on blob tx must be rejected under lock; high_blob & its bundle remain intact.
        let underbumped_blob = eip4844(0, 1_500, 150, 300);
        let underbumped_hash = underbumped_blob.hash(&NativeCrypto);
        let err = pool
            .add_blob_transaction(
                underbumped_hash,
                sender,
                MempoolTransaction::new(underbumped_blob, sender),
                make_bundle(),
                None,
                Some(make_admission()),
            )
            .unwrap_err();
        assert!(matches!(err, MempoolError::UnderpricedReplacement));
        assert!(pool.contains_tx(high_hash).unwrap());
        assert!(pool.get_blobs_bundle(high_hash).unwrap().is_some());
        assert!(!pool.contains_tx(underbumped_hash).unwrap());

        // Non-blob tx cannot displace a blob tx under lock.
        let regular_tx = eip1559(0, 10_000, 1_000);
        let regular_hash = regular_tx.hash(&NativeCrypto);
        let err = pool
            .add_transaction(
                regular_hash,
                sender,
                MempoolTransaction::new(regular_tx, sender),
                None,
                Some(make_admission()),
            )
            .unwrap_err();
        assert!(matches!(err, MempoolError::ReplacementTypeMismatch));
        assert!(pool.contains_tx(high_hash).unwrap());

        // 100% bump across all three axes replaces high_blob atomically.
        let bumped_blob = eip4844(0, 2_000, 200, 400);
        let bumped_hash = bumped_blob.hash(&NativeCrypto);
        pool.add_blob_transaction(
            bumped_hash,
            sender,
            MempoolTransaction::new(bumped_blob, sender),
            make_bundle(),
            None,
            Some(make_admission()),
        )
        .unwrap();
        assert!(!pool.contains_tx(high_hash).unwrap());
        assert!(pool.get_blobs_bundle(high_hash).unwrap().is_none());
        assert!(pool.contains_tx(bumped_hash).unwrap());
        assert!(pool.get_blobs_bundle(bumped_hash).unwrap().is_some());
    }

    #[test]
    #[cfg(feature = "c-kzg")]
    fn cache_reconstructed_bundle_if_present_does_not_resurrect_evicted_tx() {
        let pool = Mempool::new_with_sampling(100);
        let sender = Address::from_low_u64_be(0x7204);
        let blob_tx = eip4844(0, 1_000, 100, 100);
        let tx_hash = blob_tx.hash(&NativeCrypto);

        pool.add_transaction(
            tx_hash,
            sender,
            MempoolTransaction::new(blob_tx, sender),
            None,
            None,
        )
        .unwrap();
        let (_expected_blobs, _valid_bundle) = seed_elided_blob_fixture(
            &pool,
            tx_hash,
            b"evicted during recovery",
            b"evicted during recovery",
            None,
            32..96,
        );

        // Reconstruct outside the write lock (simulating slow KZG recovery in flight).
        let reconstructed = pool
            .reconstruct_blobs_bundle(tx_hash)
            .expect("recovery succeeds")
            .expect("64 columns suffice");

        // Concurrent eviction removes the tx, its elided bundle, and its cells before
        // the builder attempts to cache the reconstructed bundle.
        pool.remove_transaction(&tx_hash).unwrap();
        assert!(!pool.contains_tx(tx_hash).unwrap());
        assert!(pool.get_blobs_bundle(tx_hash).unwrap().is_none());

        // Caching MUST NOT resurrect the evicted bundle or corrupt pool counts.
        let cached = pool
            .cache_reconstructed_bundle_if_present(tx_hash, reconstructed.clone())
            .unwrap();
        assert!(!cached);
        assert!(pool.get_blobs_bundle(tx_hash).unwrap().is_none());
        assert!(pool.get_blobs_bundle_pool().unwrap().is_empty());

        // Control: when the tx and matching elided bundle ARE still present, caching succeeds.
        let tx_hash_live = H256::from_low_u64_be(0x7205);
        let blob_tx_live = eip4844(1, 1_000, 100, 100);
        pool.add_transaction(
            tx_hash_live,
            sender,
            MempoolTransaction::new(blob_tx_live, sender),
            None,
            None,
        )
        .unwrap();
        let _ = seed_elided_blob_fixture(
            &pool,
            tx_hash_live,
            b"evicted during recovery",
            b"evicted during recovery",
            None,
            32..96,
        );
        let cached_live = pool
            .cache_reconstructed_bundle_if_present(tx_hash_live, reconstructed)
            .unwrap();
        assert!(cached_live);
        assert!(
            !pool
                .get_blobs_bundle(tx_hash_live)
                .unwrap()
                .expect("cached bundle present")
                .blobs
                .is_empty()
        );
    }

    #[test]
    fn configured_price_bump_policy_is_not_overwritten_by_lookup() {
        let pool = Mempool::new(100).with_price_bumps(25, 150);
        let sender = Address::from_low_u64_be(0x7777);
        let admission = SenderAdmission {
            account_nonce: 0,
            queued_max: 64,
            gap_threshold: 100,
            balance_check: None,
        };

        let tx0 = eip1559(0, 1_000, 100);
        let hash0 = tx0.hash(&NativeCrypto);
        pool.add_transaction(
            hash0,
            sender,
            MempoolTransaction::new(tx0, sender),
            None,
            Some(admission),
        )
        .unwrap();

        // A lookup using a looser 10% bump MUST NOT overwrite the pool's configured 25% policy.
        let tx_15_pct = eip1559(0, 1_150, 115);
        let hash_15_pct = tx_15_pct.hash(&NativeCrypto);
        assert_eq!(
            pool.find_tx_to_replace(sender, 0, &tx_15_pct, 10, 100)
                .unwrap(),
            Some(hash0)
        );
        let err = pool
            .add_transaction(
                hash_15_pct,
                sender,
                MempoolTransaction::new(tx_15_pct, sender),
                None,
                Some(admission),
            )
            .unwrap_err();
        assert!(matches!(err, MempoolError::UnderpricedReplacement));
        assert!(pool.contains_tx(hash0).unwrap());

        // A 25% bump satisfies the configured immutable policy.
        let tx_25_pct = eip1559(0, 1_250, 125);
        let hash_25_pct = tx_25_pct.hash(&NativeCrypto);
        pool.add_transaction(
            hash_25_pct,
            sender,
            MempoolTransaction::new(tx_25_pct, sender),
            None,
            Some(admission),
        )
        .unwrap();
        assert!(!pool.contains_tx(hash0).unwrap());
        assert!(pool.contains_tx(hash_25_pct).unwrap());
    }

    #[test]
    fn frame_tx_locked_replacement_pricing_rejects_underpriced_displacing_higher_tx() {
        let pool = Mempool::new(100).with_price_bumps(10, 100);
        let sender = Address::from_low_u64_be(0x8888);

        let high_regular = eip1559(0, 1_000, 100);
        let high_hash = high_regular.hash(&NativeCrypto);
        pool.add_transaction(
            high_hash,
            sender,
            MempoolTransaction::new(high_regular, sender),
            None,
            None,
        )
        .unwrap();

        // Fresh-sender frame tx (sender_admission = None) at same nonce with lower fees
        // MUST still be rejected under the write lock rather than displacing `high_regular`.
        let low_frame = Transaction::FrameTransaction(ethrex_common::types::FrameTransaction {
            nonce: 0,
            sender,
            max_fee: U256::from(500u64),
            max_priority_fee_per_gas: U256::from(50u64),
            ..Default::default()
        });
        let low_frame_hash = low_frame.hash(&NativeCrypto);
        let err = pool
            .add_transaction(
                low_frame_hash,
                sender,
                MempoolTransaction::new(low_frame, sender),
                None,
                None,
            )
            .unwrap_err();
        assert!(matches!(err, MempoolError::UnderpricedReplacement));
        assert!(pool.contains_tx(high_hash).unwrap());
        assert!(!pool.contains_tx(low_frame_hash).unwrap());

        // Properly bumped frame tx replaces `high_regular` cleanly.
        let bumped_frame = Transaction::FrameTransaction(ethrex_common::types::FrameTransaction {
            nonce: 0,
            sender,
            max_fee: U256::from(1_100u64),
            max_priority_fee_per_gas: U256::from(110u64),
            ..Default::default()
        });
        let bumped_frame_hash = bumped_frame.hash(&NativeCrypto);
        pool.add_transaction(
            bumped_frame_hash,
            sender,
            MempoolTransaction::new(bumped_frame, sender),
            None,
            None,
        )
        .unwrap();
        assert!(!pool.contains_tx(high_hash).unwrap());
        assert!(pool.contains_tx(bumped_frame_hash).unwrap());
    }

    #[test]
    fn concurrent_replacement_submissions_never_displace_higher_priced_tx() {
        use std::sync::{Arc, Barrier};

        // Run multiple synchronized concurrent races across threads where a high-priced
        // tx and several lower-priced / under-bumped txs for the same `(sender, nonce)`
        // all pass unlocked pre-validation and race into `add_transaction` simultaneously.
        for round in 0..32u64 {
            let pool = Arc::new(Mempool::new(100).with_price_bumps(10, 100));
            let sender = Address::from_low_u64_be(0xD000 + round);
            let admission = SenderAdmission {
                account_nonce: 0,
                queued_max: 64,
                gap_threshold: 100,
                balance_check: None,
            };

            // Seed a cheap baseline tx at nonce 0.
            let base_tx = eip1559(0, 100, 10);
            let base_hash = base_tx.hash(&NativeCrypto);
            pool.add_transaction(
                base_hash,
                sender,
                MempoolTransaction::new(base_tx, sender),
                None,
                Some(admission),
            )
            .unwrap();

            // Prepare contenders that ALL pass unlocked `find_tx_to_replace` against `base_tx`:
            // - high_tx (2000 / 200) and near_high_tx (1900 / 190) are < 10% apart, so across
            //   all 24 arrival orders EXACTLY ONE of them can succeed and the other MUST fail
            //   with `UnderpricedReplacement`.
            // - mid_tx (500 / 50) and low_tx (150 / 15) must never displace either high contender.
            let high_tx = eip1559(0, 2_000, 200);
            let near_high_tx = eip1559(0, 1_900, 190);
            let high_hash = high_tx.hash(&NativeCrypto);
            let near_high_hash = near_high_tx.hash(&NativeCrypto);
            let contenders = vec![
                high_tx,
                eip1559(0, 500, 50),
                eip1559(0, 150, 15),
                near_high_tx,
            ];
            let contender_hashes: Vec<H256> =
                contenders.iter().map(|tx| tx.hash(&NativeCrypto)).collect();
            for tx in &contenders {
                assert_eq!(
                    pool.find_tx_to_replace(sender, 0, tx, 10, 100).unwrap(),
                    Some(base_hash)
                );
            }

            let barrier = Arc::new(Barrier::new(contenders.len()));
            let mut handles = Vec::with_capacity(contenders.len());
            for tx in contenders {
                let pool = Arc::clone(&pool);
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    let hash = tx.hash(&NativeCrypto);
                    barrier.wait();
                    let res = pool.add_transaction(
                        hash,
                        sender,
                        MempoolTransaction::new(tx, sender),
                        None,
                        Some(admission),
                    );
                    (hash, res)
                }));
            }
            let mut results_by_hash =
                std::collections::HashMap::with_capacity(contender_hashes.len());
            for h in handles {
                let (hash, res) = h.join().expect("contender thread must not panic");
                if let Err(ref err) = res {
                    assert!(
                        matches!(err, MempoolError::UnderpricedReplacement),
                        "round {round}: unexpected concurrent rejection error: {err:?}"
                    );
                }
                results_by_hash.insert(hash, res);
            }

            // Regardless of scheduling interleaving:
            // - Exactly one of `high_hash` (2000/200) and `near_high_hash` (1900/190) MUST win
            //   with `Ok(())`, and the competing high contender MUST fail with
            //   `UnderpricedReplacement`.
            // - Neither `base_tx` nor the low contenders (150, 500) can win over a higher-priced
            //   tx that already landed, and EXACTLY ONE tx remains pooled and indexed for `(sender, 0)`.
            let occupant = pool
                .contains_sender_nonce(sender, 0, H256::zero())
                .unwrap()
                .expect("slot (sender, 0) must remain occupied");
            let winner_hash = occupant.hash(&NativeCrypto);
            assert!(
                winner_hash == high_hash || winner_hash == near_high_hash,
                "round {round}: winner must be one of the two highest contenders (got fee_cap={}, tip={})",
                occupant.gas_fee_cap(),
                occupant.gas_tip_cap()
            );
            let competing_high_hash = if winner_hash == high_hash {
                near_high_hash
            } else {
                high_hash
            };
            assert!(
                matches!(results_by_hash.get(&winner_hash), Some(Ok(()))),
                "round {round}: winning high contender must have returned Ok(())"
            );
            assert!(
                matches!(
                    results_by_hash.get(&competing_high_hash),
                    Some(Err(MempoolError::UnderpricedReplacement))
                ),
                "round {round}: competing high contender must have returned Err(UnderpricedReplacement)"
            );
            assert!(!pool.contains_tx(base_hash).unwrap());
            let mut present_contenders = 0usize;
            for &h in &contender_hashes {
                let in_pool = pool.contains_tx(h).unwrap();
                assert_eq!(
                    in_pool,
                    h == winner_hash,
                    "round {round}: only winning contender {winner_hash:?} may remain in pool (checked {h:?})"
                );
                if in_pool {
                    present_contenders += 1;
                }
            }
            assert_eq!(present_contenders, 1);
        }
    }

    /// A frame transaction of `sender` whose leading proof frame carries `proof`.
    /// Variants built with proofs of the same length share their transaction hash,
    /// which is their signature hash, and differ in their payload hash.
    fn frame_variant(sender: Address, nonce: u64, max_fee: u64, proof: &[u8]) -> Transaction {
        use ethrex_common::types::{
            APPROVE_EXECUTION_AND_PAYMENT, FRAME_TX_SECP256K1_VERIFIER, Frame, FrameMode,
            FrameTransaction,
        };
        let mut data = vec![32u8, 32];
        data.extend_from_slice(H256::from(sender).as_bytes());
        data.extend_from_slice(&[0u8; 32]);
        data.extend_from_slice(proof);
        Transaction::FrameTransaction(FrameTransaction {
            chain_id: 1,
            nonce,
            sender,
            frames: vec![
                Frame {
                    mode: u8::from(FrameMode::Proof),
                    flags: 0,
                    target: Some(FRAME_TX_SECP256K1_VERIFIER),
                    gas_limit: 3_100,
                    state_gas_limit: 0,
                    value: U256::zero(),
                    data: Bytes::from(data),
                },
                Frame {
                    mode: u8::from(FrameMode::Verify),
                    flags: APPROVE_EXECUTION_AND_PAYMENT,
                    target: None,
                    gas_limit: 50_000,
                    state_gas_limit: 0,
                    value: U256::zero(),
                    data: Bytes::new(),
                },
            ],
            max_fee: U256::from(max_fee),
            max_priority_fee_per_gas: U256::from(max_fee / 1_000),
            ..Default::default()
        })
    }

    /// Pools `tx` under its transaction hash, as admission does.
    fn pool_variant(pool: &Mempool, tx: &Transaction) -> Result<(), MempoolError> {
        let sender = tx.sender(&NativeCrypto).unwrap();
        pool.add_transaction(
            tx.hash(&NativeCrypto),
            sender,
            MempoolTransaction::new(tx.clone(), sender),
            None,
            None,
        )
    }

    /// `by_payload_hash` holds exactly the pooled transactions, each under its own
    /// payload hash: no orphan entry and no pooled transaction left out.
    fn assert_payload_index_matches_pool(pool: &Mempool) {
        let inner = pool.read().unwrap();
        assert_eq!(
            inner.by_payload_hash.len(),
            inner.transaction_pool.len(),
            "an orphan or missing payload hash"
        );
        for (tx_hash, tx) in &inner.transaction_pool {
            assert_eq!(inner.by_payload_hash.get(&tx.payload_hash()), Some(tx_hash));
        }
    }

    #[test]
    fn frame_variants_are_told_apart_by_payload_hash_only() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(0x5e);
        let valid = frame_variant(sender, 0, 1_000_000, &[1; 65]);
        let other = frame_variant(sender, 0, 1_000_000, &[2; 65]);
        let tx_hash = valid.hash(&NativeCrypto);
        assert_eq!(other.hash(&NativeCrypto), tx_hash);
        let (valid_payload, other_payload) = (
            valid.payload_hash(&NativeCrypto),
            other.payload_hash(&NativeCrypto),
        );
        assert_ne!(valid_payload, other_payload);
        assert_ne!(valid_payload, tx_hash);

        pool_variant(&pool, &valid).unwrap();
        assert_payload_index_matches_pool(&pool);
        // JSON-RPC and the duplicate check see the transaction hash ...
        assert!(pool.contains_tx(tx_hash).unwrap());
        assert_eq!(
            pool.get_transaction_by_hash(tx_hash).unwrap(),
            Some(valid.clone())
        );
        // ... and peers the payload hash of the pooled variant, and only that.
        assert!(pool.contains_p2p_tx(valid_payload).unwrap());
        assert!(!pool.contains_p2p_tx(other_payload).unwrap());
        assert!(!pool.contains_p2p_tx(tx_hash).unwrap());
        let served = pool.get_p2p_transaction_by_hash(valid_payload).unwrap();
        assert_eq!(served.map(|tx| tx.payload_hash()), Some(valid_payload));
        assert!(
            pool.get_p2p_transaction_by_hash(other_payload)
                .unwrap()
                .is_none()
        );
        assert!(pool.get_p2p_transaction_by_hash(tx_hash).unwrap().is_none());

        // The other variant arrives once the first is pooled: it is dropped, and
        // neither replaces the pooled one nor enters the payload index.
        pool_variant(&pool, &other).unwrap();
        assert_payload_index_matches_pool(&pool);
        assert_eq!(pool.get_transaction_by_hash(tx_hash).unwrap(), Some(valid));
        assert!(pool.contains_p2p_tx(valid_payload).unwrap());
        assert!(!pool.contains_p2p_tx(other_payload).unwrap());

        // An announcement of the other variant is still requested; one of the pooled
        // variant is not.
        let announcer = H256::from_low_u64_be(7);
        assert_eq!(
            reserve_all(&pool, &[valid_payload, other_payload], announcer),
            [other_payload]
        );
        assert_eq!(
            pool.settled_txs(&[valid_payload, other_payload, tx_hash])
                .unwrap(),
            [valid_payload]
        );

        pool.remove_transaction(&tx_hash).unwrap();
        assert_payload_index_matches_pool(&pool);
        assert!(!pool.contains_p2p_tx(valid_payload).unwrap());
        assert!(
            pool.get_p2p_transaction_by_hash(valid_payload)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn pooling_a_frame_tx_releases_the_announcers_of_its_payload_hash() {
        let pool = Mempool::new(64);
        let tx = frame_variant(Address::from_low_u64_be(0x5e), 0, 1_000_000, &[1; 65]);
        let payload_hash = tx.payload_hash(&NativeCrypto);
        let fallback = H256::from_low_u64_be(2);
        reserve_all(&pool, &[payload_hash], H256::from_low_u64_be(1));
        reserve_all(&pool, &[payload_hash], fallback);
        assert_eq!(pool.announced_hashes_tracked_for(fallback).unwrap(), 1);

        pool_variant(&pool, &tx).unwrap();
        assert_eq!(pool.announced_hashes_tracked_for(fallback).unwrap(), 0);
        assert!(pool.pop_alternate(payload_hash).unwrap().is_none());
    }

    #[test]
    fn the_payload_index_follows_replacement_and_eviction() {
        let pool = Mempool::new(2);
        let sender = Address::from_low_u64_be(0x5e);
        let first = frame_variant(sender, 0, 1_000_000, &[1; 65]);
        pool_variant(&pool, &first).unwrap();
        // A same-nonce fee bump replaces it, payload hash and all.
        let bumped = frame_variant(sender, 0, 2_000_000, &[1; 65]);
        pool_variant(&pool, &bumped).unwrap();
        assert_payload_index_matches_pool(&pool);
        assert!(
            !pool
                .contains_p2p_tx(first.payload_hash(&NativeCrypto))
                .unwrap()
        );
        assert!(
            pool.contains_p2p_tx(bumped.payload_hash(&NativeCrypto))
                .unwrap()
        );

        // Filling the pool past its size evicts a transaction, whose payload hash
        // goes with it.
        let mut pooled = vec![bumped];
        for sender in [0x61, 0x62].map(Address::from_low_u64_be) {
            let tx = frame_variant(sender, 0, 1_000_000, &[3; 65]);
            pool_variant(&pool, &tx).unwrap();
            pooled.push(tx);
        }
        assert_payload_index_matches_pool(&pool);
        assert_eq!(pool.status().unwrap(), 2);
        for tx in &pooled {
            assert_eq!(
                pool.contains_p2p_tx(tx.payload_hash(&NativeCrypto))
                    .unwrap(),
                pool.contains_tx(tx.hash(&NativeCrypto)).unwrap()
            );
        }
    }

    #[test]
    fn an_included_variant_settles_both_payload_hashes() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(0x5e);
        let pooled = frame_variant(sender, 0, 1_000_000, &[1; 65]);
        let included = frame_variant(sender, 0, 1_000_000, &[2; 65]);
        pool_variant(&pool, &pooled).unwrap();
        let tx_hash = included.hash(&NativeCrypto);
        let (pooled_payload, included_payload) = (
            pooled.payload_hash(&NativeCrypto),
            included.payload_hash(&NativeCrypto),
        );

        // A block includes the other variant: the pooled one goes by transaction
        // hash, and peers are not expected to serve either payload any longer.
        pool.remove_included_transactions(vec![(tx_hash, included_payload)])
            .unwrap();
        assert!(!pool.contains_tx(tx_hash).unwrap());
        assert_payload_index_matches_pool(&pool);
        assert_eq!(
            pool.settled_txs(&[pooled_payload, included_payload, tx_hash])
                .unwrap(),
            [pooled_payload, included_payload]
        );
    }

    #[test]
    fn a_broadcast_acknowledgement_leaves_a_variant_admitted_meanwhile_queued() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(0x5e);
        let snapshotted = frame_variant(sender, 0, 1_000_000, &[1; 65]);
        let admitted = frame_variant(sender, 0, 1_000_000, &[2; 65]);
        let tx_hash = snapshotted.hash(&NativeCrypto);
        let queued = |pool: &Mempool| -> Vec<H256> {
            pool.get_txs_for_broadcast()
                .unwrap()
                .iter()
                .map(MempoolTransaction::payload_hash)
                .collect()
        };
        pool_variant(&pool, &snapshotted).unwrap();

        // A broadcast pass snapshots the pooled variant; while it sends, that
        // variant leaves and another with the same transaction hash is admitted.
        let snapshot = pool.get_txs_for_broadcast().unwrap();
        let sent: Vec<(H256, H256)> = snapshot
            .iter()
            .map(|tx| (tx.transaction().hash(&NativeCrypto), tx.payload_hash()))
            .collect();
        assert_eq!(sent, [(tx_hash, snapshotted.payload_hash(&NativeCrypto))]);
        pool.remove_transaction(&tx_hash).unwrap();
        pool_variant(&pool, &admitted).unwrap();

        // Acknowledging the pass leaves the admitted variant queued.
        pool.remove_broadcasted_txs(&sent).unwrap();
        assert_eq!(queued(&pool), [admitted.payload_hash(&NativeCrypto)]);
        // Its own acknowledgement takes it off.
        pool.remove_broadcasted_txs(&[(tx_hash, admitted.payload_hash(&NativeCrypto))])
            .unwrap();
        assert!(queued(&pool).is_empty());
    }

    #[test]
    fn a_stale_variant_neither_updates_nor_evicts_the_one_pooled_now() {
        let pool = Mempool::new(64);
        let sender = Address::from_low_u64_be(0x5e);
        let evaluated = frame_variant(sender, 0, 1_000_000, &[1; 65]);
        let pooled_now = frame_variant(sender, 0, 1_000_000, &[2; 65]);
        let tx_hash = pooled_now.hash(&NativeCrypto);
        let (stale, current) = (
            evaluated.payload_hash(&NativeCrypto),
            pooled_now.payload_hash(&NativeCrypto),
        );
        let signer = |byte| SignerDependency {
            signer: Address::repeat_byte(byte),
        };
        let slot = StorageDependency {
            address: sender,
            slot: H256::repeat_byte(0x51),
        };
        // A revalidation evaluated one variant; another with the same transaction
        // hash, and dependencies of its own, has replaced it since.
        pool.add_transaction(
            tx_hash,
            sender,
            MempoolTransaction::new(pooled_now.clone(), sender),
            Some(FramePaymasterReservation {
                paymaster: Address::repeat_byte(0x5b),
                reserved_cost: U256::one(),
                payer_kind: PayerKind::CanonicalPaymaster,
                paymaster_balance: U256::MAX,
                signer_dependencies: vec![signer(0x01)],
                storage_dependencies: Vec::new(),
            }),
            None,
        )
        .unwrap();
        assert_eq!(pool.pending_frame_txs().unwrap()[0].1, current);

        // What it decided for the evaluated variant leaves the pooled one as it is.
        assert!(
            pool.update_frame_tx_dependencies(&tx_hash, stale, vec![signer(0x02)], vec![slot])
                .unwrap()
        );
        assert_eq!(
            pool.frame_tx_signer_dependencies(&tx_hash).unwrap(),
            Some(vec![signer(0x01)])
        );
        assert_eq!(
            pool.frame_tx_storage_dependencies(&tx_hash).unwrap(),
            Some(Vec::new())
        );
        assert!(!pool.remove_variant(&tx_hash, stale).unwrap());
        assert_eq!(
            pool.get_transaction_by_hash(tx_hash).unwrap(),
            Some(pooled_now)
        );

        // Decided for the pooled variant, both apply.
        assert!(
            pool.update_frame_tx_dependencies(&tx_hash, current, vec![signer(0x02)], vec![slot])
                .unwrap()
        );
        assert_eq!(
            pool.frame_tx_signer_dependencies(&tx_hash).unwrap(),
            Some(vec![signer(0x02)])
        );
        assert_eq!(
            pool.frame_tx_storage_dependencies(&tx_hash).unwrap(),
            Some(vec![slot])
        );
        assert!(pool.remove_variant(&tx_hash, current).unwrap());
        assert!(!pool.contains_tx(tx_hash).unwrap());
        assert_payload_index_matches_pool(&pool);
    }
}
